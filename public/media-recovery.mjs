import { buttonProps, statusProps } from './vendor/notelligent-ui/notelligent-ui.mjs';
// An unindexed name is not proof that an image is unused. Recovery only copies
// a single verified file, and never deletes or modifies the source.
import { mediaAssetMime } from './history.mjs';
const MAX_NAMES = 4000;
const MAX_MISSING_NAMES = 2000;
const MAX_IMAGE = 12 * 1024 * 1024;
const PAGE_SIZE = 100;

export function validateUnconfirmedMedia(value) {
  if (
    !value ||
    typeof value !== 'object' ||
    Array.isArray(value) ||
    !Array.isArray(value.ids) ||
    value.ids.length > MAX_NAMES ||
    !value.ids.every(mediaAssetMime) ||
    new Set(value.ids).size !== value.ids.length ||
    !Number.isSafeInteger(value.unknownNames) ||
    value.unknownNames < 0 ||
    value.unknownNames > MAX_NAMES ||
    value.ids.length + value.unknownNames > MAX_NAMES ||
    typeof value.namesTruncated !== 'boolean' ||
    typeof value.legacyPresent !== 'boolean'
  ) {
    throw new Error('未確認画像の一覧を読み取れません。');
  }
  return {
    ids: [...value.ids],
    unknownNames: value.unknownNames,
    namesTruncated: value.namesTruncated,
    legacyPresent: value.legacyPresent
  };
}

export function validateMissingMedia(value) {
  if (
    !value ||
    typeof value !== 'object' ||
    Array.isArray(value) ||
    !Array.isArray(value.ids) ||
    value.ids.length > MAX_MISSING_NAMES ||
    !value.ids.every(mediaAssetMime) ||
    new Set(value.ids).size !== value.ids.length ||
    typeof value.truncated !== 'boolean' ||
    typeof value.legacyScanIncomplete !== 'boolean'
  ) {
    throw new Error('欠落画像の一覧を読み取れません。');
  }
  return { ids: [...value.ids], truncated: value.truncated, legacyScanIncomplete: value.legacyScanIncomplete };
}

export async function restoreMissingImage({ id, credential, file, current, fetcher = fetch }) {
  if (
    !mediaAssetMime(id) ||
    typeof credential !== 'string' ||
    !credential ||
    !(file instanceof Blob) ||
    !Number.isSafeInteger(file.size) ||
    file.size < 1 ||
    file.size > MAX_IMAGE ||
    typeof current !== 'function' ||
    !current()
  )
    throw new Error('接続または選択した画像が不正です。');
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 30000);
  try {
    const response = await fetcher('/api/media/missing/restore', {
      method: 'POST',
      cache: 'no-store',
      headers: {
        'X-Copilot-Local-Token': credential,
        'X-Acp-Image-Id': id,
        'X-Acp-Image-Confirm': 'restore-missing-image',
        'Content-Type': 'application/octet-stream'
      },
      body: file,
      signal: controller.signal
    });
    if (!current() || !response.ok) throw new Error('復旧結果を確認できません。');
    const result = await response.json();
    if (!current() || !result || result.restored !== true) throw new Error('復旧結果を確認できません。');
  } finally {
    clearTimeout(timer);
    controller.abort();
  }
}

export async function fetchUnconfirmedImage({ id, credential, current, fetcher = fetch }) {
  if (
    !mediaAssetMime(id) ||
    typeof credential !== 'string' ||
    !credential ||
    typeof current !== 'function' ||
    !current()
  )
    throw new Error('接続または画像が変わりました。');
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(), 30000);
  let reader;
  try {
    const response = await fetcher('/api/media/unconfirmed/export', {
      method: 'POST',
      cache: 'no-store',
      headers: { 'X-Copilot-Local-Token': credential, 'Content-Type': 'application/json' },
      body: JSON.stringify({ id, confirmation: 'export-unconfirmed-image' }),
      signal: controller.signal
    });
    if (!current()) throw new Error('接続が変わったため、画像の保存を中止しました。');
    if (
      !response.ok ||
      response.headers.get('content-type') !== 'application/octet-stream' ||
      !/^attachment(?:;|$)/i.test(response.headers.get('content-disposition') || '')
    ) {
      throw new Error('画像を取得できません。参照やファイルが変わった可能性があります。');
    }
    const length = response.headers.get('content-length');
    if (
      !/^[1-9][0-9]*$/.test(length || '') ||
      !Number.isSafeInteger(Number(length)) ||
      Number(length) > MAX_IMAGE ||
      !response.body
    ) {
      throw new Error('画像のサイズを確認できません。');
    }
    const expected = Number(length),
      chunks = [];
    let received = 0;
    reader = response.body.getReader();
    while (true) {
      const { value, done } = await reader.read();
      if (!current()) throw new Error('接続が変わったため、画像の保存を中止しました。');
      if (done) break;
      if (!(value instanceof Uint8Array) || !value.length || (received += value.length) > expected) {
        throw new Error('画像の受信サイズが不正です。');
      }
      chunks.push(value);
    }
    if (received !== expected) throw new Error('画像の受信が途中で終了しました。');
    return new Blob(chunks, { type: 'application/octet-stream' });
  } catch (error) {
    if (reader) await reader.cancel().catch(() => {});
    throw error;
  } finally {
    clearTimeout(timer);
    controller.abort();
  }
}

