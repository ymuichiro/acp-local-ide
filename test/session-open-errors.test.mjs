import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import { requestedStartupModel } from '../public/model.mjs';
import { closeDialog } from '../public/vendor/notelligent-ui/notelligent-ui.mjs';

// Exercise the actual open orchestration with a controlled event-stream state.
// No browser, agent process, network, or user data is involved.
function fixture(reply, confirm = () => true) {
  const source = readFileSync(new URL('../public/app.mjs', import.meta.url), 'utf8');
  const begin = source.indexOf('async function openRustSession(');
  const end = source.indexOf('\nasync function resumeRustSession(', begin);
  assert.ok(begin >= 0 && end > begin, 'open orchestration must be present');
  const active = { sessionId: 'active', epoch: 'epoch', cwd: '/active' };
  const row = { rowId: 2, agentProfileId: 'profile', sessionId: 'saved', cwd: '/saved' };
  const scope = {
    S: { active, workspaces: ['/active', '/saved'] },
    imageReading: false,
    online: true,
    token: 'test-token',
    displayedError: null,
    workspaceApprovalErrors: new WeakMap(),
    savedSessionRecoveries: new WeakMap(),
    closeDialog,
    errorDialog: {
      localName: 'dialog',
      showModal() {},
      open: true,
      close() {
        this.open = false;
      }
    },
    rustActiveGeneration: 4,
    rustListGeneration: 7,
    viewIntentGeneration: 9,
    rustActiveTarget: (item) => ({ sessionId: item.sessionId, epoch: item.epoch }),
    sessionIdentity: (item) => item?.sessionId ?? null,
    rustSavedHistoryCurrent: (item) => item === row,
    confirm,
    waitForRustOpened: async () => {},
    returnToLive: () => {},
    leaveRustPreviewForOpen: () => {}
  };
  const calls = [];
  scope.api = async (path, body) => {
    calls.push({ path, body: structuredClone(body) });
    return reply(scope, calls.length);
  };
  const open = vm.runInNewContext(`(${source.slice(begin, end)})`, scope);
  const destination = {
    row,
    session: { rowId: row.rowId, agentProfileId: row.agentProfileId, agentSessionId: row.sessionId, workspace: row.cwd }
  };
  return { open: () => open(destination, 'inherit'), scope, calls };
}

test('missing saved session shows the agent error after the old session closes', async () => {
  const missing = Object.assign(new Error('保存した会話を再開できません'), {
    status: 404,
    details: { kind: 'agent_load_resource_not_found' }
  });
  const f = fixture(
    (scope) => {
      // The engine announces this normal transition before the failed response.
      scope.S.active = null;
      scope.rustActiveGeneration++;
      throw missing;
    },
    () => assert.fail('the missing session must not trigger a confirmation')
  );
  await assert.rejects(f.open(), (error) => error === missing);
  assert.equal(f.calls.length, 1, 'a failed load must not create or retry a session');
  assert.equal(f.calls[0].body.session.workspace, '/saved');
});

test('unconfirmed process cleanup is not hidden by the expected active-session transition', async () => {
  const cleanup = Object.assign(new Error('エージェントの停止を確認できません'), {
    status: 409,
    details: { kind: 'agent_process_cleanup_unconfirmed' }
  });
  const f = fixture(
    (scope) => {
      scope.S.active = null;
      scope.rustActiveGeneration++;
      throw cleanup;
    },
    () => assert.fail('cleanup failure must not trigger a confirmation')
  );
  await assert.rejects(f.open(), (error) => error === cleanup);
  assert.equal(f.calls.length, 1);
});

test('a branch confirmation cannot retry after the target changed', async () => {
  let confirmations = 0;
  const f = fixture(
    (scope) => {
      scope.S.active = null;
      scope.rustActiveGeneration++;
      throw Object.assign(new Error('branch changed'), {
        status: 409,
        details: { kind: 'branch_changed', recorded: 'before', current: 'after' }
      });
    },
    () => {
      confirmations++;
      return true;
    }
  );
  await assert.rejects(f.open(), /会話または一覧が変わった/);
  assert.equal(confirmations, 0);
  assert.equal(f.calls.length, 1);
});

