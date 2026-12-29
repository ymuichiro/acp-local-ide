import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import {
  createElicitationManager,
  createFormCard,
  describeForm,
  validateElicitations,
  validateFormValues,
  createSetupElicitationManager,
  validateSetupElicitations
} from '../public/elicitation.mjs';

test('date and date-time forms validate the same shared cases as the server', () => {
  const cases = JSON.parse(fs.readFileSync(new URL('./fixtures/elicitation-date-cases.json', import.meta.url), 'utf8'));
  for (const format of ['date', 'date-time']) {
    const form = describeForm({ properties: { when: { type: 'string', format } }, required: ['when'] });
    for (const value of cases[format].valid)
      assert.doesNotThrow(() => validateFormValues(form, new Map([['when', value]])), `${format}: ${value}`);
    for (const value of cases[format].invalid)
      assert.throws(() => validateFormValues(form, new Map([['when', value]])), `${format}: ${value}`);
  }
  assert.doesNotThrow(() =>
    describeForm({ properties: { d: { type: 'string', format: 'date', default: '2024-02-29' } } })
  );
  assert.throws(() => describeForm({ properties: { d: { type: 'string', format: 'date', default: '2023-02-29' } } }));
  assert.throws(() => describeForm({ properties: { d: { type: 'string', format: 'date-time', pattern: '^2024' } } }));
  assert.throws(() =>
    describeForm({ properties: { d: { type: 'string', format: 'date-time', default: '2024-02-29T12:00:00' } } })
  );
});

test('email and URI forms validate the same shared cases as the server', () => {
  const cases = JSON.parse(
    fs.readFileSync(new URL('./fixtures/elicitation-string-formats.json', import.meta.url), 'utf8')
  );
  for (const format of ['email', 'uri']) {
    const form = describeForm({ properties: { value: { type: 'string', format } }, required: ['value'] });
    for (const value of cases[format].valid)
      assert.doesNotThrow(() => validateFormValues(form, new Map([['value', value]])), `${format}: ${value}`);
    for (const value of cases[format].invalid)
      assert.throws(() => validateFormValues(form, new Map([['value', value]])), `${format}: ${value}`);
  }
  assert.throws(() =>
    describeForm({ properties: { v: { type: 'string', format: 'email', default: 'a..b@example.com' } } })
  );
  assert.throws(() =>
    describeForm({ properties: { v: { type: 'string', format: 'uri', default: 'https://example.com/%GG' } } })
  );
});

test('form choices, defaults and explicitly empty values survive validation', () => {
  const form = describeForm({
    type: 'object',
    properties: {
      text: { type: 'string', minLength: 0, maxLength: 3, default: '' },
      color: {
        type: 'string',
        oneOf: [
          { const: 'r', title: 'Red' },
          { const: 'b', title: 'Blue' }
        ]
      },
      enabled: { type: 'boolean', default: false },
      count: { type: 'integer', minimum: 1, maximum: 4 },
      tags: {
        type: 'array',
        items: {
          anyOf: [
            { const: 'x', title: 'First' },
            { const: 'y', title: 'Second' }
          ]
        },
        minItems: 1
      }
    },
    required: ['text', 'enabled', 'tags']
  });
  assert.equal(form.fields.find((field) => field.name === 'enabled').default, false);
  assert.deepEqual(form.fields.find((field) => field.name === 'color').options[0], { value: 'r', label: 'Red' });
  const result = validateFormValues(
    form,
    new Map([
      ['text', ''],
      ['enabled', false],
      ['tags', ['x']]
    ])
  );
  assert.equal(Object.getPrototypeOf(result), null);
  assert.equal(JSON.stringify(result), '{"text":"","enabled":false,"tags":["x"]}');
  assert.throws(() =>
    validateFormValues(
      form,
      new Map([
        ['enabled', false],
        ['tags', ['x']]
      ])
    )
  );
  assert.throws(() =>
    validateFormValues(
      form,
      new Map([
        ['text', 'a'],
        ['enabled', false],
        ['tags', ['x', 'x']]
      ])
    )
  );
  assert.throws(() =>
    validateFormValues(
      form,
      new Map([
        ['text', 'abcd'],
        ['enabled', false],
        ['tags', ['x']]
      ])
    )
  );
  assert.throws(() =>
    validateFormValues(
      form,
      new Map([
        ['text', 'a'],
        ['enabled', false],
        ['tags', ['z']]
      ])
    )
  );
  assert.throws(() =>
    validateFormValues(
      form,
      new Map([
        ['text', 'a'],
        ['enabled', false],
        ['tags', ['x']],
        ['count', 2.5]
      ])
    )
  );
  assert.throws(() =>
    validateFormValues(
      form,
      new Map([
        ['text', 'a'],
        ['enabled', false],
        ['tags', ['x']],
        ['extra', 'x']
      ])
    )
  );
});

