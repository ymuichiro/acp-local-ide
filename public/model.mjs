/** Shared pure reducers: no DOM, filesystem, network or execution of model output. */
const timelineKinds = new Set(['user', 'assistant', 'thought', 'tool', 'plan', 'notice']);
export const validTimelineKind = (value) => typeof value === 'string' && timelineKinds.has(value);
export const timelineKind = (value) => (validTimelineKind(value) ? value : 'notice');
export const toolStatusClass = (value) => (['completed', 'failed'].includes(value) ? value : '');
// A completed turn does not establish the outcome of an unfinished tool.
const toolLabels = new Map([
  ['pending', '待機中'],
  ['in_progress', '実行中'],
  ['completed', '完了'],
  ['failed', '失敗']
]);
export function toolStatusLabel(item) {
  if (item?.kind !== 'tool') return item?.status ?? '';
  if (item.closed && !toolStatusClass(item.status)) return '結果未確認（CLI の最終通知なし）';
  return toolLabels.get(item.status) ?? item.status ?? '';
}
// This is an explicit CLI startup request, not evidence of the active model.
export function requestedStartupModel(input) {
  if (typeof input !== 'string' || /\p{Cc}/u.test(input)) throw new Error('モデル ID を確認してください。');
  const value = input.trim();
  if (!value) return null;
  if (value.startsWith('-') || value === 'fusion' || new TextEncoder().encode(value).length > 256)
    throw new Error('モデル ID を確認してください。Fusion は専用の選択操作を使用します。');
  return value;
}

export function contentText(content) {
  if (!content) return '';
  const string = (text) => (typeof text === 'string' ? text : '');
  if (content.type === 'text') return string(content.text);
  if (content.type === 'resource')
    return typeof content.resource?.text === 'string'
      ? content.resource.text
      : `[resource: ${string(content.resource?.uri)}]`;
  if (content.type === 'resource_link') return `[resource: ${string(content.uri) || string(content.name)}]`;
  return `[${string(content.type) || 'content'}: ${string(content.mimeType)}]`;
}

function appendAgentContent(item, content) {
  const text = contentText(content);
  if (content?.type === 'text') {
    item.text += text;
    if (!item.blocks) return;
    const last = item.blocks.at(-1);
    if (last?.type === 'text') last.text += text;
    else item.blocks.push({ type: 'text', text });
    return;
  }
  item.blocks ??= item.text ? [{ type: 'text', text: item.text }] : [];
  item.blocks.push(content ?? { type: 'unknown' });
  item.text += `\n${text}\n`;
}

const toolIdentityFields = new Set([
  'id',
  'kind',
  'at',
  'turn',
  'closed',
  'toolKind',
  'messageKey',
  'rawRecordCursor',
  'blocks',
  'images',
  'references',
  'text',
  '__proto__',
  'constructor',
  'prototype'
]);

export function planEntryPresentation(entry) {
  const statuses = {
    pending: ['○', '未着手'],
    in_progress: ['●', '進行中'],
    completed: ['✓', '完了'],
    cancelled: ['×', '中止']
  };
  const priorities = { high: '高', medium: '中', low: '低' };
  const status =
    typeof entry?.status === 'string' && Object.hasOwn(statuses, entry.status) ? statuses[entry.status] : ['?', '不明'];
  const priority =
    typeof entry?.priority === 'string' && Object.hasOwn(priorities, entry.priority)
      ? priorities[entry.priority]
      : '不明';
  return {
    marker: status[0],
    status: status[1],
    priority,
    content: typeof entry?.content === 'string' ? entry.content : '表示できない項目'
  };
}