test('an unchanged branch confirmation retries only with the displayed branch', async () => {
  const f = fixture((_scope, attempt) => {
    if (attempt === 1)
      throw Object.assign(new Error('branch changed'), {
        status: 409,
        details: { kind: 'branch_changed', recorded: 'before', current: 'after' }
      });
    return { sessionId: 'saved', epoch: 'new-epoch' };
  });
  const opened = await f.open();
  assert.equal(opened.followed, true);
  assert.equal(f.calls.length, 2);
  assert.equal(f.calls[1].body.confirmedBranch, 'after');
});

test('the existing view rejects a confirmation if the active session changed away and back', async () => {
  let f;
  f = fixture(
    () => {
      throw Object.assign(new Error('branch changed'), {
        status: 409,
        details: { kind: 'branch_changed', recorded: 'before', current: 'after' }
      });
    },
    () => {
      f.scope.rustActiveGeneration += 2;
      return true;
    }
  );
  await assert.rejects(f.open(), /会話または一覧が変わった/);
  assert.equal(f.calls.length, 1);
});

test('successful reopening clears only the matching workspace approval error', async () => {
  const approval = Object.assign(new Error('approval required'), {
    status: 409,
    details: { kind: 'workspace_approval_required' }
  });
  const f = fixture((_scope, attempt) => {
    if (attempt === 1) throw approval;
    return { sessionId: 'saved', epoch: 'new-epoch' };
  });
  await assert.rejects(f.open(), (error) => error === approval);
  f.scope.displayedError = approval;
  await f.open();
  assert.equal(f.scope.errorDialog.open, false);
  assert.equal(f.scope.displayedError, null);
});

test('a newer error or a different connection is preserved after reopening', async () => {
  for (const change of [
    (scope) => {
      scope.displayedError = new Error('another failure');
    },
    (scope) => {
      scope.token = 'new-token';
    }
  ]) {
    const approval = Object.assign(new Error('approval required'), {
      status: 409,
      details: { kind: 'workspace_approval_required' }
    });
    const f = fixture((_scope, attempt) => {
      if (attempt === 1) throw approval;
      return { sessionId: 'saved', epoch: 'new-epoch' };
    });
    await assert.rejects(f.open(), (error) => error === approval);
    f.scope.displayedError = approval;
    change(f.scope);
    const visibleError = f.scope.displayedError;
    await f.open();
    assert.equal(f.scope.errorDialog.open, true);
    assert.equal(f.scope.displayedError, visibleError);
  }
});

