export function scheduleReconnect({
  connect,
  current,
  onError,
  delay = 1000,
  maxDelay = 30000,
  schedule = setTimeout
}) {
  schedule(async () => {
    if (!current()) return;
    try {
      await connect();
    } catch (error) {
      if (!current()) return;
      onError(error);
      if (error.status !== 401 && error.status !== 403 && current()) {
        scheduleReconnect({ connect, current, onError, delay: Math.min(delay * 2, maxDelay), maxDelay, schedule });
      }
    }
  }, delay);
}

export async function prepareSnapshot(snapshot, loadHistory, current, validatePage = (page) => page) {
  const through = snapshot.active?.latestCursor || null;
  const page = snapshot.active?.rowId && through ? await loadHistory(snapshot.active.rowId, through) : null;
  if (!current()) return null;
  if (snapshot.active?.rowId && through) validatePage(page, through);
  return { through, records: page?.records || [], before: page?.nextBefore || null };
}

export async function prepareOlderPage(loadHistory, current) {
  const page = await loadHistory();
  return current() ? page : null;
}

export function createConnectionCoordinator({
  getToken,
  setToken,
  connect,
  rotate,
  onError,
  onAuthError,
  schedule = setTimeout,
  cancel = clearTimeout
}) {
  let generation = 0,
    renewalPromise = null,
    renewalCredential = null,
    renewalTimer = null,
    renewalRetry = false,
    renewalDelay = 1000;
  const authorized = (error) => error.status !== 401 && error.status !== 403;
  function resetRenewalTimer() {
    if (renewalTimer !== null) cancel(renewalTimer);
    renewalTimer = null;
  }
  function expire(credential) {
    if (getToken() !== credential) return;
    generation++;
    resetRenewalTimer();
    renewalRetry = false;
    setToken('');
    onAuthError();
  }
  function start(credential, delayed = false) {
    const currentGeneration = ++generation;
    const current = () => generation === currentGeneration && getToken() === credential && Boolean(credential);
    const report = (error) => {
      if (!authorized(error)) {
        if (renewalCredential !== credential && !renewalRetry) expire(credential);
      } else onError(error);
    };
    const attempt = () => connect(credential, current);
    if (delayed) {
      scheduleReconnect({ connect: attempt, current, onError: report, schedule });
      return Promise.resolve();
    }
    return attempt().catch((error) => {
      if (!current()) return;
      report(error);
      if (authorized(error) && current()) {
        scheduleReconnect({ connect: attempt, current, onError: report, schedule });
      }
    });
  }
  function scheduleRenewal() {
    resetRenewalTimer();
    renewalRetry = false;
    renewalDelay = 1000;
    renewalTimer = schedule(
      () => {
        renewalTimer = null;
        void renew();
      },
      11 * 60 * 60 * 1000
    );
  }
  function renew() {
    if (renewalPromise) return renewalPromise;
    const credential = getToken();
    if (!credential) return Promise.resolve();
    resetRenewalTimer();
    renewalRetry = false;
    renewalCredential = credential;
    renewalPromise = (async () => {
      try {
        const next = await rotate(credential);
        if (getToken() !== credential) return;
        setToken(next);
        scheduleRenewal();
        void start(next);
      } catch (error) {
        if (getToken() !== credential) return;
        if (!authorized(error)) {
          expire(credential);
          return;
        }
        onError(error);
        renewalRetry = true;
        const delay = renewalDelay;
        renewalDelay = Math.min(delay * 2, 16000);
        renewalTimer = schedule(() => {
          renewalTimer = null;
          void renew();
        }, delay);
      }
    })();
    return renewalPromise.finally(() => {
      renewalPromise = null;
      renewalCredential = null;
    });
  }
  return {
    start,
    disconnected: (credential) => {
      if (getToken() === credential) void start(credential, true);
    },
    expiring: (credential) => {
      if (getToken() === credential) void renew();
    },
    renew,
    scheduleRenewal
  };
}