test('unknown constraints, unsafe names, invalid defaults and oversized schemas fail closed', () => {
  for (const schema of [
    { properties: { s: { type: 'string', pattern: '^a' } } },
    { properties: { s: { type: 'string', format: 'unknown' } } },
    { properties: { s: { type: 'string', enum: ['a'], oneOf: [{ const: 'a', title: 'A' }] } } },
    { properties: { s: { type: 'string', default: 'x', enum: ['a'] } } },
    JSON.parse('{"properties":{"__proto__":{"type":"string"}}}'),
    { properties: { s: { type: '_future' } } },
    { properties: { s: { type: 'integer', minimum: 3, maximum: 1 } } },
    { properties: { s: { type: 'string' } }, required: ['missing'] },
    { properties: { s: { type: 'string', description: 'a'.repeat(70_000) } } }
  ])
    assert.throws(() => describeForm(schema));
});

test('string limits use Unicode code points and numeric limits remain finite', () => {
  const form = describeForm({
    properties: {
      s: { type: 'string', minLength: 1, maxLength: 1 },
      n: { type: 'number', minimum: -2, maximum: 2 }
    },
    required: ['s']
  });
  assert.doesNotThrow(() =>
    validateFormValues(
      form,
      new Map([
        ['s', '😀'],
        ['n', 1.25]
      ])
    )
  );
  assert.throws(() => validateFormValues(form, new Map([['s', '😀a']])));
  assert.throws(() =>
    validateFormValues(
      form,
      new Map([
        ['s', 'a'],
        ['n', Infinity]
      ])
    )
  );
  assert.throws(() =>
    validateFormValues(
      form,
      new Map([
        ['s', 'a'],
        ['n', 3]
      ])
    )
  );
});

class Element {
  constructor(tag, ownerDocument) {
    this.ownerDocument = ownerDocument;
    this.tag = tag;
    this.localName = tag;
    this.children = [];
    this.listeners = {};
    this.attributes = new Map();
    this.textContent = '';
    this.parent = null;
  }
  append(...children) {
    for (const child of children) {
      if (child.parent) child.parent.children = child.parent.children.filter((entry) => entry !== child);
      child.parent = this;
      this.children.push(child);
    }
  }
  setAttribute(name, value) {
    this.attributes.set(name, value);
  }
  remove() {
    if (this.parent) this.parent.children = this.parent.children.filter((entry) => entry !== this);
    this.parent = null;
  }
  addEventListener(name, listener) {
    (this.listeners[name] ??= []).push(listener);
  }
  removeEventListener(name, listener) {
    this.listeners[name] = (this.listeners[name] ?? []).filter((entry) => entry !== listener);
  }
  fire(name) {
    for (const listener of this.listeners[name] ?? []) listener({ target: this });
  }
  click() {
    for (let node = this; node; node = node.parent) if (node.disabled) return;
    this.fire('click');
  }
  showModal() {
    this.open = true;
  }
  close() {
    this.open = false;
    this.fire('close');
  }
}
const document = { createElement: (tag) => new Element(tag, document) };
document.body = document.createElement('body');
document.activeElement = document.body;
function find(node, predicate) {
  if (predicate(node)) return node;
  for (const child of node.children) {
    const match = find(child, predicate);
    if (match) return match;
  }
  return null;
}

