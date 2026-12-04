export function draftKey(kind, active, ...parts) {
  if (
    typeof active?.agentProfileId !== 'string' ||
    !active.agentProfileId ||
    typeof active.sessionId !== 'string' ||
    !active.sessionId ||
    !['file', 'goal'].includes(kind) ||
    parts.some((part) => typeof part !== 'string' && !Number.isSafeInteger(part))
  ) {
    throw new Error('下書きの会話を確認できませんでした。');
  }
  return `acp-preview-v2:${JSON.stringify([kind, active.agentProfileId, active.sessionId, ...parts])}`;
}

export function otherAttachmentBytes(drafts, currentKey) {
  let bytes = 0;
  for (const [key, images] of drafts) {
    if (key !== currentKey) bytes += images.reduce((sum, image) => sum + image.size, 0);
  }
  return bytes;
}
