export function goalDraftKey(active, workspaceId) {
  if (
    typeof active?.agentProfileId !== 'string' ||
    !active.agentProfileId ||
    typeof active.sessionId !== 'string' ||
    !active.sessionId ||
    (typeof workspaceId !== 'string' && !Number.isSafeInteger(workspaceId))
  ) {
    throw new Error('下書きの会話を確認できませんでした。');
  }
  return `acp-preview-v2:${JSON.stringify(['goal', active.agentProfileId, active.sessionId, workspaceId])}`;
}

export function otherAttachmentBytes(drafts, currentKey) {
  let bytes = 0;
  for (const [key, images] of drafts) {
    if (key !== currentKey) bytes += images.reduce((sum, image) => sum + image.size, 0);
  }
  return bytes;
}