test('question descriptions identify the corresponding native controls on separate cards', () => {
  const request = {
    agent: 'Example',
    message: 'Choose',
    schema: {
      properties: {
        text: { type: 'string', description: 'Text description' },
        enabled: { type: 'boolean', description: 'Choice description' },
        optional: { type: 'string' }
      },
      required: ['text', 'enabled', 'optional']
    }
  };
  const first = createFormCard(document, request, async () => {}).node;
  const second = createFormCard(document, request, async () => {}).node;
  for (const card of [first, second]) {
    for (const text of ['Text description', 'Choice description']) {
      const description = find(card, (node) => node.textContent === text);
      assert.ok(description.id);
      const control = find(card, (node) => node.attributes.get('aria-describedby') === description.id);
      assert.ok(control.id);
      assert.match(control.className, /nui-input/);
      assert.ok(find(card, (node) => node.tag === 'label' && node.htmlFor === control.id));
    }
    assert.ok(find(card, (node) => node.tag === 'textarea' && !node.attributes.has('aria-describedby')));
  }
  assert.notEqual(
    find(first, (node) => node.textContent === 'Text description').id,
    find(second, (node) => node.textContent === 'Text description').id
  );
});

test('URI form values remain text and require review before being sent', () => {
  const sent = [];
  const card = createFormCard(
    document,
    {
      agent: 'Example',
      message: 'Enter a URI',
      schema: { properties: { value: { type: 'string', format: 'uri' } }, required: ['value'] }
    },
    async (action, content) => sent.push({ action, content })
  );
  const input = find(card.node, (node) => node.tag === 'textarea');
  input.value = 'javascript:window.marker=1';
  input.fire('input');
  find(card.node, (node) => node.textContent === '回答内容を確認').click();
  assert.ok(find(card.node, (node) => node.tag === 'pre' && node.textContent.includes('javascript:window.marker=1')));
  assert.equal(
    find(card.node, (node) => node.tag === 'a'),
    null
  );
  assert.equal(sent.length, 0);
  find(card.node, (node) => node.textContent === '回答を送信').click();
  assert.equal(sent[0].content.value, 'javascript:window.marker=1');
});

test('question card requires review, invalidates it on edits and sends only once', async () => {
  const sent = [];
  let finish;
  const pending = new Promise((resolve) => {
    finish = resolve;
  });
  const card = createFormCard(
    document,
    {
      agent: 'Example',
      message: '<img src=x>',
      schema: {
        properties: { text: { type: 'string', default: '' }, enabled: { type: 'boolean', default: false } },
        required: ['enabled']
      }
    },
    async (...args) => {
      sent.push(args);
      await pending;
    }
  );
  const button = (text) => find(card.node, (node) => node.tag === 'button' && node.textContent === text);
  const input = find(card.node, (node) => node.tag === 'textarea');
  assert.ok(find(card.node, (node) => node.tag === 'p' && node.textContent === '<img src=x>'));
  button('回答を送信').click();
  assert.equal(sent.length, 0);
  input.fire('compositionstart');
  button('回答内容を確認').click();
  assert.equal(button('回答を送信').hidden, true);
  input.fire('compositionend');
  button('回答内容を確認').click();
  assert.equal(button('回答を送信').hidden, false);
  input.value = 'changed';
  input.fire('input');
  button('回答を送信').click();
  assert.equal(sent.length, 0);
  button('回答内容を確認').click();
  button('回答を送信').click();
  button('回答を送信').click();
  assert.equal(sent.length, 1);
  assert.deepEqual(JSON.parse(JSON.stringify(sent[0])), ['accept', { text: 'changed', enabled: false }]);
  finish();
  await pending;
});