function resumeFixture(reply, storage = new Map()) {
  const source = readFileSync(new URL('../public/app.mjs', import.meta.url), 'utf8');
  const begin = source.indexOf('async function resumeRustSession(');
  const end = source.indexOf('\nasync function setConfig(', begin);
  assert.ok(begin >= 0 && end > begin, 'resume orchestration must be present');
  const row = { rowId: 2, agentProfileId: 'profile', sessionId: 'saved', cwd: '/saved' };
  const scope = {
    pending: false,
    online: true,
    token: 'test-token',
    viewIntentGeneration: 9,
    rustActiveGeneration: 4,
    previewSession: null,
    pendingPreviewTarget: null,
    revealConversation: () => {
      scope.revealed++;
    },
    revealed: 0,
    floating: null,
    document: { querySelector: () => null },
    S: { phase: 'idle', bootId: 'boot', active: { sessionId: 'other' }, workspaces: ['/other', '/saved'] },
    displayedError: null,
    savedSessionRecoveries: new WeakMap(),
    sessionIdentity: (item) => item?.sessionId ?? null,
    rustSavedHistoryCurrent: (item) => item === row,
    showSessionLoading: () => 1,
    hideSessionLoading: () => {},
    closeFloating: () => {},
    updateConfigControls: () => {},
    previewHistory: async (item) => {
      scope.viewIntentGeneration++;
      scope.previews.push(item);
      scope.previewSession = item;
    },
    previews: [],
    opens: 0
  };
  scope.openRustSession = async (...args) => {
    scope.opens++;
    return reply(scope, ...args);
  };
  const resume = vm.runInNewContext(`(${source.slice(begin, end)})`, scope);
  const recoveryStart = source.indexOf('function savedSessionRecoveryWorkspace()');
  const recoveryEnd = source.indexOf('\nfunction showError(', recoveryStart);
  const recoveryWorkspace = vm.runInNewContext(`(${source.slice(recoveryStart, recoveryEnd)})`, scope);
  let clickRecovery;
  const fields = {
    'reopen-workspace': {
      addEventListener: (type, callback) => {
        assert.equal(type, 'click');
        clickRecovery = callback;
      }
    },
    'new-chat': {},
    'new-options': { hidePopover() {} },
    'workspace-menu': { hidePopover() {} },
    'rust-request-yolo': { checked: true },
    'rust-new-model': { value: '' },
    'new-context': { selectedOptions: [{ textContent: 'long' }] },
    'new-settings': {}
  };
  const dialogs = [];
  scope.$ = (id) => fields[id];
  scope.localStorage = { getItem: (key) => storage.get(key), setItem: (key, value) => storage.set(key, value) };
  scope.S.sessions = [];
  scope.returnToLive = (asNew) => {
    scope.composingNew = asNew === true;
    scope.previewSession = null;
    scope.revealConversation();
  };
  vm.runInNewContext(
    source.slice(source.indexOf('const viewed ='), source.indexOf('function rustActiveTarget(')),
    scope
  );
  scope.composingNew = false;
  scope.openDialog = (id) => dialogs.push(id);
  scope.closeDialog = closeDialog;
  scope.errorDialog = {
    localName: 'dialog',
    showModal() {},
    open: true,
    close() {
      this.open = false;
    }
  };
  scope.savedSessionRecoveryWorkspace = recoveryWorkspace;
  const newChatStart = source.indexOf('function newChat(');
  const newChatEnd = source.indexOf('\nfunction revealConversation(', newChatStart);
  vm.runInNewContext(source.slice(newChatStart, newChatEnd), scope);
  const actionStart = source.indexOf("$('reopen-workspace').addEventListener('click'");
  const actionEnd = source.indexOf('\nconst diagnosticsDialog', actionStart);
  vm.runInNewContext(source.slice(actionStart, actionEnd), scope);
  return {
    row,
    scope,
    resume: (model = null) => resume(row, false, model),
    recoveryWorkspace,
    clickRecovery,
    fields,
    dialogs
  };
}

test('new chat exposes non-default context and resets model and permission on each open', () => {
  const f = resumeFixture(() => {});
  f.scope.S.active.requestedContext = 'long_context';
  f.scope.newChat();
  assert.match(f.fields['new-settings'].textContent, /long/);
  assert.equal(f.fields['new-context'].value, 'long_context');
  f.fields['rust-new-model'].value = 'demo-gpt';
  f.fields['rust-request-yolo'].checked = true;
  f.scope.S.active.requestedContext = 'inherit';
  f.scope.newChat();
  assert.equal(f.fields['new-settings'].textContent, 'CLI設定を継承');
  assert.equal(f.fields['rust-new-model'].value, '');
  assert.equal(f.fields['rust-request-yolo'].checked, false);
});

test('selecting the live conversation preserves its CLI session and an explicit model still reopens it', async () => {
  const f = resumeFixture((_scope, _destination, _context, _yolo, _fusion, model) => {
    assert.equal(model, 'demo-gpt');
  });
  f.scope.S.active = f.row;
  f.scope.S.connected = true;
  await f.resume();
  assert.equal(f.scope.revealed, 1);
  assert.equal(f.scope.opens, 0);
  await f.resume('demo-gpt');
  assert.equal(f.scope.opens, 1);
});

