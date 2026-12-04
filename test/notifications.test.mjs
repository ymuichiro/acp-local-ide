import test from 'node:test';
import assert from 'node:assert/strict';
import {
  loadNotificationSettings,
  notificationDefaults,
  notificationStorageKey,
  notificationPage,
  notificationPreferenceState
} from '../public/notifications.mjs';

test('Notification preferences keep only explicit booleans and can tolerate storage rejection', () => {
  assert.deepEqual(loadNotificationSettings(null), notificationDefaults);
  const storage = {
    getItem: (key) => {
      assert.equal(key, notificationStorageKey);
      return JSON.stringify({ complete: false, sound: true, enabled: 'false', error: null, unwanted: true });
    }
  };
  assert.deepEqual(loadNotificationSettings(storage), {
    enabled: true,
    complete: false,
    approval: true,
    error: true,
    sound: true
  });
  assert.deepEqual(loadNotificationSettings({ getItem: () => '{broken' }), notificationDefaults);
  assert.deepEqual(
    loadNotificationSettings({
      getItem: () => {
        throw new Error('Storage blocked');
      }
    }),
    notificationDefaults
  );
});

test('SQLite notification preferences reject ambiguous revisions and values', () => {
  const values = { complete: true, approval: false, error: true, sound: false };
  assert.deepEqual(notificationPreferenceState({ revision: 1, configured: true, values }), {
    revision: 1,
    configured: true,
    values
  });
  for (const invalid of [
    null,
    { revision: 0, configured: true, values },
    { revision: 1, configured: false, values },
    { revision: Number.MAX_SAFE_INTEGER + 1, configured: true, values },
    { revision: 1, configured: true, values: { ...values, sound: 'false' } },
    { revision: 1, configured: true, values: { ...values, extra: true } },
    { revision: 1, configured: true, values, extra: true }
  ])
    assert.throws(() => notificationPreferenceState(invalid));
});

test('Rust notification pages preserve legacy values while enforcing exclusive boundaries and identities', () => {
  const notice = (cursor, id) => ({
    cursor,
    id,
    sessionId: null,
    agentSessionId: 'orphan',
    agentProfileId: null,
    kind: 'legacy-kind',
    at: null,
    read: false,
    resolved: true,
    resolution: null
  });
  const page = (notifications, nextBefore = null) => ({
    notifications,
    nextBefore,
    desktopEnabled: false,
    preferences: {
      revision: 0,
      configured: false,
      values: { complete: true, approval: true, error: true, sound: false }
    }
  });
  const first = notificationPage(page([notice(9, 'a'), notice(7, 'b')], 7), null);
  const combined = notificationPage(page([notice(6, 'c')]), 7, first.notifications);
  assert.deepEqual(
    combined.notifications.map((row) => row.id),
    ['a', 'b', 'c']
  );
  for (const invalid of [
    page([notice(7, 'c')]),
    page([notice(6, 'a')]),
    page([notice(6, 'c'), notice(8, 'd')]),
    page([notice(6, 'c')], 5),
    page([], 5),
    page([{ ...notice(6, 'c'), read: 0 }]),
    page([{ ...notice(6, 'c'), sessionId: '1' }]),
    { ...page([]), desktopEnabled: 'false' },
    { ...page([]), preferences: null }
  ])
    assert.throws(() => notificationPage(invalid, 7, first.notifications));
  assert.throws(() => notificationPage(page([notice(6, 'c')]), 8, first.notifications));
  assert.throws(() => notificationPage(page([notice(6, 'c')]), null, first.notifications));
  assert.throws(() => notificationPage(page([notice(6, 'c')]), 7));
});
