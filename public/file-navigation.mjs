// Search line numbers describe the saved file, not an independently edited draft.
export function searchLineOffset({ diskText, displayedText, actualVersion, expectedVersion, line }) {
  if (
    typeof diskText !== 'string' ||
    typeof displayedText !== 'string' ||
    typeof actualVersion !== 'string' ||
    typeof expectedVersion !== 'string' ||
    !/^[a-f0-9]{64}$/.test(actualVersion) ||
    !/^[a-f0-9]{64}$/.test(expectedVersion) ||
    actualVersion !== expectedVersion ||
    !Number.isSafeInteger(line) ||
    line < 1 ||
    line > 1024 * 1024
  ) {
    return { status: 'changed' };
  }
  if (diskText.includes('\r') && /[\r\n]/.test(diskText.replaceAll('\r\n', ''))) return { status: 'changed' };
  const normalized = diskText.replaceAll('\r\n', '\n');
  if (displayedText !== normalized) return { status: 'draft' };
  let offset = 0;
  for (let number = 1; number < line; number++) {
    const next = normalized.indexOf('\n', offset);
    if (next < 0 || next === normalized.length - 1) return { status: 'changed' };
    offset = next + 1;
  }
  return { status: 'ready', offset };
}

export function positionSearchLine(textarea, line, offset, focus) {
  if (focus) textarea.focus({ preventScroll: true });
  textarea.setSelectionRange(offset, offset);
  const style = textarea.ownerDocument.defaultView.getComputedStyle(textarea);
  const height = Number.parseFloat(style.lineHeight) || Number.parseFloat(style.fontSize) * 1.2;
  if (Number.isFinite(height) && height > 0)
    textarea.scrollTop = Math.max(0, (line - 1) * height - textarea.clientHeight / 2);
  if (focus) textarea.scrollIntoView({ block: 'nearest' });
}