test('a failed saved-session open offers model guidance and restores its read-only history without retrying', async () => {
  const failure = Object.assign(new Error('接続が切断されました。'), {
    status: 502,
    details: { kind: 'agent_connection_lost' }
  });
  const f = resumeFixture((scope) => {
    scope.S.active = null;
    throw failure;
  });
  await assert.rejects(f.resume(), (error) => error === failure && /モデルを指定して再開/.test(error.message));
  assert.equal(f.scope.opens, 1);
  assert.deepEqual(f.scope.previews, [f.row]);
  assert.equal(f.scope.pending, false);
});

test('a failed open does not replace a newer view or a session that became active', async () => {
  for (const change of [
    (scope) => {
      scope.viewIntentGeneration++;
    },
    (scope) => {
      scope.token = 'new-token';
    },
    (scope) => {
      scope.S.active = { sessionId: 'saved' };
    },
    (scope) => {
      scope.floating = 'notifications';
    },
    (scope) => {
      scope.document.querySelector = () => ({});
    }
  ]) {
    const f = resumeFixture((scope) => {
      change(scope);
      throw Object.assign(new Error('failed'), { status: 502 });
    });
    await assert.rejects(f.resume(), /failed/);
    assert.equal(f.scope.previews.length, 0);
    assert.equal(f.scope.opens, 1);
    assert.equal(f.scope.pending, false);
  }
});

test('an unknown network outcome is not retried or replaced by an automatic history read', async () => {
  const f = resumeFixture(() => {
    throw new Error('開始結果を確認できません');
  });
  await assert.rejects(f.resume(), /開始結果を確認できません/);
  assert.equal(f.scope.previews.length, 0);
  assert.equal(f.scope.opens, 1);
});

test('a history read failure leaves the original resume error visible', async () => {
  const failure = Object.assign(new Error('保存した会話を再開できません'), {
    status: 404,
    details: { kind: 'agent_load_resource_not_found' }
  });
  const f = resumeFixture(() => {
    throw failure;
  });
  f.scope.previewHistory = async () => {
    throw new Error('history unavailable');
  };
  await assert.rejects(f.resume(), (error) => error === failure);
  assert.equal(f.scope.opens, 1);
  assert.equal(f.scope.pending, false);
});

test('a definite failed load offers a fresh chat in the saved workspace only after an explicit click', async () => {
  for (const [status, kind] of [
    [404, 'agent_load_resource_not_found'],
    [409, 'agent_load_internal_error']
  ]) {
    for (const resumeFromHistory of [false, true]) {
      const failure = Object.assign(new Error('保存した会話を再開できません'), { status, details: { kind } });
      const f = resumeFixture((scope) => {
        scope.S.active = null;
        scope.rustActiveGeneration++;
        scope.S.phase = 'offline';
        throw failure;
      });
      if (resumeFromHistory) f.scope.previewSession = f.row;
      await assert.rejects(f.resume(), (error) => error === failure);
      f.scope.displayedError = failure;
      assert.equal(f.recoveryWorkspace(), '/saved');
      assert.equal(f.scope.previewSession, f.row);
      assert.equal(f.scope.opens, 1, 'must wait for explicit new-chat action');
      assert.deepEqual(f.dialogs, []);
      f.scope.rustActiveGeneration++;
      assert.equal(f.recoveryWorkspace(), null, 'another active session invalidates recovery');
      f.scope.rustActiveGeneration--;
      f.scope.S.workspaces = ['/other'];
      assert.equal(f.recoveryWorkspace(), null, 'a removed workspace invalidates recovery');
      f.clickRecovery();
      assert.deepEqual(f.dialogs, []);
      f.scope.S.workspaces = ['/other', '/saved'];
      f.scope.displayedError = new Error('unrelated error');
      f.clickRecovery();
      assert.deepEqual(f.dialogs, []);
      f.scope.displayedError = failure;
      f.clickRecovery();
      assert.deepEqual(f.dialogs, []);
      assert.equal(f.scope.draftPath(), '/saved');
      assert.equal(f.fields['rust-request-yolo'].checked, false);
      assert.equal(f.scope.previewSession, null);
      assert.equal(f.scope.opens, 1, 'choosing the workspace does not submit any session request');
    }
  }
});

