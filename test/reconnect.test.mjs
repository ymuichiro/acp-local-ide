import test from 'node:test';
import assert from 'node:assert/strict';
import {
  createConnectionCoordinator,
  prepareOlderPage,
  prepareSnapshot,
  scheduleReconnect
} from '../public/reconnect.mjs';

function clock() {
  const tasks = [];
  return {
    schedule: (run, delay) => tasks.push({ run, delay }),
    next: async () => {
      const task = tasks.shift();
      assert.ok(task);
      await task.run();
      return task.delay;
    },
    tasks
  };
}

test('reconnect retries transient failures with bounded backoff and stops on success', async () => {
  const timer = clock(),
    errors = [];
  let attempts = 0;
  scheduleReconnect({
    current: () => true,
    connect: async () => {
      if (++attempts <= 6) throw new Error('offline');
    },
    onError: (error) => errors.push(error.message),
    schedule: timer.schedule
  });
  const delays = [];
  while (timer.tasks.length) delays.push(await timer.next());
  assert.deepEqual(delays, [1000, 2000, 4000, 8000, 16000, 30000, 30000]);
  assert.equal(attempts, 7);
  assert.equal(errors.length, 6);
});

test('reconnect supports the existing screen retry limit', async () => {
  const timer = clock();
  let attempts = 0;
  scheduleReconnect({
    current: () => true,
    connect: async () => {
      if (++attempts < 5) throw new Error('offline');
    },
    onError: () => {},
    delay: 500,
    maxDelay: 5000,
    schedule: timer.schedule
  });
  const delays = [];
  while (timer.tasks.length) delays.push(await timer.next());
  assert.deepEqual(delays, [500, 1000, 2000, 4000, 5000]);
});

test('reconnect stops on authentication failure or when the stream is replaced', async () => {
  for (const status of [401, 403]) {
    const timer = clock(),
      errors = [];
    scheduleReconnect({
      current: () => true,
      connect: async () => {
        throw Object.assign(new Error('denied'), { status });
      },
      onError: (error) => errors.push(error.status),
      schedule: timer.schedule
    });
    await timer.next();
    assert.deepEqual(errors, [status]);
    assert.equal(timer.tasks.length, 0);
  }
  const timer = clock();
  let current = true,
    attempts = 0;
  scheduleReconnect({
    current: () => current,
    connect: async () => {
      attempts++;
      throw new Error('offline');
    },
    onError: () => {
      current = false;
    },
    schedule: timer.schedule
  });
  await timer.next();
  assert.equal(attempts, 1);
  assert.equal(timer.tasks.length, 0);
  current = false;
  scheduleReconnect({
    current: () => current,
    connect: async () => {
      attempts++;
    },
    onError: () => assert.fail('unexpected error'),
    schedule: timer.schedule
  });
  await timer.next();
  assert.equal(attempts, 1);
});

test('a failed attempt cannot schedule a retry after its stream was replaced', async () => {
  const timer = clock();
  let current = true,
    rejectAttempt;
  scheduleReconnect({
    current: () => current,
    connect: () =>
      new Promise((_, reject) => {
        rejectAttempt = reject;
      }),
    onError: () => assert.fail('the old stream must not report an error'),
    schedule: timer.schedule
  });
  const pending = timer.next();
  current = false;
  rejectAttempt(new Error('offline'));
  await pending;
  assert.equal(timer.tasks.length, 0);
});

test('a replaced stream cannot apply history loaded by its old snapshot', async () => {
  const cursor = { source: 'event', position: 4 };
  const snapshot = { active: { rowId: 1, latestCursor: cursor } };
  let current = true,
    resolveHistory;
  const pending = prepareSnapshot(
    snapshot,
    (row, through) => {
      assert.equal(row, 1);
      assert.deepEqual(through, cursor);
      return new Promise((resolve) => {
        resolveHistory = resolve;
      });
    },
    () => current
  );
  current = false;
  resolveHistory({ records: ['old'], nextBefore: null });
  assert.equal(await pending, null);
  assert.deepEqual(
    await prepareSnapshot(
      snapshot,
      async () => ({ records: ['new'], nextBefore: 'more' }),
      () => true
    ),
    { through: cursor, records: ['new'], before: 'more' }
  );
});