test('a follow-up with an unknown delivery error stays protected against retry', async () => {
  const sent = [];
  const card = createFormCard(
    document,
    { agent: 'Example', message: 'Choose', schema: {}, followUp: true },
    async (action) => {
      sent.push(action);
      throw new Error('network dropped');
    }
  );
  const button = (text) => find(card.node, (node) => node.tag === 'button' && node.textContent === text);
  button('回答内容を確認').click();
  button('回答を送信').click();
  await Promise.resolve();
  assert.ok(find(card.node, (node) => node.textContent.includes('回答結果を確認できません')));
  card.setAvailable(false);
  card.setAvailable(true);
  button('回答を送信').click();
  button('キャンセル').click();
  assert.deepEqual(sent, ['accept']);
});

test('decline and cancel remain distinct and offline cards cannot send', async () => {
  for (const [label, expected] of [
    ['回答を拒否', 'decline'],
    ['キャンセル', 'cancel']
  ]) {
    const sent = [];
    const card = createFormCard(document, { agent: 'Example', message: 'Choose', schema: {} }, async (action) => {
      sent.push(action);
    });
    const button = find(card.node, (node) => node.tag === 'button' && node.textContent === label);
    card.setAvailable(false);
    button.click();
    assert.deepEqual(sent, []);
    card.setAvailable(true);
    button.click();
    button.click();
    assert.deepEqual(sent, [expected]);
  }
});

test('question labels and reviewed answers show directional controls without changing sent values', () => {
  const sent = [],
    control = '\u202e';
  const card = createFormCard(
    document,
    {
      agent: `agent${control}name`,
      message: `message${control}text`,
      schema: { properties: { answer: { type: 'string', title: `field${control}name` } }, required: ['answer'] }
    },
    async (action, content) => sent.push({ action, content })
  );
  assert.ok(find(card.node, (node) => node.textContent === 'agent\\u202ename からの質問'));
  assert.ok(find(card.node, (node) => node.textContent === 'message\\u202etext'));
  assert.ok(find(card.node, (node) => node.textContent === 'field\\u202ename（必須）'));
  const input = find(card.node, (node) => node.tag === 'textarea');
  input.value = `answer${control}value`;
  input.fire('input');
  find(card.node, (node) => node.textContent === '回答内容を確認').click();
  assert.ok(find(card.node, (node) => node.tag === 'pre' && node.textContent.includes('answer\\u202evalue')));
  find(card.node, (node) => node.textContent === '回答を送信').click();
  assert.equal(sent[0].content.answer, `answer${control}value`);
});

test('manager preserves a draft across refresh, rejects stale targets and invalidates removed cards', () => {
  const active = { rowId: 1, agentProfileId: 'copilot', sessionId: 's', epoch: 'e', cwd: '/example' };
  const request = {
    id: 'request',
    rowId: 1,
    agentProfileId: 'copilot',
    sessionId: 's',
    epoch: 'e',
    message: 'Choose',
    schema: { properties: { text: { type: 'string' } }, required: ['text'] }
  };
  const sent = [];
  const container = document.createElement('section');
  const manager = createElicitationManager({
    document,
    container,
    answer: async (body) => {
      sent.push(body);
    }
  });
  manager.update({ requests: [request], active, agent: { name: 'Agent' }, online: true });
  const original = container.children[0];
  const input = find(original, (node) => node.tag === 'textarea');
  input.value = 'draft';
  input.fire('input');
  manager.update({ requests: [request], active, agent: { name: 'Agent' }, online: true });
  assert.equal(container.children[0], original);
  assert.equal(input.value, 'draft');
  assert.throws(() => validateElicitations([{ ...request, epoch: 'other' }], active));
  assert.throws(() => validateElicitations([request, request], active));
  const review = find(original, (node) => node.tag === 'button' && node.textContent === '回答内容を確認');
  const send = find(original, (node) => node.tag === 'button' && node.textContent === '回答を送信');
  review.click();
  manager.update({ requests: [], active, online: true });
  send.click();
  assert.equal(container.hidden, true);
  assert.deepEqual(sent, []);
});

