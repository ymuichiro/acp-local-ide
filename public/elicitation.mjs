import {
  openDialog,
  closeDialog,
  buttonProps,
  inputProps,
  statusProps,
  fieldProps
} from './vendor/notelligent-ui/notelligent-ui.mjs';
// A bounded, deliberately conservative view of ACP form elicitations.
// The Rust backend remains authoritative and validates every answer again.
import { visiblePermissionText } from './history.mjs';

const MAX_BYTES = 64 * 1024;
const MAX_TEXT = 16 * 1024;
const MAX_FIELDS = 32;
const MAX_CHOICES = 128;
const MAX_NUMBER = Number.MAX_SAFE_INTEGER;
let fieldSequence = 0;
const encoder = new TextEncoder();
const bytes = (value) => encoder.encode(value).length;
const isObject = (value) => value !== null && typeof value === 'object' && !Array.isArray(value);
const present = (value) => value !== undefined && value !== null;

function invalid() {
  throw new Error('この質問の形式または回答には対応していません。');
}
function keys(object, allowed) {
  if (!isObject(object) || Object.keys(object).some((key) => !allowed.includes(key))) invalid();
  if (present(object._meta) && !isObject(object._meta)) invalid();
  for (const key of ['title', 'description']) {
    if (present(object[key]) && (typeof object[key] !== 'string' || bytes(object[key]) > MAX_TEXT)) invalid();
  }
}
function bound(value, fallback, max) {
  if (!present(value)) return fallback;
  if (!Number.isSafeInteger(value) || value < 0) invalid();
  return Math.min(value, max);
}
function optionList(value, titled) {
  if (!Array.isArray(value) || !value.length || value.length > MAX_CHOICES) invalid();
  const seen = new Set();
  return value.map((entry) => {
    if (titled) {
      keys(entry, ['const', 'title', 'description', '_meta']);
      if (typeof entry.title !== 'string') invalid();
    }
    const id = titled ? entry.const : entry;
    if (typeof id !== 'string' || bytes(id) > MAX_TEXT || seen.has(id)) invalid();
    seen.add(id);
    return { value: id, label: titled ? entry.title : id };
  });
}
function numberBound(value, integer) {
  if (!present(value)) return null;
  if (
    typeof value !== 'number' ||
    !Number.isFinite(value) ||
    Math.abs(value) > MAX_NUMBER ||
    (integer && !Number.isInteger(value))
  )
    invalid();
  return value;
}
function validDate(value) {
  const match = /^([0-9]{4})-([0-9]{2})-([0-9]{2})$/.exec(value);
  if (!match || match[0] !== value) return false;
  const year = Number(match[1]),
    month = Number(match[2]),
    day = Number(match[3]);
  const leap = year % 4 === 0 && (year % 100 !== 0 || year % 400 === 0);
  const days = [0, 31, leap ? 29 : 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
  return month >= 1 && month <= 12 && day >= 1 && day <= days[month];
}
function validDateTime(value) {
  const match =
    /^([0-9]{4}-[0-9]{2}-[0-9]{2})[Tt]([0-9]{2}):([0-9]{2}):([0-9]{2})(?:\.[0-9]+)?([Zz]|[+-][0-9]{2}:[0-9]{2})$/.exec(
      value
    );
  if (
    !match ||
    match[0] !== value ||
    !validDate(match[1]) ||
    Number(match[2]) > 23 ||
    Number(match[3]) > 59 ||
    Number(match[4]) > 59
  )
    return false;
  const offset = match[5];
  return offset === 'Z' || offset === 'z' || (Number(offset.slice(1, 3)) <= 23 && Number(offset.slice(4, 6)) <= 59);
}
const alpha = (char) => (char >= 'a' && char <= 'z') || (char >= 'A' && char <= 'Z');
const digit = (char) => char >= '0' && char <= '9';
const alphanumeric = (char) => alpha(char) || digit(char);
function validEmail(value) {
  if (value.length > 254 || [...value].some((char) => char.charCodeAt(0) > 127)) return false;
  const parts = value.split('@');
  if (parts.length !== 2) return false;
  const [local, domain] = parts;
  if (!local || local.length > 64 || !domain || domain.length > 253) return false;
  return (
    local
      .split('.')
      .every((part) => part && [...part].every((char) => alphanumeric(char) || "!#$%&'*+/=?^_`{|}~-".includes(char))) &&
    domain
      .split('.')
      .every(
        (label) =>
          label &&
          label.length <= 63 &&
          alphanumeric(label[0]) &&
          alphanumeric(label.at(-1)) &&
          [...label].every((char) => alphanumeric(char) || char === '-')
      )
  );
}
function validUriComponent(value, extra) {
  const hexadecimal = (char) => digit(char) || (char >= 'a' && char <= 'f') || (char >= 'A' && char <= 'F');
  for (let i = 0; i < value.length; i++) {
    const char = value[i];
    if (char === '%') {
      if (i + 2 >= value.length || !hexadecimal(value[i + 1]) || !hexadecimal(value[i + 2])) return false;
      i += 2;
    } else if (!alphanumeric(char) && !"-._~!$&'()*+,;=".includes(char) && !extra.includes(char)) return false;
  }
  return true;
}
function validUri(value) {
  if ([...value].some((char) => char.charCodeAt(0) > 127)) return false;
  const colon = value.indexOf(':');
  if (colon <= 0) return false;
  const scheme = value.slice(0, colon);
  if (!alpha(scheme[0]) || ![...scheme].every((char) => alphanumeric(char) || '+-.'.includes(char))) return false;
  const rest = value.slice(colon + 1),
    hash = rest.indexOf('#');
  const beforeFragment = hash < 0 ? rest : rest.slice(0, hash),
    fragment = hash < 0 ? null : rest.slice(hash + 1);
  if (fragment !== null && !validUriComponent(fragment, ':@/?')) return false;
  const question = beforeFragment.indexOf('?');
  const hierarchy = question < 0 ? beforeFragment : beforeFragment.slice(0, question);
  const query = question < 0 ? null : beforeFragment.slice(question + 1);
  if (query !== null && !validUriComponent(query, ':@/?')) return false;
  const http = ['http', 'https'].includes(scheme.toLowerCase());
  let targetPath = hierarchy;
  if (hierarchy.startsWith('//')) {
    const after = hierarchy.slice(2),
      slash = after.indexOf('/');
    const authority = slash < 0 ? after : after.slice(0, slash);
    targetPath = slash < 0 ? '' : after.slice(slash);
    const at = authority.lastIndexOf('@');
    if (at >= 0 && !validUriComponent(authority.slice(0, at), ':')) return false;
    const hostPort = at < 0 ? authority : authority.slice(at + 1),
      portIndex = hostPort.indexOf(':');
    const host = portIndex < 0 ? hostPort : hostPort.slice(0, portIndex);
    const port = portIndex < 0 ? null : hostPort.slice(portIndex + 1);
    if (!validUriComponent(host, '') || (http && !host) || (port !== null && ![...port].every(digit))) return false;
  } else if (http) return false;
  return validUriComponent(targetPath, ':@/');
}

/** Parse only the form subset the server can validate. Unknown constraints fail closed. */
export function describeForm(schema) {
  if (bytes(JSON.stringify(schema)) > MAX_BYTES) invalid();
  keys(schema, ['type', 'title', 'description', 'properties', 'required', '_meta']);
  if (present(schema.type) && schema.type !== 'object') invalid();
  const properties = schema.properties ?? {};
  if (!isObject(properties) || Object.keys(properties).length > MAX_FIELDS) invalid();
  const required = schema.required ?? [];
  if (
    !Array.isArray(required) ||
    required.length > MAX_FIELDS ||
    required.some((name) => typeof name !== 'string' || !Object.hasOwn(properties, name)) ||
    new Set(required).size !== required.length
  )
    invalid();
  const fields = Object.entries(properties).map(([name, property]) => {
    if (!name || bytes(name) > 256 || ['__proto__', 'prototype', 'constructor'].includes(name) || !isObject(property))
      invalid();
    const field = {
      name,
      title: property.title ?? name,
      description: property.description ?? '',
      required: required.includes(name),
      default: property.default
    };
    if (property.type === 'string') {
      keys(property, [
        'type',
        'title',
        'description',
        'default',
        'minLength',
        'maxLength',
        'enum',
        'oneOf',
        'pattern',
        'format',
        '_meta'
      ]);
      if (
        present(property.pattern) ||
        (present(property.format) && !['date', 'date-time', 'email', 'uri'].includes(property.format)) ||
        (present(property.enum) && present(property.oneOf))
      )
        invalid();
      field.kind = 'string';
      field.format = property.format ?? null;
      field.min = bound(property.minLength, 0, Number.MAX_SAFE_INTEGER);
      field.max = bound(property.maxLength, MAX_TEXT, MAX_TEXT);
      if (field.min > field.max) invalid();
      field.options = present(property.enum)
        ? optionList(property.enum, false)
        : present(property.oneOf)
          ? optionList(property.oneOf, true)
          : null;
    } else if (property.type === 'boolean') {
      keys(property, ['type', 'title', 'description', 'default', '_meta']);
      field.kind = 'boolean';
    } else if (property.type === 'number' || property.type === 'integer') {
      keys(property, ['type', 'title', 'description', 'default', 'minimum', 'maximum', '_meta']);
      field.kind = property.type;
      field.min = numberBound(property.minimum, field.kind === 'integer');
      field.max = numberBound(property.maximum, field.kind === 'integer');
      if (field.min !== null && field.max !== null && field.min > field.max) invalid();
    } else if (property.type === 'array') {
      keys(property, ['type', 'title', 'description', 'default', 'items', 'minItems', 'maxItems', '_meta']);
      const items = property.items;
      keys(items, ['type', 'enum', 'anyOf', '_meta']);
      if (present(items.enum) && !present(items.anyOf) && (!present(items.type) || items.type === 'string')) {
        field.options = optionList(items.enum, false);
      } else if (!present(items.enum) && present(items.anyOf) && !present(items.type)) {
        field.options = optionList(items.anyOf, true);
      } else invalid();
      field.kind = 'array';
      field.min = bound(property.minItems, 0, Number.MAX_SAFE_INTEGER);
      field.max = bound(property.maxItems, MAX_CHOICES, MAX_CHOICES);
      if (field.min > field.max) invalid();
    } else invalid();
    if (present(field.default)) validateValue(field, field.default);
    return field;
  });
  return { title: schema.title ?? '', description: schema.description ?? '', fields };
}

function validateValue(field, value) {
  if (field.kind === 'string') {
    if (
      typeof value !== 'string' ||
      bytes(value) > MAX_TEXT ||
      [...value].length < field.min ||
      [...value].length > field.max ||
      (field.options && !field.options.some((option) => option.value === value)) ||
      (field.format === 'date' && !validDate(value)) ||
      (field.format === 'date-time' && !validDateTime(value)) ||
      (field.format === 'email' && !validEmail(value)) ||
      (field.format === 'uri' && !validUri(value))
    )
      invalid();
  } else if (field.kind === 'boolean') {
    if (typeof value !== 'boolean') invalid();
  } else if (field.kind === 'number' || field.kind === 'integer') {
    if (
      typeof value !== 'number' ||
      !Number.isFinite(value) ||
      Math.abs(value) > MAX_NUMBER ||
      (field.kind === 'integer' && !Number.isInteger(value)) ||
      (field.min !== null && value < field.min) ||
      (field.max !== null && value > field.max)
    )
      invalid();
  } else if (field.kind === 'array') {
    if (
      !Array.isArray(value) ||
      value.length < field.min ||
      value.length > field.max ||
      new Set(value).size !== value.length ||
      value.some((item) => !field.options.some((option) => option.value === item))
    )
      invalid();
  } else invalid();
}

/** Values are a Map so missing fields and an explicitly empty value stay distinct. */
export function validateFormValues(form, values) {
  if (!(values instanceof Map) || values.size > form.fields.length) invalid();
  const result = Object.create(null);
  for (const field of form.fields) {
    if (!values.has(field.name)) {
      if (field.required) invalid();
      continue;
    }
    const value = values.get(field.name);
    validateValue(field, value);
    result[field.name] = value;
  }
  for (const name of values.keys()) if (!form.fields.some((field) => field.name === name)) invalid();
  if (bytes(JSON.stringify(result)) > MAX_BYTES) invalid();
  return result;
}

/** Construct a text-only, review-before-send question card. */
export function createFormCard(document, request, onAnswer, onFocusHandoff) {
  if (
    typeof request?.message !== 'string' ||
    bytes(request.message) > MAX_TEXT ||
    typeof request?.agent !== 'string' ||
    !request.agent ||
    typeof onAnswer !== 'function'
  )
    invalid();
  const form = describeForm(request.schema);
  const make = (tag, text) => {
    const node = document.createElement(tag);
    if (text !== undefined) node.textContent = visiblePermissionText(text);
    return node;
  };
  const card = make('section');
  card.className = 'elicitation-card';
  card.append(make('h3', `${request.agent} からの質問`));
  if (request.scope) card.append(make('p', String(request.scope)));
  card.append(make('p', request.message));
  if (form.title) card.append(make('h4', form.title));
  if (form.description) card.append(make('p', form.description));
  const controls = make('fieldset');
  controls.append(make('legend', '回答'));
  card.append(controls);
  const readers = new Map();
  let reviewValue = null;
  let available = true;
  let busy = false;
  const composing = new Set();
  const status = make('p');
  status.setAttribute('role', 'status');
  status.className = statusProps({ className: status.className || '' }).className;
  const review = make('pre');
  review.hidden = true;
  const reviewButton = make('button', '回答内容を確認');
  reviewButton.type = 'button';
  reviewButton.className = buttonProps({ variant: 'primary' }).className;
  const sendButton = make('button', '回答を送信');
  sendButton.type = 'button';
  sendButton.className = buttonProps({ variant: 'primary' }).className;
  sendButton.hidden = true;
  const editButton = make('button', '編集に戻る');
  editButton.type = 'button';
  editButton.className = buttonProps({ variant: 'quiet' }).className;
  editButton.hidden = true;
  const declineButton = make('button', '回答を拒否');
  declineButton.type = 'button';
  declineButton.className = buttonProps({ variant: 'secondary' }).className;
  const cancelButton = make('button', 'キャンセル');
  cancelButton.type = 'button';
  cancelButton.className = buttonProps({ variant: 'secondary' }).className;
  const resetReview = () => {
    reviewValue = null;
    review.hidden = true;
    sendButton.hidden = true;
    editButton.hidden = true;
    reviewButton.hidden = false;
    status.textContent = '';
  };
  for (const field of form.fields) {
    const group = make('div');
    group.className = 'elicitation-field';
    const label = make('label');
    label.append(make('span', `${field.title}${field.required ? '（必須）' : '（任意）'}`));
    group.append(label);
    const sharedField = field.description
      ? fieldProps({ id: `elicitation-field-${++fieldSequence}`, description: true })
      : null;
    if (sharedField) {
      const description = make('p', field.description);
      Object.assign(description, sharedField.description);
      group.append(description);
    }
    const styleInput = (input) => {
      input.className = inputProps().className;
      if (sharedField) {
        input.id = sharedField.control.id;
        input.setAttribute('aria-describedby', sharedField.control['aria-describedby']);
        label.htmlFor = sharedField.label.htmlFor;
      }
    };
    let include = null;
    const inputs = make('fieldset');
    if (!field.required) {
      const includeLabel = make('label');
      include = make('input');
      include.type = 'checkbox';
      include.checked = present(field.default);
      includeLabel.append(include, make('span', 'この項目に回答する'));
      group.append(includeLabel);
      inputs.disabled = !include.checked;
      include.addEventListener('change', () => {
        inputs.disabled = !include.checked;
        resetReview();
      });
    }
    let reader;
    if (field.kind === 'array') {
      inputs.setAttribute('aria-label', visiblePermissionText(field.title || field.name));
      if (sharedField) inputs.setAttribute('aria-describedby', sharedField.description.id);
      const selected = [];
      for (const option of field.options) {
        const choiceLabel = make('label');
        const input = make('input');
        input.type = 'checkbox';
        input.checked = Array.isArray(field.default) && field.default.includes(option.value);
        choiceLabel.append(input, make('span', option.label));
        inputs.append(choiceLabel);
        selected.push({ input, value: option.value });
        input.addEventListener('change', resetReview);
      }
      reader = () => selected.filter(({ input }) => input.checked).map(({ value }) => value);
    } else if (field.kind === 'boolean' || field.options) {
      const input = make('select');
      styleInput(input);
      const choices =
        field.kind === 'boolean'
          ? [
              { value: true, label: 'はい' },
              { value: false, label: 'いいえ' }
            ]
          : field.options;
      const empty = make('option', '選択してください');
      empty.value = '';
      input.append(empty);
      choices.forEach((choice, index) => {
        const option = make('option', choice.label);
        option.value = String(index + 1);
        input.append(option);
      });
      const defaultIndex = choices.findIndex((choice) => choice.value === field.default);
      input.value = defaultIndex < 0 ? '' : String(defaultIndex + 1);
      input.addEventListener('change', resetReview);
      label.append(input);
      reader = () => {
        const index = Number(input.value) - 1;
        if (!input.value || !Number.isInteger(index) || !choices[index]) invalid();
        return choices[index].value;
      };
    } else {
      const input = make(field.kind === 'string' ? 'textarea' : 'input');
      styleInput(input);
      if (field.kind !== 'string') {
        input.type = 'text';
        input.inputMode = 'decimal';
        input.maxLength = 128;
      } else input.maxLength = MAX_TEXT;
      input.placeholder =
        {
          date: 'YYYY-MM-DD',
          'date-time': 'YYYY-MM-DDTHH:MM:SS+09:00',
          email: 'name@example.com',
          uri: 'https://example.com'
        }[field.format] ?? '';
      input.value = present(field.default) ? String(field.default) : '';
      input.addEventListener('input', resetReview);
      input.addEventListener('compositionstart', () => {
        composing.add(input);
        resetReview();
      });
      input.addEventListener('compositionend', () => {
        composing.delete(input);
        resetReview();
      });
      label.append(input);
      reader = () => {
        if (field.kind === 'string') return input.value;
        const value = input.value.trim();
        if (!/^[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?$/.test(value)) invalid();
        return Number(value);
      };
    }
    // Keep the input inside its label, and disable optional fields together.
    if (field.kind !== 'array') inputs.append(label);
    group.append(inputs);
    controls.append(group);
    readers.set(field.name, () => ({ included: field.required || include.checked, read: reader }));
  }
  const actions = make('div');
  actions.className = 'elicitation-actions';
  actions.append(reviewButton, sendButton, editButton, declineButton, cancelButton);
  controls.append(review, status, actions);
  const submit = async (action, button, content) => {
    if (!available || busy) return;
    const restoreFocus = document.activeElement === button;
    busy = true;
    controls.disabled = true;
    if (restoreFocus) onFocusHandoff?.(button);
    status.textContent = '回答を送信中です。';
    try {
      await onAnswer(action, content);
      status.textContent = '回答を送信しました。状態の更新を待っています。';
    } catch (error) {
      if (request.followUp === true && error?.status === 409 && error.details?.kind === 'branch_changed') {
        busy = false;
        controls.disabled = !available;
        status.textContent =
          '作業ブランチが変わったため、回答は送信されていません。元のブランチに戻して再試行するか、質問をキャンセルしてください。';
      } else {
        status.textContent = '回答結果を確認できません。自動再送せず、会話の状態を確認してください。';
      }
    }
  };
  reviewButton.addEventListener('click', () => {
    if (!available || busy) return;
    if (composing.size) {
      status.textContent = '文字の変換を確定してから内容を確認してください。';
      return;
    }
    try {
      const values = new Map();
      for (const [name, makeReader] of readers) {
        const { included, read } = makeReader();
        if (included) values.set(name, read());
      }
      reviewValue = validateFormValues(form, values);
      const restoreFocus = document.activeElement === reviewButton;
      review.textContent = visiblePermissionText(JSON.stringify(reviewValue, null, 2));
      review.hidden = false;
      reviewButton.hidden = true;
      sendButton.hidden = false;
      editButton.hidden = false;
      status.textContent = '内容を確認してから送信してください。';
      if (restoreFocus) onFocusHandoff?.(reviewButton, sendButton);
    } catch {
      status.textContent = '必須項目と入力内容を確認してください。';
    }
  });
  editButton.addEventListener('click', () => {
    const restoreFocus = document.activeElement === editButton;
    resetReview();
    if (restoreFocus) onFocusHandoff?.(editButton, reviewButton);
  });
  sendButton.addEventListener('click', () => {
    if (reviewValue !== null && !composing.size) void submit('accept', sendButton, reviewValue);
  });
  declineButton.addEventListener('click', () => {
    void submit('decline', declineButton);
  });
  cancelButton.addEventListener('click', () => {
    void submit('cancel', cancelButton);
  });
  return {
    node: card,
    setAvailable(value) {
      available = value === true;
      controls.disabled = !available || busy;
    }
  };
}

export function validateElicitations(requests, active) {
  if (!Array.isArray(requests) || requests.length > 8) invalid();
  const ids = new Set();
  return requests.map((request) => {
    if (
      !isObject(request) ||
      typeof request.id !== 'string' ||
      !request.id ||
      request.id.length > 128 ||
      ids.has(request.id) ||
      !Number.isSafeInteger(request.rowId) ||
      request.rowId <= 0 ||
      request.rowId !== active?.rowId ||
      typeof request.agentProfileId !== 'string' ||
      !request.agentProfileId ||
      request.agentProfileId !== active?.agentProfileId ||
      typeof request.sessionId !== 'string' ||
      !request.sessionId ||
      request.sessionId !== active?.sessionId ||
      typeof request.epoch !== 'string' ||
      !request.epoch ||
      request.epoch !== active?.epoch ||
      typeof request.message !== 'string' ||
      !request.message ||
      bytes(request.message) > MAX_TEXT ||
      (present(request.toolCallId) &&
        (typeof request.toolCallId !== 'string' || !request.toolCallId || bytes(request.toolCallId) > 1024))
    )
      invalid();
    describeForm(request.schema);
    ids.add(request.id);
    return { request, target: { sessionId: request.sessionId, epoch: request.epoch } };
  });
}

/** Setup requests belong to an in-flight operation, not to a conversation. */
export function validateSetupElicitations(requests, context) {
  if (!Array.isArray(requests) || requests.length > 8) invalid();
  const ids = new Set();
  for (const request of requests) {
    if (
      !isObject(request) ||
      typeof request.id !== 'string' ||
      !/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(request.id) ||
      ids.has(request.id) ||
      typeof request.agent !== 'string' ||
      !request.agent ||
      bytes(request.agent) > 512 ||
      !['初期化', '会話開始', '既存会話の検索'].includes(request.operation) ||
      typeof request.workspace !== 'string' ||
      !request.workspace ||
      bytes(request.workspace) > MAX_TEXT ||
      typeof request.message !== 'string' ||
      !request.message ||
      bytes(request.message) > MAX_TEXT
    )
      invalid();
    if (
      context &&
      (request.operation === '既存会話の検索'
        ? context.phase !== 'listing' || !context.active || request.workspace !== context.active.cwd
        : context.phase !== 'loading' || context.active)
    )
      invalid();
    describeForm(request.schema);
    ids.add(request.id);
  }
  return requests;
}

/** Present setup questions above any session-start dialog and never reuse stale answers. */
export function createSetupElicitationManager({ document, dialog, container, answer }) {
  if (!dialog || !container || typeof answer !== 'function') invalid();
  const entries = new Map();
  let available = false;
  dialog.addEventListener('cancel', (event) => event.preventDefault());
  const clear = () => {
    available = false;
    for (const entry of entries.values()) entry.card.node.remove();
    entries.clear();
    closeDialog(dialog);
  };
  return {
    clear,
    update({ requests, online, bootId, phase, active }) {
      let eligible;
      try {
        eligible = validateSetupElicitations(requests ?? [], { phase, active });
      } catch (error) {
        clear();
        throw error;
      }
      if (online !== true || !eligible.length) {
        clear();
        return;
      }
      if (typeof bootId !== 'string' || !bootId) {
        clear();
        invalid();
      }
      available = true;
      const next = new Map(
        eligible.map((request) => [
          request.id,
          {
            request,
            signature: JSON.stringify([request, bootId])
          }
        ])
      );
      for (const [id, entry] of entries) {
        if (next.get(id)?.signature !== entry.signature) {
          entry.card.node.remove();
          entries.delete(id);
        }
      }
      for (const { request, signature } of next.values()) {
        if (entries.has(request.id)) continue;
        const card = createFormCard(
          document,
          {
            agent: request.agent,
            scope: `操作: ${request.operation} / 作業場所: ${JSON.stringify(request.workspace)}`,
            message: request.message,
            schema: request.schema
          },
          async (action, content) => {
            if (!available || entries.get(request.id)?.signature !== signature)
              throw new Error('question is no longer active');
            await answer({ id: request.id, action, ...(content === undefined ? {} : { content }) });
          }
        );
        container.append(card.node);
        entries.set(request.id, { card, signature });
      }
      for (const entry of entries.values()) entry.card.setAvailable(true);
      openDialog(dialog);
    }
  };
}

/** Preserve drafts across state refreshes, but reject stale callbacks. */
export function createElicitationManager({ document, container, answer, onFocusHandoff }) {
  if (!container || typeof answer !== 'function') invalid();
  const entries = new Map();
  let available = false;
  const clear = () => {
    for (const entry of entries.values()) entry.card.node.remove();
    entries.clear();
    container.hidden = true;
  };
  return {
    clear,
    update({ requests, active, agent, online }) {
      let eligible;
      try {
        eligible = validateElicitations(requests ?? [], active);
      } catch (error) {
        clear();
        throw error;
      }
      available = online === true;
      const agentName =
        typeof agent?.name === 'string' && agent.name.length <= 256 && agent.name
          ? `${agent.name} / ${active?.agentProfileId}`
          : active?.agentProfileId;
      const next = new Map(
        eligible.map(({ request, target }) => [
          request.id,
          {
            request,
            target,
            signature: JSON.stringify([request, target, active?.cwd, agentName])
          }
        ])
      );
      for (const [id, entry] of entries) {
        if (next.get(id)?.signature !== entry.signature) {
          entry.card.node.remove();
          entries.delete(id);
        }
      }
      for (const { request, target, signature } of next.values()) {
        if (entries.has(request.id)) continue;
        const scope =
          `会話: ${request.sessionId} / 作業場所: ${active?.cwd ?? ''}` +
          (request.toolCallId ? ` / ツール: ${request.toolCallId}` : '') +
          (request.followUp === true ? ' / 回答は次のメッセージとして送信され、会話履歴に残ります。' : '');
        const card = createFormCard(
          document,
          { agent: agentName, scope, message: request.message, schema: request.schema, followUp: request.followUp },
          async (action, content) => {
            if (!available || entries.get(request.id)?.signature !== signature)
              throw new Error('question is no longer active');
            await answer({ target, id: request.id, action, ...(content === undefined ? {} : { content }) });
          },
          onFocusHandoff
        );
        container.append(card.node);
        entries.set(request.id, { card, signature });
      }
      for (const entry of entries.values()) entry.card.setAvailable(available);
      container.hidden = entries.size === 0;
    }
  };
}