test('unrelated failures and changed views cannot offer saved-workspace recovery', async () => {
  for (const [status, kind, viewChanged] of [
    [404, 'agent_load_resource_not_found', true],
    [409, 'agent_load_internal_error', true],
    [404, 'agent_load_internal_error', false],
    [409, 'agent_load_resource_not_found', false],
    [409, 'operation_failed', false],
    [409, 'agent_process_cleanup_unconfirmed', false],
    [404, 'other', false]
  ]) {
    const failure = Object.assign(new Error('failed'), { status, details: { kind } });
    const f = resumeFixture(() => {
      throw failure;
    });
    if (viewChanged) {
      f.scope.previewHistory = async () => {
        f.scope.viewIntentGeneration += 2;
      };
    }
    await assert.rejects(f.resume(), (error) => error === failure);
    f.scope.displayedError = failure;
    assert.equal(f.recoveryWorkspace(), null);
    f.clickRecovery();
    assert.deepEqual(f.dialogs, []);
  }
});

function developmentFixture(reply, confirm = async () => true, refreshState = async () => {}) {
  const source = readFileSync(new URL('../dev-web/app.mjs', import.meta.url), 'utf8');
  const begin = source.indexOf('async function openSession(');
  const end = source.indexOf("\n$('workspace-form').addEventListener", begin);
  assert.ok(begin >= 0 && end > begin, 'development open orchestration must be present');
  const active = { sessionId: 'active', epoch: 'epoch' };
  const elements = {
    'request-yolo': { checked: false },
    'open-context': { value: 'inherit' },
    'open-model': { value: '' },
    prompt: {
      focus: () => {
        scope.focused++;
      }
    }
  };
  const scope = {
    attachmentReading: false,
    state: { active },
    activeGeneration: 4,
    online: true,
    savedHistory: null,
    focused: 0,
    $: (id) => elements[id],
    target: () => ({ sessionId: active.sessionId, epoch: active.epoch }),
    requestedStartupModel,
    sameActive: (a, b) => a?.sessionId === b?.sessionId && a?.epoch === b?.epoch,
    clearError: () => {},
    askConfirmation: confirm,
    refreshState
  };
  const calls = [];
  scope.api = async (path, body) => {
    calls.push({ path, body: structuredClone(body) });
    return reply(scope, calls.length);
  };
  const open = vm.runInNewContext(`(${source.slice(begin, end)})`, scope);
  const saved = {
    name: 'saved',
    workspace: '/saved',
    session: { rowId: 2, agentProfileId: 'profile', agentSessionId: 'saved', workspace: '/saved' }
  };
  return { open: () => open({ saved }), openNew: () => open({ cwd: '/new' }), scope, calls, elements };
}

test('development view keeps a live session on ordinary selection and reopens it for a context change', async () => {
  const f = developmentFixture(() => ({}));
  Object.assign(f.scope.state.active, { rowId: 2, agentProfileId: 'profile', sessionId: 'saved', cwd: '/saved' });
  Object.assign(f.scope.state, { phase: 'idle', connected: true });
  await f.open();
  assert.equal(f.scope.focused, 1);
  assert.equal(f.calls.length, 0);
  f.elements['open-context'].value = 'long_context';
  await f.open();
  assert.equal(f.calls[0].body.context, 'long_context');
});