export function applyTimeline(items, event) {
  const { type, data = {}, at, turn } = event;
  const seq = `${event.bootId ?? 'replay'}-${event.seq}`;
  if (type === 'history_snapshot') return structuredClone(data.items);
  if (type === 'user') {
    items.push({
      id: data.id ?? `user-${seq}`,
      kind: 'user',
      text: data.displayText ?? data.text,
      images: data.images ?? [],
      at,
      turn,
      references: data.references ?? [],
      branch: data.branch,
      settings: data.settings
    });
  } else if (type === 'update') {
    const u = data;
    const kinds = { user_message_chunk: 'user', agent_message_chunk: 'assistant', agent_thought_chunk: 'thought' };
    const kind = kinds[u.sessionUpdate];
    if (kind) {
      // We already recorded outgoing user messages. Only render user chunks during replay.
      if (kind === 'user' && !event.replay) return items;
      const messageKey = u.messageId ? `${kind}:${u.messageId}` : null;
      let last = messageKey ? items.findLast((i) => i.messageKey === messageKey) : items.at(-1);
      if (!last || last.kind !== kind || (!messageKey && (last.turn !== turn || last.closed))) {
        last = { id: `${kind}-${seq}`, messageKey, kind, text: '', at, turn };
        items.push(last);
      }
      if (kind === 'assistant') appendAgentContent(last, u.content);
      else if (
        kind === 'user' &&
        u.content?.type === 'image' &&
        ['image/png', 'image/jpeg', 'image/gif', 'image/webp'].includes(u.content.mimeType) &&
        (typeof u.content.data === 'string' ||
          typeof u.content.assetId === 'string' ||
          (u.content.legacyImage &&
            typeof u.content.legacyImage.pointer === 'string' &&
            Number.isSafeInteger(u.content.legacyImage.position) &&
            /^[a-f0-9]{64}$/.test(u.content.legacyImage.contentHash || '')))
      ) {
        // Keep ACP replayed image blocks, not just a text placeholder. Replace the array
        // so the renderer notices new blocks in an already displayed message.
        last.images = [
          ...(last.images ?? []),
          {
            mimeType: u.content.mimeType,
            ...(u.content.assetId
              ? { assetId: u.content.assetId }
              : u.content.legacyImage
                ? { legacyImage: u.content.legacyImage }
                : { data: u.content.data })
          }
        ];
      } else last.text += contentText(u.content);
    } else if (u.sessionUpdate === 'tool_call' || u.sessionUpdate === 'tool_call_update') {
      if (typeof u.toolCallId !== 'string' || !u.toolCallId || u.toolCallId.length > 1024) {
        items.push({
          id: `tool-unsupported-${seq}`,
          kind: 'notice',
          at,
          turn,
          text: '識別できないツール更新を受信しました。'
        });
        return items;
      }
      let item = items.findLast((i) => i.kind === 'tool' && i.toolCallId === u.toolCallId);
      if (!item) {
        item = { id: `tool-${seq}`, kind: 'tool', at, turn };
        items.push(item);
      }
      for (const [key, value] of Object.entries(u)) {
        if (toolIdentityFields.has(key) || value == null) continue;
        if (['title', 'name', 'status'].includes(key) && typeof value !== 'string') continue;
        if (['content', 'locations'].includes(key) && !Array.isArray(value)) continue;
        item[key] = value;
      }
      if (typeof u.kind === 'string') item.toolKind = u.kind;
    } else if (u.sessionUpdate === 'plan') {
      let item = items.findLast((i) => i.kind === 'plan' && i.turn === turn);
      if (!item) {
        item = { id: `plan-${seq}`, kind: 'plan', at, turn };
        items.push(item);
      }
      item.entries = u.entries;
    }
  } else if (
    type === 'elicitation_requested' ||
    type === 'elicitation_result' ||
    type === 'elicitation_unavailable' ||
    type === 'elicitation_delivery_unknown' ||
    type === 'follow_up_unavailable'
  ) {
    const cancelText =
      data.action === 'cancel' && data.reason === 'Question timeout'
        ? '回答期限を過ぎたため、質問を取り消しました。'
        : data.action === 'cancel' && data.reason === 'Browser disconnected'
          ? 'ブラウザーとの接続が切れたため、質問を取り消しました。'
          : '質問のキャンセルを記録しました。';
    const text =
      type === 'elicitation_requested'
        ? 'エージェントから質問を受け取りました。質問と回答の本文は保存していません。'
        : type === 'elicitation_unavailable'
          ? 'この質問は表示できなかったためキャンセルしました。'
          : type === 'elicitation_delivery_unknown'
            ? '質問への回答が届いたか確認できません。会話の状態を確認してください。'
            : type === 'follow_up_unavailable'
              ? '確認質問をフォームで表示できませんでした。必要に応じて、エージェントの返答に通常のメッセージで答えてください。'
              : data.action === 'accept'
                ? '質問への回答を選択しました。送信結果は会話の状態を確認してください。'
                : data.action === 'decline'
                  ? '質問への回答拒否を選択しました。'
                  : cancelText;
    items.push({ id: `elicitation-${seq}`, kind: 'notice', text, at, turn });
  } else if (type === 'turn_end' || type === 'turn_error') {
    for (const item of items) if (item.turn === turn) item.closed = true;
    if (type === 'turn_error' || (data.stopReason && data.stopReason !== 'end_turn')) {
      const message =
        data.stopReason === 'refusal'
          ? 'エージェントが応答を拒否しました。拒否された入力とそれ以降の内容は次の指示の文脈に含まれません。'
          : (data.message ?? `Stop: ${data.stopReason}`);
      items.push({ id: `status-${seq}`, kind: 'notice', text: message, at, turn });
    }
  }
  return items;
}

