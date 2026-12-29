import { buttonProps, statusProps } from './vendor/notelligent-ui/notelligent-ui.mjs';
import { requestApi } from './login.mjs';
import { historyImageUrl, historyMediaUrl, visiblePermissionText } from './history.mjs';
import { contentText } from './model.mjs';

const MAX_MEDIA = 12 * 1024 * 1024;
const BINARY = 'application/octet-stream';
const images = new Set(['image/png', 'image/jpeg', 'image/gif', 'image/webp']);
const audio = new Set(['audio/wav', 'audio/mpeg', 'audio/ogg', 'audio/flac', 'audio/webm', 'audio/mp4']);

export function describeMessageMedia(block) {
  const embedded = block?.type === 'resource';
  if (!embedded && !['image', 'audio'].includes(block?.type)) return null;
  const object = embedded ? block.resource : block;
  const declared = object?.mimeType;
  const mimeType = embedded
    ? BINARY
    : (block.type === 'image' ? images : audio).has(declared) && object.assetMimeType !== BINARY
      ? declared
      : BINARY;
  const data = embedded ? object?.blob : object?.data;
  return {
    mimeType,
    assetId: object?.assetId,
    legacyImage: object?.legacyImage,
    data,
    inline: mimeType === BINARY ? null : block.type,
    available:
      object?.mediaUnavailable !== true &&
      (typeof object?.assetId === 'string' || !!object?.legacyImage || typeof data === 'string')
  };
}

async function mediaBlob(media, { active, credential }) {
  if (media.assetId || media.legacyImage) {
    const url = media.legacyImage ? historyImageUrl(active, media) : historyMediaUrl(active, media);
    const response = await requestApi(url, { cache: 'no-store', headers: { 'X-Copilot-Local-Token': credential } });
    if (!response.ok || response.headers.get('Content-Type') !== media.mimeType)
      throw new Error('添付ファイルを取得できませんでした。');
    const blob = await response.blob();
    if (!blob.size || blob.size > MAX_MEDIA) throw new Error('添付ファイルが表示上限を超えています。');
    return blob;
  }
  const data = media.data;
  if (typeof data !== 'string' || data.length > Math.ceil(MAX_MEDIA / 3) * 4 || !data.length) {
    throw new Error('添付ファイルの内容を確認できませんでした。');
  }
  const bytes = atob(data);
  if (!bytes.length || bytes.length > MAX_MEDIA || btoa(bytes) !== data)
    throw new Error('添付ファイルの内容を確認できませんでした。');
  return new Blob([Uint8Array.from(bytes, (value) => value.charCodeAt(0))], { type: media.mimeType });
}