test('development view sends a model only when explicitly entered for a start or resume', async () => {
  const f = developmentFixture(() => ({}));
  f.elements['open-model'].value = 'gpt-6-luna';
  await f.openNew();
  assert.equal(f.calls[0].body.model, 'gpt-6-luna');
  assert.equal(f.elements['open-model'].value, '');
  f.elements['open-model'].value = 'another-model';
  await f.open();
  assert.equal(f.calls[1].body.model, 'another-model');
  assert.equal(f.elements['open-model'].value, '');
  await f.open();
  assert.equal(Object.hasOwn(f.calls[2].body, 'model'), false);
});

test('development view does not start if the model input changes during preparation', async () => {
  const f = developmentFixture(() => assert.fail('must not start'));
  f.elements['open-model'].value = 'gpt-6-luna';
  f.elements['request-yolo'].checked = true;
  f.scope.askConfirmation = async () => {
    f.elements['open-model'].value = 'changed';
    return true;
  };
  await assert.rejects(f.openNew(), /モデルの入力が変わった/);
  assert.equal(f.calls.length, 0);
});

test('development view does not resume if the model input changes during preparation', async () => {
  const f = developmentFixture(() => assert.fail('must not resume'));
  f.elements['open-model'].value = 'gpt-6-luna';
  f.elements['request-yolo'].checked = true;
  f.scope.askConfirmation = async () => {
    f.elements['open-model'].value = 'changed';
    return true;
  };
  await assert.rejects(f.open(), /モデルの入力が変わった/);
  assert.equal(f.calls.length, 0);
});

test('development view shows a missing-session response after the old session closes', async () => {
  const missing = Object.assign(new Error('保存した会話を再開できません'), {
    status: 404,
    details: { kind: 'agent_load_resource_not_found' }
  });
  const f = developmentFixture(
    (scope) => {
      scope.state.active = null;
      scope.activeGeneration++;
      throw missing;
    },
    async () => assert.fail('the missing session must not trigger a confirmation')
  );
  await assert.rejects(f.open(), (error) => error === missing);
  assert.equal(f.calls.length, 1);
});

test('development view never retries a branch confirmation for a changed target', async () => {
  let confirmations = 0;
  const f = developmentFixture(
    (scope) => {
      scope.state.active = null;
      scope.activeGeneration++;
      throw Object.assign(new Error('branch changed'), {
        status: 409,
        details: { kind: 'branch_changed', recorded: 'before', current: 'after' }
      });
    },
    async () => {
      confirmations++;
      return true;
    }
  );
  await assert.rejects(f.open(), /会話が切り替わった/);
  assert.equal(confirmations, 0);
  assert.equal(f.calls.length, 1);
});

test('development view confirms the unchanged branch before one retry', async () => {
  const f = developmentFixture((_scope, attempt) => {
    if (attempt === 1)
      throw Object.assign(new Error('branch changed'), {
        status: 409,
        details: { kind: 'branch_changed', recorded: 'before', current: 'after' }
      });
    return { sessionId: 'saved', epoch: 'new-epoch' };
  });
  await f.open();
  assert.equal(f.calls.length, 2);
  assert.equal(f.calls[1].body.confirmedBranch, 'after');
});

test('development view rejects a confirmation if the active session changed away and back', async () => {
  let f;
  f = developmentFixture(
    () => {
      throw Object.assign(new Error('branch changed'), {
        status: 409,
        details: { kind: 'branch_changed', recorded: 'before', current: 'after' }
      });
    },
    async () => {
      f.scope.activeGeneration += 2;
      return true;
    }
  );
  await assert.rejects(f.open(), /会話が切り替わった/);
  assert.equal(f.calls.length, 1);
});

test('development view does not retry an open when its response is lost', async () => {
  const f = developmentFixture((scope) => {
    scope.state.active = null;
    scope.activeGeneration++;
    throw new Error('synthetic network failure');
  });
  await assert.rejects(f.open(), /開始結果を確認できません/);
  assert.equal(f.calls.length, 1);
});

