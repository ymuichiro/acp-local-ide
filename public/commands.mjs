export function rustCommandAllowed(name) {
  return ['usage', 'context', 'rename', 'help', 'plan', 'review', 'session'].includes(name);
}

// The server permits only the informational subcommand, not other /session
// operations. Match the inserted text to the same boundary.
export function rustCommandLabel(name) {
  return name === 'session' ? 'session info' : name;
}

export function rustCommandInsertion(name, appendSpace = false) {
  return name === 'session' ? '/session info' : `/${name}${appendSpace ? ' ' : ''}`;
}

export const sendShortcutKey = 'acp-send-shortcut';

export function configureSendShortcut(select, client = globalThis.navigator, storage) {
  const platform = client?.userAgentData?.platform || client?.platform;
  const mac = platform ? /^Mac/i.test(platform) : /Macintosh/i.test(client?.userAgent ?? '');
  const defaultKey = mac ? 'cmd' : 'ctrl';
  for (const option of Array.from(select.options)) {
    if (!mac && option.value === 'cmd') option.remove();
    if (option.value === defaultKey) option.textContent += '（標準）';
  }
  select.value = defaultKey;
  try {
    const saved = (storage ?? globalThis.localStorage).getItem(sendShortcutKey);
    if (Array.from(select.options).some((option) => option.value === saved)) select.value = saved;
  } catch {
    // Storage may be unavailable in a private window.
  }
}

export function composerKeyAction(event, commandsOpen, shortcut) {
  if (event.isComposing || event.keyCode === 229) return null;
  if (commandsOpen) {
    if (event.key === 'Escape') return 'dismiss';
    if (event.key === 'ArrowDown') return 'next';
    if (event.key === 'ArrowUp') return 'previous';
    if (event.key === 'Tab') return 'select';
  }
  if (event.key !== 'Enter' || event.shiftKey || event.altKey || event.repeat || event.defaultPrevented) return null;
  if (event.metaKey && event.ctrlKey) return null;
  const pressed = event.metaKey ? 'cmd' : event.ctrlKey ? 'ctrl' : 'enter';
  return pressed === shortcut ? 'send' : null;
}
