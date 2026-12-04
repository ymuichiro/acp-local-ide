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

export function composerKeyAction(event, commandsOpen) {
  if (event.isComposing || event.keyCode === 229) return null;
  if (commandsOpen) {
    if (event.key === 'Escape') return 'dismiss';
    if (event.key === 'ArrowDown') return 'next';
    if (event.key === 'ArrowUp') return 'previous';
    if (event.key === 'Tab') return 'select';
  }
  if (event.key === 'Enter' && event.ctrlKey) return 'send';
  return null;
}