// File names in old or imported history are untrusted display data. Keep the
// saved record unchanged, but expose control and bidirectional characters.
export function fileReferenceLabels(references) {
  if (references == null) return [];
  if (!Array.isArray(references)) return ['読み取れないファイル参照'];
  const labels = references.slice(0, 64).map((reference) => {
    if (typeof reference?.path !== 'string' || !reference.path) return '読み取れないファイル参照';
    const truncated = reference.path.length > 4096;
    let value = reference.path.slice(0, 4096);
    if (truncated && /[\ud800-\udbff]$/.test(value)) value = value.slice(0, -1);
    value = value.replace(
      /[\u0000-\u001f\u007f-\u009f\u061c\u200b-\u200f\u2028-\u202e\u2060\u2066-\u2069\ufeff]/g,
      (character) => `\\u${character.charCodeAt(0).toString(16).padStart(4, '0')}`
    );
    return value + (truncated ? '…省略（元の記録を確認）' : '');
  });
  if (references.length > 64) labels.push('以降のファイル参照を省略（元の記録を確認）');
  return labels;
}

// Git reports the change kind; never infer one from a path or diff text. Keep
// the original paths for requests and use escaped labels only for display.
export function gitFilePresentation(file) {
  if (
    !file ||
    typeof file.path !== 'string' ||
    !file.path ||
    (file.oldPath !== null && (typeof file.oldPath !== 'string' || !file.oldPath))
  )
    return null;
  const labels = {
    added: '追加',
    modified: '変更',
    deleted: '削除',
    renamed: '名前変更',
    copied: 'コピー',
    conflict: '競合',
    type_changed: '種類変更',
    unknown: '不明'
  };
  const kind = typeof file.kind === 'string' && Object.hasOwn(labels, file.kind) ? file.kind : 'unknown';
  const [path, oldPath] = fileReferenceLabels([
    { path: file.path },
    ...(file.oldPath === null ? [] : [{ path: file.oldPath }])
  ]);
  return { kind, status: labels[kind], path: oldPath ? `${oldPath} → ${path}` : path };
}

export function itemText(item) {
  if (item.kind === 'user')
    return [
      item.text,
      ...(item.images ?? []).map((image) => `[image: ${image.mimeType}]`),
      ...fileReferenceLabels(item.references).map((label) => `[file link: ${label}]`)
    ]
      .filter(Boolean)
      .join('\n');
  if (['assistant', 'thought', 'notice'].includes(item.kind)) return item.text;
  if (item.kind === 'plan') {
    if (!Array.isArray(item.entries)) return 'プランを読み取れませんでした。';
    return item.entries
      .map((entry) => {
        const value = planEntryPresentation(entry);
        return `[${value.status} / 優先度: ${value.priority}] ${value.content}`;
      })
      .join('\n');
  }
  if (item.kind === 'tool') {
    const { id, kind, at, turn, closed, toolKind, ...tool } = item;
    return JSON.stringify({ ...tool, ...(toolKind ? { kind: toolKind } : {}) }, null, 2);
  }
  return JSON.stringify(item, null, 2);
}

export function transcriptMarkdown(items, metadata = {}) {
  const lines = [
    `# ${metadata.alias || metadata.title || 'Copilot session'}`,
    '',
    `Session: ${metadata.sessionId ?? ''}`,
    `Directory: ${metadata.cwd ?? ''}`,
    `Recorded branch: ${metadata.branch ?? 'unknown'}`,
    ''
  ];
  for (const item of items) lines.push(`## ${item.kind} (${item.at ?? ''})`, '', itemText(item), '');
  return lines.join('\n');
}
