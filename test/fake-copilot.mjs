/** Test protocol peer. Never used by production startup. No model or shell execution. */
import fs from 'node:fs';
import { randomUUID } from 'node:crypto';
import { createInterface } from 'node:readline';
import { setTimeout as sleep } from 'node:timers/promises';

const file = process.env.FAKE_SESSION_FILE;
if (process.env.FAKE_REQUIRE_AGENT_LOCK) {
  try {
    const lock = JSON.parse(fs.readFileSync(process.env.FAKE_REQUIRE_AGENT_LOCK, 'utf8'));
    if (lock.runtime !== 'rust-preview-v2' || lock.agentProcessesPossible !== true) process.exit(72);
  } catch {
    process.exit(72);
  }
}
const getArg = (key) => {
  const i = process.argv.indexOf(key);
  return i < 0 ? undefined : process.argv[i + 1];
};
if (process.env.FAKE_AGENT_PID_FILE && process.argv.includes('--acp')) {
  fs.writeFileSync(process.env.FAKE_AGENT_PID_FILE, String(process.pid), { mode: 0o600 });
}
if (process.argv.includes('--version')) {
  process.stdout.write(process.env.FAKE_COPILOT_VERSION ?? 'fixture-1');
  process.exit(0);
}
if (process.argv.includes('--help')) {
  if (process.env.FAKE_PROBE_SIGNAL) fs.writeFileSync(process.env.FAKE_PROBE_SIGNAL, 'started');
  if (process.env.FAKE_PROBE_DELAY_MS) await sleep(Number(process.env.FAKE_PROBE_DELAY_MS));
  process.stdout.write(
    `--model MODEL${process.env.FAKE_GENERIC_MODEL_HELP ? '' : ' (demo-sonnet, demo-gpt, auto, fusion)'}\n${process.env.FAKE_NO_FUSION_TIER ? '' : '--fusion-tier TIER\n'}`
  );
  process.exit(0);
}
const contextFlag = getArg('--context');
let sessions = file && fs.existsSync(file) ? JSON.parse(fs.readFileSync(file, 'utf8')) : {};
const save = () => {
  if (file) fs.writeFileSync(file, JSON.stringify(sessions), { mode: 0o600 });
};
const write = (value) => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', ...value }) + '\n');
const update = (id, value) => write({ method: 'session/update', params: { sessionId: id, update: value } });
const text = (id, content, type = 'agent_message_chunk', messageId) =>
  update(id, { sessionUpdate: type, content: { type: 'text', text: content }, ...(messageId ? { messageId } : {}) });
