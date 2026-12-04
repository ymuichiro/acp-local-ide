/** Locate an explicit @ query at the caret without interpreting email addresses. */
export function mentionAtCaret(text, start, end, composing = false) {
  if (
    composing ||
    typeof text !== 'string' ||
    !Number.isInteger(start) ||
    start !== end ||
    start < 0 ||
    start > text.length
  )
    return null;
  const match = /(^|\s)@([^\s@]+)$/u.exec(text.slice(0, start));
  if (!match || new TextEncoder().encode(match[2]).length > 256) return null;
  return { start: match.index + match[1].length, end: start, query: match[2] };
}

/** Only replace a mention if the exact query selected is still present. */
export function removeSelectedMention(text, mention) {
  if (!mention || text.slice(mention.start, mention.end) !== `@${mention.query}`) return null;
  return text.slice(0, mention.start) + text.slice(mention.end);
}