function saveImage(document, blob, id) {
  const uri = URL.createObjectURL(blob),
    link = document.createElement('a');
  link.href = uri;
  link.download = `acp-local-ide-recovered.${id.split('.').at(-1)}`;
  document.body.append(link);
  try {
    link.click();
  } finally {
    link.remove();
    setTimeout(() => URL.revokeObjectURL(uri), 10000);
  }
}

export function createMediaRecovery({
  document,
  root,
  context,
  sameContext,
  list,
  listMissing,
  confirm,
  requestImage = fetchUnconfirmedImage,
  restoreImage = restoreMissingImage,
  download = saveImage
}) {
  const button = document.createElement('button');
  button.type = 'button';
  button.className = buttonProps({ variant: 'quiet', size: 'compact' }).className;
  button.textContent = '未確認画像の一覧を表示';
  const status = document.createElement('p');
  status.setAttribute('role', 'status');
  status.className = statusProps({ className: status.className || '' }).className;
  const rows = document.createElement('div');
  const more = document.createElement('button');
  more.type = 'button';
  more.className = buttonProps({ variant: 'quiet', size: 'compact' }).className;
  more.textContent = 'さらに表示';
  more.hidden = true;
  const missing = document.createElement('section');
  missing.className = 'missing-media';
  const heading = document.createElement('h4');
  heading.textContent = '欠落した画像の復旧';
  const missingButton = document.createElement('button');
  missingButton.type = 'button';
  missingButton.className = buttonProps({ variant: 'quiet', size: 'compact' }).className;
  missingButton.className = 'missing-list';
  missingButton.textContent = '欠落した画像を確認';
  const missingStatus = document.createElement('p');
  missingStatus.setAttribute('role', 'status');
  missingStatus.className = statusProps({ className: missingStatus.className || '' }).className;
  const missingRows = document.createElement('div');
  missingRows.className = 'missing-rows';
  const missingMore = document.createElement('button');
  missingMore.type = 'button';
  missingMore.className = buttonProps({ variant: 'quiet', size: 'compact' }).className;
  missingMore.textContent = 'さらに表示';
  missingMore.hidden = true;
  missing.append(heading, missingButton, missingStatus, missingRows, missingMore);
  root.append(button, status, rows, more, missing);
  let generation = 0,
    busy = false,
    entries = [],
    rendered = 0;
  let missingEntries = [],
    missingRendered = 0,
    restored = new Set();
  const update = () => {
    const disabled = busy || !context();
    button.disabled = disabled;
    more.disabled = disabled;
    for (const item of rows.querySelectorAll('button')) item.disabled = disabled;
    missingButton.disabled = disabled;
    missingMore.disabled = disabled;
    for (const row of missingRows.children) {
      const input = row.querySelector('input'),
        restore = row.querySelector('button');
      const completed = restored.has(row.dataset.imageId);
      input.disabled = disabled || completed;
      restore.disabled = disabled || completed || input.files?.length !== 1;
    }
  };
  const invalidate = () => {
    generation++;
    busy = false;
    entries = [];
    rendered = 0;
    rows.replaceChildren();
    more.hidden = true;
    missingEntries = [];
    missingRendered = 0;
    restored = new Set();
    missingRows.replaceChildren();
    missingMore.hidden = true;
    status.textContent = '';
    missingStatus.textContent = '';
    update();
  };
  const appendPage = () => {
    const end = Math.min(entries.length, rendered + PAGE_SIZE);
    for (const id of entries.slice(rendered, end)) {
      const row = document.createElement('p'),
        label = document.createElement('code'),
        save = document.createElement('button');
      label.textContent = id;
      save.type = 'button';
      save.className = buttonProps({ variant: 'quiet', size: 'compact' }).className;
      save.textContent = 'この画像を保存';
      save.setAttribute('aria-label', `${id} を保存`);
      save.addEventListener('click', () => {
        void exportOne(id);
      });
      row.append(label, document.createTextNode(' '), save);
      rows.append(row);
    }
    rendered = end;
    more.hidden = rendered >= entries.length;
    update();
  };
  async function exportOne(id) {
    const ctx = context();
    if (busy || !ctx || !entries.includes(id)) return;
    const version = generation,
      current = () => generation === version && sameContext(ctx);
    busy = true;
    update();
    try {
      const accepted = await confirm(
        `未確認の画像 ${id} をコピーして保存します。画像には機密情報が含まれる場合があり、旧履歴や処理中の会話から参照されている可能性もあります。元の画像は変更・削除しません。続けますか？`
      );
      if (!accepted || !current()) return;
      status.textContent = '画像を確認して保存中…';
      const blob = await requestImage({ id, credential: ctx.credential, current });
      if (!current()) return;
      download(document, blob, id);
      status.textContent = '画像の保存を開始しました。元の画像は変更していません。';
    } catch (_error) {
      if (current())
        status.textContent = '画像を保存できませんでした。参照・ファイル・接続を確認し、一覧を更新してください。';
    } finally {
      if (current()) {
        busy = false;
        update();
      }
    }
  }
  button.addEventListener('click', async () => {
    const ctx = context();
    if (busy || !ctx) return;
    const version = ++generation,
      current = () => generation === version && sameContext(ctx);
    busy = true;
    entries = [];
    rendered = 0;
    rows.replaceChildren();
    more.hidden = true;
    status.textContent = '一覧を取得中…';
    update();
    try {
      const result = validateUnconfirmedMedia(await list(ctx));
      if (!current()) return;
      entries = result.ids;
      status.textContent = `索引された会話記録からの参照が確認できない画像名は ${entries.length} 件です。旧記録や処理中の会話で参照されている場合があり、削除対象の判定ではありません。形式不明の名前 ${result.unknownNames} 件は表示していません。${result.namesTruncated ? '名前の走査は上限で途中終了しました。' : ''}`;
      appendPage();
    } catch (_error) {
      if (current()) status.textContent = '一覧を取得できませんでした。接続を確認して再試行してください。';
    } finally {
      if (current()) {
        busy = false;
        update();
      }
    }
  });
  more.addEventListener('click', () => {
    if (!busy && context()) appendPage();
  });
  const appendMissingPage = () => {
    const end = Math.min(missingEntries.length, missingRendered + PAGE_SIZE);
    for (const id of missingEntries.slice(missingRendered, end)) {
      const row = document.createElement('p'),
        code = document.createElement('code');
      const label = document.createElement('label'),
        input = document.createElement('input'),
        restore = document.createElement('button');
      row.dataset.imageId = id;
      code.textContent = id;
      const mime = mediaAssetMime(id);
      label.append(document.createTextNode(mime.startsWith('image/') ? ' 復旧に使う画像: ' : ' 復旧に使うファイル: '));
      input.type = 'file';
      if (mime !== 'application/octet-stream') input.accept = mime;
      label.append(input);
      input.addEventListener('change', update);
      restore.type = 'button';
      restore.className = buttonProps({ variant: 'primary', size: 'compact' }).className;
      restore.textContent = '選んだ画像で復旧';
      restore.setAttribute('aria-label', `${id} を選んだ画像で復旧`);
      restore.addEventListener('click', () => {
        void restoreOne(id, input);
      });
      row.append(code, label, document.createTextNode(' '), restore);
      missingRows.append(row);
    }
    missingRendered = end;
    missingMore.hidden = missingRendered >= missingEntries.length;
    update();
  };
  async function restoreOne(id, input) {
    const ctx = context(),
      file = input.files?.[0];
    if (busy || !ctx || !missingEntries.includes(id) || restored.has(id) || !file) return;
    if (file.size < 1 || file.size > MAX_IMAGE) {
      missingStatus.textContent = '画像は 1 バイト以上、12 MiB 以下にしてください。';
      return;
    }
    const version = generation,
      current = () => generation === version && sameContext(ctx);
    busy = true;
    update();
    try {
      const accepted = await confirm(
        `欠落した画像 ${id} を、選んだファイルのコピーから復旧します。ハッシュと先頭の形式識別が一致し、保存先が空いている場合だけ作成します。索引情報があればサイズも照合します。既存ファイルは上書きしません。続けますか？`
      );
      if (!accepted || !current() || input.files?.[0] !== file) return;
      missingStatus.textContent = '画像を確認して復旧中…';
      await restoreImage({ id, credential: ctx.credential, file, current });
      if (!current()) return;
      restored.add(id);
      missingStatus.textContent = '画像を復旧しました。';
    } catch (_error) {
      if (current()) missingStatus.textContent = '復旧結果を確認できません。状態を確認してから再試行してください。';
    } finally {
      if (current()) {
        busy = false;
        update();
      }
    }
  }
  missingButton.addEventListener('click', async () => {
    const ctx = context();
    if (busy || !ctx) return;
    const version = ++generation,
      current = () => generation === version && sameContext(ctx);
    busy = true;
    missingEntries = [];
    missingRendered = 0;
    restored = new Set();
    missingRows.replaceChildren();
    missingMore.hidden = true;
    missingStatus.textContent = '一覧を取得中…';
    update();
    try {
      const result = validateMissingMedia(await listMissing(ctx));
      if (!current()) return;
      missingEntries = result.ids;
      missingStatus.textContent = `確認できた記録で参照される欠落画像は ${missingEntries.length} 件です。${result.truncated ? '参照の走査は上限で途中終了しました。' : ''}${result.legacyScanIncomplete ? '旧記録には確認できなかった範囲があります。' : ''}`;
      appendMissingPage();
    } catch (_error) {
      if (current()) missingStatus.textContent = '一覧を取得できませんでした。接続を確認して再試行してください。';
    } finally {
      if (current()) {
        busy = false;
        update();
      }
    }
  });
  missingMore.addEventListener('click', () => {
    if (!busy && context()) appendMissingPage();
  });
  update();
  return { invalidate, update };
}