test('development view reports a state refresh failure after a successful open without retrying', async () => {
  const f = developmentFixture(
    () => ({ sessionId: 'saved', epoch: 'new-epoch' }),
    async () => true,
    async () => {
      throw new Error('synthetic refresh failure');
    }
  );
  await assert.rejects(f.open(), /開始後の状態を確認できません/);
  assert.equal(f.calls.length, 1);
});

function firstChat(storage = new Map()) {
  const f = resumeFixture(() => {}, storage);
  const source = readFileSync(new URL('../public/app.mjs', import.meta.url), 'utf8');
  const active = { sessionId: 'new', epoch: 'epoch', cwd: '/saved' };
  f.scope.S.active = null;
  Object.assign(f.fields, {
    prompt: { value: 'first turn' },
    send: { disabled: false },
    'workspace-menu': { hidePopover() {}, showPopover: () => f.dialogs.push('workspace-menu') }
  });
  Object.assign(f.scope, {
    draftRevision: 1,
    requestedStartupModel: (value) => value || null,
    openRustSession: async ({ cwd }) => {
      f.scope.opens++;
      assert.equal(cwd, '/saved');
      f.scope.S.active = { ...active };
      f.scope.composingNew = false;
      return { followed: true, opened: active };
    },
    sent: [],
    sendPrompt: () => f.scope.sent.push(f.fields.prompt.value)
  });
  vm.runInNewContext(
    source.slice(source.indexOf('async function startAndSend('), source.indexOf('async function sendPrompt(')),
    f.scope
  );
  return f;
}

test('unselected folder keeps the draft, reload revalidates the chosen path and removal never silently redirects', async () => {
  const storage = new Map();
  const f = firstChat(storage);
  f.scope.S.workspaces = [];
  await f.scope.startAndSend();
  assert.deepEqual(f.dialogs, ['workspace-menu']);
  f.scope.S.workspaces = ['/other', '/saved'];
  await f.scope.startAndSend();
  assert.deepEqual(f.dialogs, ['workspace-menu', 'workspace-menu']);
  assert.equal(f.fields.prompt.value, 'first turn');
  assert.equal(f.scope.opens, 0);
  f.scope.rememberPath('/saved');
  const reloaded = firstChat(storage);
  assert.equal(reloaded.scope.draftPath(), '/saved');
  reloaded.scope.S.workspaces = ['/other'];
  reloaded.scope.S.sessions = [{ cwd: '/other' }];
  assert.equal(reloaded.scope.draftPath(), null);
});

test('first send opens exactly once, and never sends after changed draft, folder, epoch or failed open', async () => {
  for (const change of ['none', 'draft', 'folder', 'epoch', 'failure']) {
    const f = firstChat();
    const c = f.scope;
    c.rememberPath('/saved');
    const open = c.openRustSession;
    c.updateConfigControls = () => {
      f.fields.send.disabled = c.pending;
    };
    c.openRustSession = async (...args) => {
      const result = await open(...args);
      if (change === 'draft') c.draftRevision++;
      if (change === 'folder') c.S.active.cwd = '/other';
      if (change === 'epoch') c.S.active.epoch = 'replacement';
      if (change === 'failure') throw new Error('failed');
      return result;
    };
    const sending = Promise.all([c.startAndSend(), c.startAndSend()]);
    if (change === 'failure') await assert.rejects(sending, /failed/);
    else await sending;
    assert.equal(f.scope.opens, 1);
    assert.deepEqual(c.sent, change === 'none' ? ['first turn'] : []);
    assert.equal(c.pending, false);
  }
});

test('plus inherits the displayed workspace and returning to a live conversation follows its path', () => {
  const f = firstChat();
  f.scope.S.active = { cwd: '/other' };
  f.scope.previewSession = { cwd: '/saved' };
  f.scope.newChat();
  assert.equal(f.scope.draftPath(), '/saved');
  assert.equal(f.scope.composingNew, true);
  assert.equal(f.scope.opens, 0);
  f.scope.returnToLive(false);
  f.scope.newChat();
  assert.equal(f.scope.draftPath(), '/other');
  assert.equal(f.scope.opens, 0);
});