test('setup questions remain tied to the live server and close on disconnect', () => {
  const request = {
    id: 'a839479d-66ac-4b7f-8267-b52aed355319',
    agent: 'synthetic-agent',
    operation: '会話開始',
    workspace: '/synthetic',
    message: 'Which option?',
    schema: { properties: { text: { type: 'string' } }, required: ['text'] }
  };
  const sent = [],
    dialog = document.createElement('dialog'),
    container = document.createElement('div');
  const manager = createSetupElicitationManager({
    document,
    dialog,
    container,
    answer: async (body) => sent.push(body)
  });
  assert.throws(() => validateSetupElicitations([request, request]));
  assert.throws(() => validateSetupElicitations([{ ...request, operation: 'unknown' }]));
  manager.update({ requests: [request], online: true, bootId: 'first', phase: 'loading', active: null });
  assert.equal(dialog.open, true);
  const original = container.children[0],
    input = find(original, (node) => node.tag === 'textarea');
  assert.ok(find(original, (node) => node.textContent === '操作: 会話開始 / 作業場所: "/synthetic"'));
  input.value = 'draft';
  input.fire('input');
  manager.update({ requests: [request], online: true, bootId: 'first', phase: 'loading', active: null });
  assert.equal(container.children[0], original);
  assert.equal(input.value, 'draft');
  const review = find(original, (node) => node.textContent === '回答内容を確認');
  const send = find(original, (node) => node.textContent === '回答を送信');
  review.click();
  manager.update({ requests: [request], online: false, bootId: 'first', phase: 'loading', active: null });
  send.click();
  assert.equal(dialog.open, false);
  assert.deepEqual(sent, []);
  manager.update({ requests: [request], online: true, bootId: 'second', phase: 'loading', active: null });
  const replacement = container.children[0];
  assert.notEqual(replacement, original);
  find(replacement, (node) => node.textContent === 'キャンセル').click();
  assert.deepEqual(sent, [{ id: request.id, action: 'cancel' }]);
  manager.update({ requests: [], online: true, bootId: 'second' });
  assert.equal(dialog.open, false);
});

test('discovery questions require the current listing workspace', () => {
  const request = {
    id: 'a839479d-66ac-4b7f-8267-b52aed355319',
    agent: 'synthetic-agent',
    operation: '既存会話の検索',
    workspace: '/synthetic',
    message: 'Choose',
    schema: {}
  };
  assert.doesNotThrow(() => validateSetupElicitations([request], { phase: 'listing', active: { cwd: '/synthetic' } }));
  assert.throws(() => validateSetupElicitations([request], { phase: 'loading', active: null }));
  assert.throws(() => validateSetupElicitations([request], { phase: 'listing', active: { cwd: '/other' } }));
  const sent = [],
    dialog = document.createElement('dialog'),
    container = document.createElement('div');
  const manager = createSetupElicitationManager({
    document,
    dialog,
    container,
    answer: async (body) => sent.push(body)
  });
  manager.update({
    requests: [request],
    online: true,
    bootId: 'first',
    phase: 'listing',
    active: { cwd: '/synthetic' }
  });
  assert.ok(find(container, (node) => node.textContent === '操作: 既存会話の検索 / 作業場所: "/synthetic"'));
  find(container, (node) => node.textContent === '回答を拒否').click();
  assert.deepEqual(sent, [{ id: request.id, action: 'decline' }]);
});

test('the actual workspace is compared unchanged while controls are visible in its label', () => {
  const workspace = '/synthetic/dir\u202eexample';
  const request = {
    id: 'a839479d-66ac-4b7f-8267-b52aed355319',
    agent: 'agent',
    operation: '既存会話の検索',
    workspace,
    message: 'Choose',
    schema: {}
  };
  const dialog = document.createElement('dialog'),
    container = document.createElement('div');
  const manager = createSetupElicitationManager({ document, dialog, container, answer: async () => {} });
  manager.update({ requests: [request], online: true, bootId: 'first', phase: 'listing', active: { cwd: workspace } });
  assert.ok(find(container, (node) => node.textContent.includes('/synthetic/dir\\u202eexample')));
  assert.throws(() =>
    validateSetupElicitations([request], { phase: 'listing', active: { cwd: '/synthetic/direxample' } })
  );
});