test('snapshot page validation happens only for the current stream and rejects an empty response', async () => {
  const snapshot = { active: { rowId: 1, latestCursor: { source: 'event', position: 4 } } };
  let current = true,
    resolveHistory,
    validations = 0;
  const pending = prepareSnapshot(
    snapshot,
    () =>
      new Promise((resolve) => {
        resolveHistory = resolve;
      }),
    () => current,
    () => {
      validations++;
      throw new Error('invalid');
    }
  );
  current = false;
  resolveHistory(null);
  assert.equal(await pending, null);
  assert.equal(validations, 0);
  await assert.rejects(
    prepareSnapshot(
      snapshot,
      async () => null,
      () => true,
      (page) => {
        assert.equal(page, null);
        throw new Error('invalid');
      }
    ),
    /invalid/
  );
});

test('older history is applied only once and discarded after a snapshot change', async () => {
  const cursor = { position: 10 },
    through = { position: 20 };
  let before = cursor,
    watermark = through,
    resolveFirst,
    resolveSecond;
  const apply = async (load) => {
    const capturedBefore = before,
      capturedThrough = watermark;
    const page = await prepareOlderPage(load, () => before === capturedBefore && watermark === capturedThrough);
    if (page) before = page.nextBefore;
    return page;
  };
  const first = apply(
    () =>
      new Promise((resolve) => {
        resolveFirst = resolve;
      })
  );
  const second = apply(
    () =>
      new Promise((resolve) => {
        resolveSecond = resolve;
      })
  );
  resolveSecond({ records: ['old'], nextBefore: { position: 5 } });
  assert.deepEqual((await second).records, ['old']);
  resolveFirst({ records: ['old'], nextBefore: { position: 5 } });
  assert.equal(await first, null);
  const stale = apply(
    () =>
      new Promise((resolve) => {
        resolveFirst = resolve;
      })
  );
  watermark = { position: 20 };
  resolveFirst({ records: ['stale'], nextBefore: null });
  assert.equal(await stale, null);
});

function coordinatorClock() {
  const tasks = [];
  return {
    schedule: (run, delay) => {
      const task = { run, delay };
      tasks.push(task);
      return task;
    },
    cancel: (task) => {
      const index = tasks.indexOf(task);
      if (index >= 0) tasks.splice(index, 1);
    },
    next: async () => {
      const task = tasks.shift();
      assert.ok(task);
      task.run();
      await new Promise((resolve) => setImmediate(resolve));
      return task.delay;
    },
    tasks
  };
}

test('renewed credentials survive connection failures and old stream warnings', async () => {
  const timer = coordinatorClock(),
    connections = [],
    errors = [];
  let token = 'old',
    rotations = 0,
    failures = 0;
  const coordinator = createConnectionCoordinator({
    getToken: () => token,
    setToken: (value) => {
      token = value;
    },
    rotate: async (credential) => {
      assert.equal(credential, 'old');
      rotations++;
      return 'new';
    },
    connect: async (credential, current) => {
      connections.push({ credential, current });
      if (credential === 'new' && failures++ === 0) throw new Error('offline');
    },
    onError: (error) => errors.push(error.message),
    onAuthError: () => assert.fail('unexpected authentication failure'),
    schedule: timer.schedule,
    cancel: timer.cancel
  });
  await coordinator.start('old');
  await coordinator.renew();
  assert.equal(token, 'new');
  assert.equal(connections[0].current(), false);
  coordinator.expiring('old');
  coordinator.disconnected('old');
  assert.equal(rotations, 1);
  assert.deepEqual(
    connections.map((item) => item.credential),
    ['old', 'new']
  );
  assert.deepEqual(errors, ['offline']);
  const retry = timer.tasks.find((task) => task.delay === 1000);
  assert.ok(retry);
  timer.tasks.splice(timer.tasks.indexOf(retry), 1);
  await retry.run();
  assert.deepEqual(
    connections.map((item) => item.credential),
    ['old', 'new', 'new']
  );
  assert.equal(token, 'new');
});