export function resourceHref(uri) {
  if (typeof uri !== 'string' || uri.length > 8192 || !/^https?:\/\//i.test(uri)) return null;
  try {
    const url = new URL(uri);
    if (url.username || url.password) return null;
    return url.href;
  } catch {
    return null;
  }
}

function sameMedia(a, b) {
  return (
    a.mimeType === b.mimeType &&
    a.inline === b.inline &&
    a.assetId === b.assetId &&
    a.data === b.data &&
    Boolean(a.legacyImage) === Boolean(b.legacyImage) &&
    a.legacyImage?.position === b.legacyImage?.position &&
    a.legacyImage?.pointer === b.legacyImage?.pointer &&
    a.legacyImage?.contentHash === b.legacyImage?.contentHash
  );
}

export function createMessageContent({ document, context }) {
  const urls = new Map();
  const attachments = new WeakMap();
  const node = (tag, text) => {
    const element = document.createElement(tag);
    if (text !== undefined) element.textContent = visiblePermissionText(text);
    return element;
  };

  function appendAttachment(section, media, label, currentContext, previous, key) {
    if (!media.available) {
      section.append(node('p', `${label}を表示できません。`));
      return;
    }
    const retained = previous.get(key);
    if (retained && retained.label === label && sameMedia(retained.media, media)) {
      previous.delete(key);
      section.append(retained.controls);
      return;
    }
    const controls = node('div');
    controls.className = 'message-attachment-controls';
    const attachment = { controls, key, media, label, operation: null };
    attachments.set(controls, attachment);
    const button = node('button', media.inline ? `${label}を表示` : 'ファイルを保存');
    const status = node('p');
    status.setAttribute('role', 'status');
    status.className = statusProps({ className: status.className || '' }).className;
    button.type = 'button';
    button.className = buttonProps({ variant: 'quiet', size: 'compact' }).className;
    button.addEventListener('click', async () => {
      const current = currentContext();
      if (!controls.isConnected || !current || !current.valid() || button.disabled) return;
      attachment.operation = current;
      button.disabled = true;
      status.textContent = '';
      let displayed = false;
      try {
        const blob = await mediaBlob(media, current);
        if (!controls.isConnected || !current.valid()) return;
        const url = URL.createObjectURL(blob);
        if (media.inline) {
          const preview = node(media.inline === 'audio' ? 'audio' : 'img');
          preview.className = 'message-attachment';
          if (media.inline === 'audio') {
            preview.controls = true;
            preview.preload = 'metadata';
          } else preview.alt = label;
          const release = () => {
            URL.revokeObjectURL(url);
            urls.delete(preview);
            attachment.operation = null;
            if (preview.isConnected) preview.replaceWith(button);
          };
          urls.set(preview, { current, release });
          preview.addEventListener(
            'error',
            () => {
              if (!urls.has(preview)) return;
              release();
              if (controls.isConnected && current.valid()) status.textContent = `${label}を開けませんでした。`;
            },
            { once: true }
          );
          preview.src = url;
          button.replaceWith(preview);
          displayed = true;
        } else {
          const link = node('a');
          link.href = url;
          link.download = 'acp-attachment.bin';
          controls.append(link);
          link.click();
          link.remove();
          setTimeout(() => URL.revokeObjectURL(url), 1000);
        }
      } catch (error) {
        if (controls.isConnected && current.valid()) status.textContent = error.message;
      } finally {
        if (!displayed) attachment.operation = null;
        button.disabled = false;
      }
    });
    controls.append(button, status);
    section.append(controls);
  }

  function append(target, key, blocks, renderText, currentContext, previous) {
    for (const [index, block] of blocks.entries()) {
      if (block?.type === 'text' && typeof block.text === 'string') {
        target.append(renderText(block.text));
        continue;
      }
      const section = node('section');
      section.className = 'message-resource';
      const slot = JSON.stringify([key, index]);
      if (block?.type === 'resource_link') {
        const name = [block.title, block.name].find((value) => typeof value === 'string' && value) || 'リソース';
        const href = resourceHref(block.uri);
        const title = node(href ? 'a' : 'p', name);
        if (href) {
          title.href = href;
          title.target = '_blank';
          title.rel = 'noopener noreferrer';
        }
        section.append(title, node('p', typeof block.uri === 'string' ? block.uri : ''));
        if (typeof block.description === 'string') section.append(node('p', block.description));
      } else if (block?.type === 'resource') {
        const resource = block.resource;
        section.append(node('p', typeof resource?.uri === 'string' ? resource.uri : '埋め込みリソース'));
        if (typeof resource?.text === 'string') section.append(node('pre', resource.text));
        else appendAttachment(section, describeMessageMedia(block), 'リソース', currentContext, previous, slot);
      } else if (['image', 'audio'].includes(block?.type)) {
        if (typeof block.mimeType === 'string') section.append(node('p', block.mimeType));
        appendAttachment(
          section,
          describeMessageMedia(block),
          block.type === 'audio' ? '音声プレーヤー' : '画像',
          currentContext,
          previous,
          slot
        );
      } else {
        section.append(node('p', contentText(block) || '内容を表示できません。'));
      }
      target.append(section);
    }
  }

  function beforeRender(root, currentContext = context) {
    const previous = new Map();
    for (const controls of root.querySelectorAll('.message-attachment-controls')) {
      const attachment = attachments.get(controls);
      if (attachment?.operation?.valid()) previous.set(attachment.key, attachment);
    }
    return (target, key, blocks, renderText) => append(target, key, blocks, renderText, currentContext, previous);
  }

  function prune() {
    for (const [node, { current, release }] of urls) {
      if (!node.isConnected || !current.valid()) release();
    }
  }

  return { beforeRender, prune };
}
