const key = 'acp-local-ide-existing-pending-submission';

// These server responses occur before a user event or CLI prompt is written.
// Other HTTP failures can follow a committed send and must remain uncertain.
export function submissionRejectedBeforeSend(error) {
  return (
    error?.status === 409 &&
    ['reference_changed', 'command_rejected', 'agent_images_not_advertised', 'prompt_not_ready'].includes(
      error?.details?.kind
    )
  );
}

export function readPendingSubmission(storage) {
  const raw = storage.getItem(key);
  if (raw === null) return null;
  try {
    const value = JSON.parse(raw);
    if (
      value?.version === 1 &&
      typeof value.identity === 'string' &&
      value.identity &&
      typeof value.epoch === 'string' &&
      value.epoch &&
      typeof value.operationId === 'string' &&
      /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(value.operationId) &&
      typeof value.digest === 'string' &&
      /^[0-9a-f]{64}$/.test(value.digest) &&
      (value.confirmedBranch === undefined || (typeof value.confirmedBranch === 'string' && value.confirmedBranch))
    )
      return value;
  } catch {
    /* A corrupted record must not be silently discarded. */
  }
  return { invalid: true };
}

export function writePendingSubmission(storage, value) {
  if (value === null) storage.removeItem(key);
  else storage.setItem(key, JSON.stringify(value));
}

export async function submissionDigest(crypto, text, images, references = []) {
  const contents = [text, images.map(({ mimeType, data }) => [mimeType, data])];
  if (references.length)
    contents.push(references.map(({ workspaceId, path, version }) => [workspaceId, path, version]));
  const bytes = new TextEncoder().encode(JSON.stringify(contents));
  const hash = await crypto.subtle.digest('SHA-256', bytes);
  return Array.from(new Uint8Array(hash), (byte) => byte.toString(16).padStart(2, '0')).join('');
}

export function validReferences(value) {
  if (!Array.isArray(value) || value.length > 8) return false;
  const seen = new Set();
  return value.every((ref) => {
    if (
      !ref ||
      typeof ref !== 'object' ||
      Object.keys(ref).sort().join(',') !== 'path,version,workspaceId' ||
      !Number.isSafeInteger(ref.workspaceId) ||
      ref.workspaceId <= 0 ||
      typeof ref.path !== 'string' ||
      !ref.path ||
      /[\\\0]/.test(ref.path) ||
      ref.path.split('/').some((part) => !part || part === '.' || part === '..') ||
      new TextEncoder().encode(ref.path).length > 4096 ||
      typeof ref.version !== 'string' ||
      !/^[a-f0-9]{64}$/.test(ref.version)
    )
      return false;
    const key = JSON.stringify([ref.workspaceId, ref.path]);
    if (seen.has(key)) return false;
    seen.add(key);
    return true;
  });
}