const waiting = new Map();
const turns = new Map();
let requestId = 10000;
let lastClosedSession = null;
let lastOpenedSession = null;
let previousNewParent = null;
let syntheticCountableRequests = 0;
function ask(method, params) {
  const id = process.env.FAKE_REUSE_AGENT_REQUEST_ID ? 10001 : ++requestId;
  return new Promise((resolve) => {
    waiting.set(id, resolve);
    write({ id, method, params });
  });
}
async function setupQuestions(parentId) {
  const scopeId = process.env.FAKE_REQUEST_SCOPED_FORGED ? parentId + 100000 : parentId;
  const schema = process.env.FAKE_REQUEST_SCOPED_FIELDS
    ? {
        type: 'object',
        properties: {
          answer: {
            type: 'string',
            maxLength: 40,
            ...(process.env.FAKE_REQUEST_SCOPED_FORMAT ? { format: process.env.FAKE_REQUEST_SCOPED_FORMAT } : {})
          }
        },
        required: ['answer']
      }
    : { type: 'object', properties: {} };
  const question = (message) =>
    ask('elicitation/create', { requestId: scopeId, mode: 'form', message, requestedSchema: schema });
  const questions = [
    question(`synthetic setup question${process.env.FAKE_REQUEST_SCOPED_BIDI ? '\u202eexample' : ''}`)
  ];
  if (process.env.FAKE_REQUEST_SCOPED_TWO) questions.push(question('second synthetic setup question'));
  if (process.env.FAKE_REQUEST_SCOPED_AGENT_CANCEL) write({ method: '$/cancel_request', params: { requestId } });
  if (process.env.FAKE_REQUEST_SCOPED_EARLY_COMPLETE) return;
  const results = await Promise.all(questions);
  if (process.env.FAKE_REQUEST_SCOPED_RESULT_FILE)
    fs.writeFileSync(process.env.FAKE_REQUEST_SCOPED_RESULT_FILE, JSON.stringify(results), { mode: 0o600 });
  if (process.env.FAKE_REQUEST_SCOPED_HANG) await new Promise(() => {});
}
function configs(s) {
  return [
    ...(process.env.FAKE_SESSION_MODES
      ? [
          {
            id: 'mode',
            category: 'mode',
            name: 'Mode',
            type: 'select',
            currentValue: s.mode ?? 'https://agentclientprotocol.com/protocol/session-modes#agent',
            options: ['agent', 'plan', 'autopilot'].map((mode) => ({
              value: `https://agentclientprotocol.com/protocol/session-modes#${mode}`,
              name: mode
            }))
          }
        ]
      : []),
    {
      id: process.env.FAKE_ALTERNATE_CONFIG_IDS ? 'model_choice' : 'model',
      category: 'model',
      name: 'Model',
      type: 'select',
      currentValue: s.model,
      options: [
        { value: 'demo-sonnet', name: 'Sonnet (demo)' },
        { value: 'demo-gpt', name: 'GPT (demo)' },
        { value: 'auto', name: 'Auto' },
        ...(process.env.FAKE_ACP_FUSION ? [{ value: 'fusion', name: 'Copilot Fusion' }] : [])
      ]
    },
    ...(process.env.FAKE_AMBIGUOUS_MODEL
      ? [
          {
            id: 'other_model',
            category: 'model',
            type: 'select',
            currentValue: s.model,
            options: [{ value: 'demo-sonnet' }, { value: 'demo-gpt' }]
          }
        ]
      : []),
    {
      id: process.env.FAKE_ALTERNATE_CONFIG_IDS ? 'effort' : 'reasoning_effort',
      category: 'thought_level',
      name: 'Reasoning',
      type: 'select',
      currentValue: s.effort,
      options: ['low', 'medium', 'high'].map((value) => ({ value, name: value[0].toUpperCase() + value.slice(1) }))
    },
    ...(process.env.FAKE_NO_APPROVAL_CONFIG
      ? []
      : [
          {
            id: 'allow_all',
            name: 'Allow all',
            type: 'select',
            currentValue: s.allowAll ?? 'false',
            options: [
              { value: 'false', name: 'Disabled' },
              { value: 'true', name: 'Enabled' }
            ]
          }
        ]),
    ...(process.env.FAKE_ACP_FUSION_TIER
      ? [
          {
            id: 'fusionTier',
            name: 'Fusion tier',
            type: 'select',
            currentValue: s.fusionTier ?? 'standard',
            options: ['standard', 'high', 'max'].map((value) => ({ value, name: value }))
          }
        ]
      : []),
    ...(process.env.FAKE_LIVE_CONTEXT === '1'
      ? [
          {
            id: 'context_tier',
            name: 'Context',
            type: 'select',
            currentValue: s.context,
            options: [
              { value: 'default', name: 'Standard' },
              { value: 'long_context', name: 'Extended' }
            ]
          }
        ]
      : [])
  ];
}
function controls(id) {
  const s = sessions[id];
  update(id, {
    sessionUpdate: 'available_commands_update',
    availableCommands: [
      { name: 'usage', description: 'Show session AI credits' },
      { name: 'context', description: 'Show context usage' },
      { name: 'rename', description: 'Rename conversation', input: { hint: 'title' } },
      { name: 'help', description: 'Available commands' },
      { name: 'plan', description: 'Create a plan', input: { hint: 'task' } },
      { name: 'review', description: 'Review', input: { hint: 'scope' } },
      ...(process.env.FAKE_SESSION_INFO
        ? [{ name: 'session', description: 'Session information', input: { hint: 'info' } }]
        : []),
      ...(process.env.FAKE_PERMISSIONS_COMMAND ? [{ name: 'permissions', description: 'Permissions' }] : [])
    ]
  });
  update(id, {
    sessionUpdate: 'usage_update',
    used: s.used,
    size: s.context === 'long_context' ? 872000 : 200000,
    ...(process.env.FAKE_NO_COST ? {} : { cost: { amount: s.aic, currency: 'AIC' } })
  });
}
function makeSession(cwd, title = 'New conversation') {
  const launchModel = getArg('--model');
  return {
    cwd,
    title,
    updatedAt: new Date().toISOString(),
    model: launchModel === 'fusion' ? 'auto' : (launchModel ?? 'demo-sonnet'),
    fusionTier: getArg('--fusion-tier') ?? 'standard',
    effort: getArg('--effort') ?? 'high',
    context: contextFlag ?? 'default',
    used: 1234,
    aic: 0,
    history: [],
    allowAll: process.argv.includes('--yolo') ? 'true' : (process.env.FAKE_ALLOW_ALL ?? 'false')
  };
}
async function handle(method, p, id) {
  if (method === 'initialize') {
    if (process.env.FAKE_EXPECT_NO_SUPERVISOR && Object.hasOwn(process.env, 'ACP_LOCAL_IDE_SUPERVISOR_FD')) {
      throw Object.assign(new Error('supervisor control leaked into agent environment'), { code: -32603 });
    }
    if (
      process.env.FAKE_EXPECT_NO_BYPASS &&
      Object.keys(process.env).some(
        (key) => /^copilot_allow_all(?:_|$)/i.test(key) || /^copilot_assisted_approval$/i.test(key)
      )
    ) {
      throw Object.assign(new Error('unexpected permission bypass environment'), { code: -32603 });
    }
    if (process.env.FAKE_INITIALIZE_DELAY_MS) await sleep(Number(process.env.FAKE_INITIALIZE_DELAY_MS));
    if (
      process.env.FAKE_REQUIRE_FORM &&
      (!p.clientCapabilities?.elicitation?.form || p.clientCapabilities.elicitation.url !== undefined)
    ) {
      throw Object.assign(new Error('form capability was not correctly advertised'), { code: -32602 });
    }
    if (process.env.FAKE_REQUEST_SCOPED_FORM === 'initialize') await setupQuestions(id);
    if (process.env.FAKE_PROTOCOL_EXIT) {
      write({ id, result: { protocolVersion: 2 } });
      process.stdout.end(() => process.exit(0));
      return undefined;
    }
    return {
      protocolVersion:
        process.env.FAKE_PROTOCOL_VERSION === 'unsupported'
          ? 2
          : process.env.FAKE_PROTOCOL_VERSION === 'invalid'
            ? 'synthetic-private-value'
            : 1,
      agentInfo: { name: process.env.FAKE_AGENT_NAME || 'test-copilot', title: 'ACP test peer', version: 'fixture-1' },
      agentCapabilities: {
        ...(process.env.FAKE_NO_LOAD_SESSION ? {} : { loadSession: true }),
        ...(process.env.FAKE_IMAGE_SUPPORT === '0' ? {} : { promptCapabilities: { image: true } }),
        sessionCapabilities: {
          ...(process.env.FAKE_NO_SESSION_LIST ? {} : { list: {} }),
          ...(process.env.FAKE_NO_SESSION_DELETE ? {} : { delete: {} }),
          ...(process.env.FAKE_SESSION_CLOSE ? { close: {} } : {})
        }
      }
    };
  }
  if (method === 'session/list') {
    if (process.env.FAKE_REQUEST_SCOPED_LIST) await setupQuestions(id);
    if (process.env.FAKE_LIST_DELAY_MS) await sleep(Number(process.env.FAKE_LIST_DELAY_MS));
    const rows = Object.entries(sessions)
      .filter(([, s]) => !s.deleted)
      .map(([sessionId, s]) => ({ sessionId, cwd: s.cwd, title: s.title, updatedAt: s.updatedAt }));
    const start = Number(p.cursor ?? 0);
    const size = 2;
    return {
      sessions: rows.slice(start, start + size),
      ...(start + size < rows.length ? { nextCursor: String(start + size) } : {})
    };
  }
  if (method === process.env.FAKE_OPEN_ERROR_METHOD)
    throw Object.assign(new Error('synthetic private detail'), { code: Number(process.env.FAKE_OPEN_ERROR_CODE) });
  if (method === 'session/new') {
    if (process.env.FAKE_AUTH_REQUIRED) throw Object.assign(new Error('synthetic private detail'), { code: -32000 });
    if (
      process.env.FAKE_REQUEST_SCOPED_FORM &&
      process.env.FAKE_REQUEST_SCOPED_FORM !== 'initialize' &&
      (!process.env.FAKE_REQUEST_SCOPED_SECOND_ONLY || lastOpenedSession)
    ) {
      await setupQuestions(
        process.env.FAKE_REQUEST_SCOPED_STALE && previousNewParent !== null ? previousNewParent : id
      );
    }
    previousNewParent = id;
    const sessionId = process.env.FAKE_DUPLICATE_SESSION_ID && lastClosedSession ? lastClosedSession : randomUUID();
    lastOpenedSession = sessionId;
    sessions[sessionId] = makeSession(p.cwd);
    save();
    if (process.env.FAKE_LATE_CLOSED_UPDATE && lastClosedSession)
      text(lastClosedSession, 'synthetic late closed-session update');
    if (process.env.FAKE_LATE_CLOSED_PERMISSION && lastClosedSession)
      await ask('session/request_permission', {
        sessionId: lastClosedSession,
        toolCall: { toolCallId: 'late-tool', title: 'Late permission', kind: 'read' },
        options: [{ optionId: 'allow-once', name: 'Allow once', kind: 'allow_once' }]
      });
    controls(sessionId); // Intentionally before the response: valid early notifications.
    if (process.env.FAKE_LARGE_EARLY === '1') for (let i = 0; i < 9; i++) text(sessionId, 'x'.repeat(2 * 1024 * 1024));
    if (process.env.FAKE_TOO_MANY_EARLY === '1') for (let i = 0; i < 8193; i++) text(sessionId, `synthetic chunk ${i}`);
    if (process.env.FAKE_EARLY_COUNT)
      for (let i = 0; i < Number(process.env.FAKE_EARLY_COUNT); i++) text(sessionId, `synthetic new ${i}`);
    if (process.env.FAKE_STALL_INPUT === '1')
      setImmediate(() => {
        input.pause();
        setInterval(() => {}, 1000);
      });
    return { sessionId, configOptions: configs(sessions[sessionId]) };
  }
  if (method === 'session/load') {
    const s = sessions[p.sessionId];
    if (process.env.FAKE_LOAD_NOT_FOUND || !s)
      throw Object.assign(new Error('synthetic session missing'), { code: -32002 });
    lastOpenedSession = p.sessionId;
    if (contextFlag) s.context = contextFlag;
    if (getArg('--model')) s.model = getArg('--model') === 'fusion' ? 'auto' : getArg('--model');
    if (getArg('--fusion-tier')) s.fusionTier = getArg('--fusion-tier');
    if (getArg('--effort')) s.effort = getArg('--effort');
    for (const value of s.history) update(p.sessionId, value);
    if (process.env.FAKE_LOAD_EARLY_COUNT)
      for (let i = 0; i < Number(process.env.FAKE_LOAD_EARLY_COUNT); i++) text(p.sessionId, `synthetic replay ${i}`);
    if (process.env.FAKE_LOAD_UNKNOWN)
      update(p.sessionId, { sessionUpdate: 'synthetic_unknown', marker: 'unknown update retained' });
    if (process.env.FAKE_LOAD_OTHER)
      update('different-session', { sessionUpdate: 'synthetic_unknown', marker: 'different session excluded' });
    controls(p.sessionId);
    save();
    return { configOptions: configs(s) };
  }
  if (method === 'session/delete') {
    if (process.env.FAKE_DELETE_NOT_FOUND) {
      delete sessions[p.sessionId];
      save();
      throw Object.assign(new Error('synthetic not found'), { code: -32002 });
    }
    if (process.env.FAKE_SOFT_DELETE && sessions[p.sessionId]) sessions[p.sessionId].deleted = true;
    else delete sessions[p.sessionId];
    save();
    if (process.env.FAKE_DELETE_HANG_AFTER_DELETE) return await new Promise(() => {});
    if (process.env.FAKE_DELETE_DELAY_MS) await sleep(Number(process.env.FAKE_DELETE_DELAY_MS));
    return {};
  }
  if (method === 'session/close') {
    lastClosedSession = p.sessionId;
    if (process.env.FAKE_CLOSE_LOG)
      fs.appendFileSync(process.env.FAKE_CLOSE_LOG, JSON.stringify({ sessionId: p.sessionId }) + '\n', { mode: 0o600 });
    if (process.env.FAKE_CLOSE_UPDATE) text(p.sessionId, 'synthetic final close update');
    if (process.env.FAKE_CLOSE_TOOL_UPDATE)
      update(p.sessionId, {
        sessionUpdate: 'tool_call',
        toolCallId: 'closing-tool',
        title: 'Synthetic closing tool',
        status: 'completed'
      });
    if (turns.has(p.sessionId)) turns.get(p.sessionId).cancelled = true;
    if (process.env.FAKE_CLOSE_DELAY_MS) await sleep(Number(process.env.FAKE_CLOSE_DELAY_MS));
    if (process.env.FAKE_CLOSE_HANG) return await new Promise(() => {});
    if (process.env.FAKE_CLOSE_NOT_FOUND) throw Object.assign(new Error('synthetic not found'), { code: -32002 });
    if (process.env.FAKE_CLOSE_ERROR) throw Object.assign(new Error('synthetic close failure'), { code: -32603 });
    return {};
  }
  if (method === 'session/set_config_option') {
    if (process.env.FAKE_CONFIG_DELAY_MS && p.configId === 'model')
      await sleep(Number(process.env.FAKE_CONFIG_DELAY_MS));
    const s = sessions[p.sessionId];
    if (process.env.FAKE_CONFIG_UNCONFIRMED && p.configId === 'model') return { configOptions: configs(s) };
    if (p.configId === (process.env.FAKE_ALTERNATE_CONFIG_IDS ? 'model_choice' : 'model')) {
      s.model = p.value;
      s.context = 'default';
    } else if (p.configId === (process.env.FAKE_ALTERNATE_CONFIG_IDS ? 'effort' : 'reasoning_effort'))
      s.effort = p.value;
    else if (p.configId === 'fusionTier' && process.env.FAKE_ACP_FUSION_TIER) s.fusionTier = p.value;
    else if (p.configId === 'context_tier') s.context = p.value;
    else if (p.configId === 'allow_all') s.allowAll = p.value;
    else if (p.configId === 'mode' && process.env.FAKE_SESSION_MODES) {
      s.mode = p.value;
      if (p.value.endsWith('#autopilot')) s.allowAll = 'true';
      update(p.sessionId, { sessionUpdate: 'current_mode_update', currentModeId: p.value });
    } else throw new Error('Unknown config');
    if (process.env.FAKE_CONFIG_SIDE_EFFECT && p.configId === 'reasoning_effort') {
      s.model = s.model === 'demo-gpt' ? 'demo-sonnet' : 'demo-gpt';
      if (process.env.FAKE_CONFIG_SIDE_EFFECT === 'notify') {
        s.used = 4321;
        s.aic = 0.75;
        update(p.sessionId, { sessionUpdate: 'config_option_update', configOptions: configs(s) });
        controls(p.sessionId);
      }
      save();
      return { configOptions: configs(s) };
    }
    if (process.env.FAKE_CONFIG_USAGE && ['model', 'model_choice', 'context_tier'].includes(p.configId)) {
      s.used = 4321;
      s.aic = 0.75;
    }
    const configOptions = configs(s);
    save();
    update(p.sessionId, { sessionUpdate: 'config_option_update', configOptions });
    controls(p.sessionId);
    return { configOptions };
  }
  if (method === 'session/cancel') {
    if (turns.has(p.sessionId)) turns.get(p.sessionId).cancelled = true;
    return {};
  }
  if (method === 'session/prompt') {
    const s = sessions[p.sessionId];
    if (!s) throw new Error('Session not found');
    const prompt = p.prompt.map((part) => part.text ?? '').join('');
    const imageCount = p.prompt.filter((part) => part.type === 'image').length;
    if (prompt === 'command-fixture-context' || prompt === 'command-fixture-help') {
      const name = prompt.slice('command-fixture-'.length);
      setTimeout(() => {
        update(p.sessionId, {
          sessionUpdate: 'available_commands_update',
          availableCommands: [
            { name, description: 'Updated command' },
            { name: 'synthetic-skill', description: 'Unrecognized skill' }
          ]
        });
      }, 2000);
      return { stopReason: 'end_turn' };
    }
    if (prompt === 'reference-check' || (p.prompt.length === 1 && p.prompt[0]?.type === 'resource_link')) {
      text(p.sessionId, JSON.stringify(p.prompt));
      return { stopReason: 'end_turn' };
    }
    if (prompt === 'ordered-chunks') {
      for (let i = 0; i < 200; i++) text(p.sessionId, `chunk-${i} `, 'agent_message_chunk', 'ordered-test');
      return { stopReason: 'end_turn' };
    }
    if (prompt === 'lagged-chunks') {
      for (let i = 0; i < 700; i++) text(p.sessionId, `chunk-${i} `, 'agent_message_chunk', 'lagged-test');
      return { stopReason: 'end_turn' };
    }
    if (prompt.startsWith('/permissions ')) {
      text(p.sessionId, process.env.FAKE_BAD_APPROVAL ? 'assisted' : 'Permission mode: manual');
      return { stopReason: 'end_turn' };
    }
    if (prompt === '/usage') {
      text(
        p.sessionId,
        process.env.FAKE_MODERN_USAGE
          ? `Session Usage\n\nChanges: +318 -813\nRequests: ${s.aic} AI Credits (2h 55m 57s)\nTokens: input 21810.7k, output 92.3k, cached 20870.7k, reasoning 31.8k`
          : `Total usage: ${s.aic} AIC\nDemo model: ${s.aic} AIC\n${s.used} / ${s.context === 'long_context' ? 872000 : 200000} tokens`
      );
      return { stopReason: 'end_turn' };
    }
    if (prompt === '/context') {
      text(
        p.sessionId,
        process.env.FAKE_NO_CONTEXT
          ? 'Context information is not yet available. Send a message first so Copilot can initialize the agent context.'
          : `Context: ${s.used} / ${s.context === 'long_context' ? 872000 : 200000} tokens`
      );
      return { stopReason: 'end_turn' };
    }
    if (prompt === '/session info' && process.env.FAKE_SESSION_INFO) {
      text(p.sessionId, `Session: ${p.sessionId}\nWorking directory: ${s.cwd}`);
      return { stopReason: 'end_turn' };
    }
    if (prompt.startsWith('/rename ')) {
      s.title = prompt.slice(8);
      update(p.sessionId, { sessionUpdate: 'session_info_update', title: s.title });
      save();
      return { stopReason: 'end_turn' };
    }
    if (prompt === 'external-config-change') {
      s.model = s.model === 'demo-gpt' ? 'demo-sonnet' : 'demo-gpt';
      update(p.sessionId, { sessionUpdate: 'config_option_update', configOptions: configs(s) });
      save();
      return { stopReason: 'end_turn' };
    }
    if (prompt === 'crash-peer') process.exit(23);
    if (prompt === 'invalid-peer') {
      process.stderr.write('synthetic-stderr-secret\n');
      process.stdout.write('{"secret":"synthetic-protocol-secret",invalid}\n');
      return undefined;
    }
    const turn = { cancelled: false };
    turns.set(p.sessionId, turn);
    const emit = (value) => {
      s.history.push(value);
      update(p.sessionId, value);
    };
    for (const content of p.prompt) emit({ sessionUpdate: 'user_message_chunk', content });
    if (prompt.startsWith('question-fixture\n')) {
      const form = {
        id: 'model-rewritten-id',
        question: '選択と追記を入力してください',
        schema: {
          type: 'object',
          properties: {
            choice: { type: 'string', enum: ['blue', 'red'] },
            note: { type: 'string' }
          },
          required: ['choice', 'note']
        }
      };
      for (const text of ['確認します。\r', '\n```acp-local-ide-question\r', '\n' + JSON.stringify(form), '\r\n```']) {
        emit({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text } });
      }
      turns.delete(p.sessionId);
      save();
      return { stopReason: 'end_turn' };
    }
    if (prompt.startsWith('question-invalid-fixture\n')) {
      emit({
        sessionUpdate: 'agent_message_chunk',
        content: { type: 'text', text: '作業対象を教えてください。\n```acp-local-ide-question\n{invalid JSON}\n```' }
      });
      turns.delete(p.sessionId);
      save();
      return { stopReason: 'end_turn' };
    }
    if (prompt.startsWith('確認質問への回答\n')) {
      const { choice, note } = JSON.parse(prompt.split('\n').at(-1));
      emit({ sessionUpdate: 'agent_message_chunk', content: { type: 'text', text: `ANSWER:${choice}:${note}` } });
      turns.delete(p.sessionId);
      save();
      return { stopReason: 'end_turn' };
    }
    if (prompt === 'reply-content-test') {
      const wav = Buffer.alloc(46);
      wav.write('RIFF', 0);
      wav.writeUInt32LE(38, 4);
      wav.write('WAVEfmt ', 8);
      wav.writeUInt32LE(16, 16);
      wav.writeUInt16LE(1, 20);
      wav.writeUInt16LE(1, 22);
      wav.writeUInt32LE(8000, 24);
      wav.writeUInt32LE(16000, 28);
      wav.writeUInt16LE(2, 32);
      wav.writeUInt16LE(16, 34);
      wav.write('data', 36);
      wav.writeUInt32LE(2, 40);
      for (const content of [
        { type: 'text', text: '返信の先頭' },
        {
          type: 'image',
          mimeType: 'image/png',
          data: 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aN5sAAAAASUVORK5CYII='
        },
        { type: 'audio', mimeType: 'audio/wav', data: wav.toString('base64') },
        {
          type: 'resource',
          resource: {
            uri: 'file:///fixture/value.bin',
            mimeType: 'text/html',
            blob: Buffer.from('<b>non executable</b>').toString('base64')
          }
        },
        { type: 'resource_link', name: '無効なリンク', uri: 'javascript:window.badResourceLink=true' },
        { type: 'audio', mimeType: 'audio/wav', data: 'not base64' },
        { type: 'text', text: '返信の末尾' }
      ])
        emit({ sessionUpdate: 'agent_message_chunk', content });
      turns.delete(p.sessionId);
      save();
      return { stopReason: 'end_turn' };
    }
    if (prompt === 'hostile-status-test') {
      emit({
        sessionUpdate: 'tool_call',
        toolCallId: 'hostile-status',
        title: 'Synthetic status',
        status: 'auth synthetic-overlay'
      });
      turns.delete(p.sessionId);
      save();
      return { stopReason: 'end_turn' };
    }
    if (prompt.startsWith('elicitation-test')) {
      const stringFormat =
        ['date', 'date-time', 'email', 'uri'].find((format) => prompt === `elicitation-test-${format}`) ?? null;
      const stringField = {
        type: 'string',
        minLength: 1,
        maxLength: 40,
        ...(prompt.includes('unsupported') ? { pattern: '^ok' } : {}),
        ...(stringFormat ? { format: stringFormat } : {})
      };
      const formParams = {
        sessionId: prompt.includes('foreign') ? 'other-session' : p.sessionId,
        mode: 'form',
        message: 'synthetic question text',
        toolCallId: 'synthetic-tool',
        requestedSchema: {
          type: 'object',
          properties: { answer: stringField, enabled: { type: 'boolean' } },
          required: ['answer', 'enabled']
        }
      };
      const resultPromise = ask('elicitation/create', formParams);
      const requestedId = requestId;
      const secondPromise = prompt.includes('two')
        ? ask('elicitation/create', { ...formParams, message: 'second synthetic question' })
        : null;
      if (prompt.includes('end-early')) {
        turns.delete(p.sessionId);
        save();
        return { stopReason: 'end_turn' };
      }
      if (prompt.includes('agent-cancel')) {
        setTimeout(() => write({ method: '$/cancel_request', params: { requestId: requestedId } }), 50);
      }
      if (prompt.includes('duplicate-id')) {
        setTimeout(() => write({ id: requestedId, method: 'elicitation/create', params: formParams }), 100);
      }
      const result = await resultPromise;
      const second = secondPromise ? await secondPromise : null;
      const expected =
        {
          'date-time': '2024-02-29T12:30:45+09:00',
          date: '2024-02-29',
          email: 'alice+tag@example.com',
          uri: 'https://example.com/a?x=1'
        }[stringFormat] ?? 'private-answer-sentinel';
      emit({
        sessionUpdate: 'agent_message_chunk',
        content: {
          type: 'text',
          text: `FORM:${result.action}:${result.content?.answer === expected && result.content?.enabled === false}${second ? `:SECOND:${second.action}` : ''}`
        }
      });
      turns.delete(p.sessionId);
      save();
      return { stopReason: turn.cancelled ? 'cancelled' : 'end_turn' };
    }
    if (prompt.startsWith('plan-test') || prompt.startsWith('/plan ')) {
      emit({ sessionUpdate: 'plan', entries: [{ content: 'Old plan', priority: 'high', status: 'pending' }] });
      emit({
        sessionUpdate: 'plan',
        entries: [
          { content: 'Inspect', priority: 'high', status: 'completed' },
          { content: 'Implement', priority: 'medium', status: 'in_progress' }
        ]
      });
    }
    if (prompt.startsWith('invalid-plan-test'))
      emit({ sessionUpdate: 'plan', entries: [{ content: 'Invalid', priority: 'high', status: 'unknown' }] });
    if (prompt.startsWith('slow')) {
      if (process.env.FAKE_CRASH_START) fs.writeFileSync(process.env.FAKE_CRASH_START, 'started');
      const iterations = prompt === 'slow browser disconnect' ? 800 : 200;
      for (let n = 0; n < iterations && !turn.cancelled; n++) await sleep(25);
      turns.delete(p.sessionId);
      save();
      return { stopReason: turn.cancelled ? 'cancelled' : 'end_turn' };
    }
    const toolId = randomUUID();
    emit({
      sessionUpdate: 'agent_message_chunk',
      content: {
        type: 'text',
        text: imageCount ? `Received ${imageCount} image(s).\n` : '対象となるワークスペースを確認します。\n'
      }
    });
    emit({
      sessionUpdate: 'tool_call',
      toolCallId: toolId,
      kind: 'read',
      title: 'Inspect workspace (demo)',
      status: 'pending',
      rawInput: { path: s.cwd, operation: 'read-only demonstration' }
    });
    let result = { outcome: { outcome: 'cancelled' } };
    if (prompt.includes('no-permission')) result = { outcome: { outcome: 'selected', optionId: 'allow-once' } };
    else
      result = await ask('session/request_permission', {
        sessionId: p.sessionId,
        toolCall: { toolCallId: toolId, title: 'Inspect workspace (demo)', kind: 'read', rawInput: { path: s.cwd } },
        options: [
          { optionId: 'allow-once', name: 'Allow once', kind: 'allow_once' },
          { optionId: 'reject-once', name: 'Reject', kind: 'reject_once' },
          { optionId: 'allow-always', name: 'Allow always', kind: 'allow_always' }
        ]
      });
    const allowed =
      result.outcome?.outcome === 'selected' && result.outcome.optionId === 'allow-once' && !turn.cancelled;
    emit({
      sessionUpdate: 'tool_call_update',
      toolCallId: toolId,
      status: allowed ? 'completed' : 'failed',
      rawOutput: { allowed, note: 'Fixture did not execute any tool.' }
    });
    const answer = prompt.includes('xss')
      ? '<img src=x onerror="window.XSS=true"><script>window.XSS=true</script> [broken](http://%)'
      : allowed
        ? '## 確認結果\n\n承認が今回のみ適用されました。この応答はテスト用データです。\n\n```js\nconst permission = "allow_once";\n```\n\n実行ステップも回答もコピーできます。'
        : 'Permission was denied. No tool was executed.';
    const messageId = randomUUID();
    for (let n = 0; n < answer.length && !turn.cancelled; n += 14) {
      emit({
        sessionUpdate: 'agent_message_chunk',
        messageId,
        content: { type: 'text', text: answer.slice(n, n + 14) }
      });
      await sleep(1);
    }
    s.used += 120;
    s.aic = Math.round((s.aic + 0.12) * 100) / 100;
    s.updatedAt = new Date().toISOString();
    if (s.title === 'New conversation') {
      s.title = prompt.slice(0, 60);
      update(p.sessionId, { sessionUpdate: 'session_info_update', title: s.title });
    }
    controls(p.sessionId);
    save();
    turns.delete(p.sessionId);
    return { stopReason: turn.cancelled ? 'cancelled' : 'end_turn' };
  }
  if (method === 'test/echo') {
    await sleep(p.delay ?? 0);
    return p;
  }
  if (method === 'test/countable') {
    syntheticCountableRequests++;
    return {};
  }
  if (method === 'test/count') return { count: syntheticCountableRequests };
  if (method === 'test/utf8') {
    const bytes = Buffer.from(JSON.stringify({ jsonrpc: '2.0', id, result: { text: '日本語\ud83e\udde0' } }) + '\n');
    for (const byte of bytes) {
      process.stdout.write(Buffer.from([byte]));
      await sleep(1);
    }
    return undefined;
  }
  if (method === 'test/invalid') {
    process.stdout.write('{"secret":"synthetic-protocol-secret",invalid}\n');
    return undefined;
  }
  if (method === 'test/invalid-error') {
    write({ id, error: { code: 'synthetic-protocol-secret', message: 'invalid' } });
    return undefined;
  }
  if (method === 'test/oversized') {
    process.stdout.write('x'.repeat(16 * 1024 * 1024 + 1));
    return undefined;
  }
  if (method === 'test/incomplete') {
    process.stdout.end('{"secret":"synthetic-protocol-secret"', () => process.exit(0));
    return undefined;
  }
  if (method === 'test/close') process.exit(23);
  if (method === 'test/client-method') return await ask('fs/read_text_file', { path: '/etc/passwd' });
  if (method === 'test/client-elicitation')
    return await ask('elicitation/create', { requestId: 1, mode: p.mode, message: 'synthetic' });
  if (method === 'test/hang') return await new Promise(() => {});
  throw Object.assign(new Error(`Unknown method ${method}`), { code: -32601 });
}
const input = createInterface({ input: process.stdin, crlfDelay: Infinity });
input.on('line', (line) => {
  let message;
  try {
    message = JSON.parse(line);
  } catch {
    return;
  }
  if (!message.method) {
    const resolve = waiting.get(message.id);
    waiting.delete(message.id);
    resolve?.(message.result ?? { error: message.error });
    return;
  }
  Promise.resolve(handle(message.method, message.params ?? {}, message.id)).then(
    (result) => {
      if (message.id !== undefined && result !== undefined) write({ id: message.id, result });
    },
    (error) => {
      if (message.id !== undefined)
        write({ id: message.id, error: { code: error.code ?? -32000, message: error.message } });
    }
  );
});
input.on('close', () => {
  if (process.env.FAKE_EOF_MARKER) fs.writeFileSync(process.env.FAKE_EOF_MARKER, 'received');
  if (process.env.FAKE_IGNORE_EOF === '1') {
    if (process.env.FAKE_CRASH_DONE) setTimeout(() => fs.writeFileSync(process.env.FAKE_CRASH_DONE, 'completed'), 4000);
    if (process.env.FAKE_CRASH_EXIT_MS) setTimeout(() => process.exit(0), Number(process.env.FAKE_CRASH_EXIT_MS));
    setInterval(() => {}, 1000);
  } else if (process.env.FAKE_EOF_FINAL_UPDATE && lastOpenedSession) {
    text(lastOpenedSession, 'synthetic final EOF notification');
    setTimeout(() => process.exit(0), 50);
  } else process.exit(0);
});