test('lost renewal responses are retried with the old credential until authentication fails', async () => {
  const timer = coordinatorClock(),
    credentials = [],
    errors = [];
  let token = 'old',
    attempts = 0,
    authFailures = 0;
  const coordinator = createConnectionCoordinator({
    getToken: () => token,
    setToken: (value) => {
      token = value;
    },
    connect: async () => {},
    rotate: async (credential) => {
      credentials.push(credential);
      if (++attempts < 3) throw new Error('response lost');
      throw Object.assign(new Error('expired'), { status: 401 });
    },
    onError: (error) => errors.push(error.message),
    onAuthError: () => {
      authFailures++;
    },
    schedule: timer.schedule,
    cancel: timer.cancel
  });
  await coordinator.renew();
  assert.equal(token, 'old');
  assert.equal(await timer.next(), 1000);
  assert.equal(await timer.next(), 2000);
  assert.deepEqual(credentials, ['old', 'old', 'old']);
  assert.deepEqual(errors, ['response lost', 'response lost']);
  assert.equal(token, '');
  assert.equal(authFailures, 1);
  assert.equal(timer.tasks.length, 0);
});

test('an old reconnect rejection cannot discard a renewal in flight', async () => {
  let token = 'old',
    resolveRotation,
    rejectConnection,
    authFailures = 0;
  const connected = [];
  const coordinator = createConnectionCoordinator({
    getToken: () => token,
    setToken: (value) => {
      token = value;
    },
    connect: (credential) => {
      connected.push(credential);
      if (credential === 'old')
        return new Promise((_, reject) => {
          rejectConnection = reject;
        });
      return Promise.resolve();
    },
    rotate: () =>
      new Promise((resolve) => {
        resolveRotation = resolve;
      }),
    onError: () => assert.fail('unexpected error'),
    onAuthError: () => {
      authFailures++;
    },
    schedule: () => ({}),
    cancel: () => {}
  });
  const oldConnection = coordinator.start('old');
  const renewal = coordinator.renew();
  rejectConnection(Object.assign(new Error('expired'), { status: 401 }));
  await oldConnection;
  assert.equal(token, 'old');
  resolveRotation('new');
  await renewal;
  assert.equal(token, 'new');
  assert.equal(authFailures, 0);
  assert.deepEqual(connected, ['old', 'new']);
});

test('a late renewal response cannot replace a newer credential', async () => {
  let token = 'old',
    resolveRotation;
  const coordinator = createConnectionCoordinator({
    getToken: () => token,
    setToken: (value) => {
      token = value;
    },
    connect: async () => assert.fail('stale renewal must not connect'),
    rotate: () =>
      new Promise((resolve) => {
        resolveRotation = resolve;
      }),
    onError: () => assert.fail('unexpected error'),
    onAuthError: () => assert.fail('unexpected authentication failure'),
    schedule: () => ({}),
    cancel: () => {}
  });
  const renewal = coordinator.renew();
  token = 'newer';
  resolveRotation('late');
  await renewal;
  assert.equal(token, 'newer');
});

test('a rejected replacement credential is not hidden by the preceding renewal', async () => {
  let token = 'old',
    authFailures = 0;
  const coordinator = createConnectionCoordinator({
    getToken: () => token,
    setToken: (value) => {
      token = value;
    },
    connect: async () => {
      throw Object.assign(new Error('denied'), { status: 401 });
    },
    rotate: async () => 'new',
    onError: () => assert.fail('unexpected error'),
    onAuthError: () => {
      authFailures++;
    },
    schedule: () => ({}),
    cancel: () => {}
  });
  await coordinator.renew();
  await new Promise((resolve) => setImmediate(resolve));
  assert.equal(token, '');
  assert.equal(authFailures, 1);
});

test('a disconnected stream reconnects with a delay and does not spin', async () => {
  const timer = coordinatorClock();
  let token = 'token',
    attempts = 0;
  const coordinator = createConnectionCoordinator({
    getToken: () => token,
    setToken: (value) => {
      token = value;
    },
    connect: async () => {
      attempts++;
    },
    rotate: async () => 'new',
    onError: () => assert.fail('unexpected error'),
    onAuthError: () => assert.fail('unexpected authentication failure'),
    schedule: timer.schedule,
    cancel: timer.cancel
  });
  coordinator.disconnected('token');
  assert.equal(attempts, 0);
  assert.equal(await timer.next(), 1000);
  assert.equal(attempts, 1);
});
