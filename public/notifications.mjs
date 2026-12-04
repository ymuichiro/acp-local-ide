/** Settings are local to this browser origin; no prompt, tool input or token is stored. */
export const notificationDefaults = Object.freeze({
  enabled: true,
  complete: true,
  approval: true,
  error: true,
  sound: false
});
export const notificationStorageKey = 'copilot-local-notifications-v1';
export const notificationPreferenceKeys = Object.freeze(['complete', 'approval', 'error', 'sound']);

export function notificationPreferenceState(state) {
  if (
    !state ||
    typeof state !== 'object' ||
    Array.isArray(state) ||
    Object.keys(state).length !== 3 ||
    !Number.isSafeInteger(state.revision) ||
    state.revision < 0 ||
    typeof state.configured !== 'boolean' ||
    (state.configured ? state.revision < 1 : state.revision !== 0) ||
    !state.values ||
    typeof state.values !== 'object' ||
    Array.isArray(state.values) ||
    Object.keys(state.values).length !== notificationPreferenceKeys.length ||
    notificationPreferenceKeys.some((key) => typeof state.values[key] !== 'boolean')
  ) {
    throw new Error('通知設定を確認できません。');
  }
  return {
    revision: state.revision,
    configured: state.configured,
    values: Object.fromEntries(notificationPreferenceKeys.map((key) => [key, state.values[key]]))
  };
}

export function loadNotificationSettings(storage) {
  let saved = {};
  try {
    const value = JSON.parse(storage?.getItem(notificationStorageKey) ?? '{}');
    if (value && typeof value === 'object' && !Array.isArray(value)) saved = value;
  } catch {
    /* Private browsing can disable storage; use in-memory defaults. */
  }
  return Object.fromEntries(
    Object.entries(notificationDefaults).map(([key, value]) => [
      key,
      typeof saved[key] === 'boolean' ? saved[key] : value
    ])
  );
}

export function notificationPage(page, before, previous = []) {
  const cursor = (value) => Number.isSafeInteger(value) && value > 0;
  const optionalText = (value) => value === null || typeof value === 'string';
  if (
    (before !== null && !cursor(before)) ||
    !Array.isArray(previous) ||
    !page ||
    !Array.isArray(page.notifications) ||
    page.notifications.length > 25 ||
    typeof page.desktopEnabled !== 'boolean' ||
    (page.nextBefore !== null && !cursor(page.nextBefore)) ||
    previous.length + page.notifications.length > 5000 ||
    (previous.length && (before === null || previous.at(-1).cursor !== before)) ||
    (!previous.length && before !== null)
  ) {
    throw new Error('通知の一覧を確認できません。');
  }
  const ids = new Set(previous.map((notice) => notice.id));
  let last = before;
  for (const notice of page.notifications) {
    if (
      !notice ||
      !cursor(notice.cursor) ||
      (last !== null && notice.cursor >= last) ||
      typeof notice.id !== 'string' ||
      !notice.id ||
      ids.has(notice.id) ||
      (notice.sessionId !== null && !cursor(notice.sessionId)) ||
      !optionalText(notice.agentSessionId) ||
      !optionalText(notice.agentProfileId) ||
      typeof notice.kind !== 'string' ||
      !notice.kind ||
      !optionalText(notice.at) ||
      typeof notice.read !== 'boolean' ||
      typeof notice.resolved !== 'boolean' ||
      !optionalText(notice.resolution)
    ) {
      throw new Error('通知の識別情報を確認できません。');
    }
    ids.add(notice.id);
    last = notice.cursor;
  }
  if (page.nextBefore !== null && (!page.notifications.length || page.nextBefore !== last)) {
    throw new Error('通知の続きの位置を確認できません。');
  }
  return {
    notifications: [...previous, ...page.notifications],
    nextBefore: page.nextBefore,
    desktopEnabled: page.desktopEnabled,
    preferences: notificationPreferenceState(page.preferences)
  };
}
