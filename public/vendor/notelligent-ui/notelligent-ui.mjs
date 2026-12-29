/** Native-control properties shared by rendered HTML and React. No DOM is needed until applying or creating elements. */
const variants = ["default", "primary", "secondary", "quiet", "destructive"];
const sizes = ["default", "compact", "large"];
const buttonTypes = ["button", "submit", "reset"];
const tones = ["neutral", "success", "warning", "error"];
const urgencies = ["polite", "assertive", "off"];

function choice(value, allowed, label) {
  if (!allowed.includes(value)) throw new TypeError(`Invalid ${label}`);
  return value;
}

function text(value, label) {
  if (typeof value !== "string" || !value.trim()) throw new TypeError(`${label} is required`);
  return value.trim();
}

function identifier(value, label) {
  const id = text(value, label);
  if (id !== value || /\s/.test(id)) throw new TypeError(`Invalid ${label}`);
  return id;
}

function booleanOption(value, label) {
  if (value !== undefined && typeof value !== "boolean") throw new TypeError(`Invalid ${label}`);
  return value;
}

function classes(...values) {
  return [...new Set(values.filter(Boolean).flatMap(value => value.trim().split(/\s+/)))].join(" ");
}

function ariaIds(...values) {
  return classes(...values) || undefined;
}

const buttonClasses = ["nui-button", "nui-button--icon", ...variants.map(value => `nui-button--${value}`), ...sizes.map(value => `nui-button--${value}`)];
const statusClasses = ["nui-status", "nui-badge", ...tones.map(value => `nui-tone--${value}`)];

export function buttonProps(options = {}) {
  const variant = choice(options.variant ?? "default", variants, "button variant");
  const size = choice(options.size ?? "default", sizes, "button size");
  const type = choice(options.type ?? "button", buttonTypes, "button type");
  const disabled = booleanOption(options.disabled, "disabled state");
  return {
    className: classes("nui-button", variant !== "default" && `nui-button--${variant}`, size !== "default" && `nui-button--${size}`, options.className),
    type,
    ...(disabled === undefined ? {} : { disabled }),
  };
}

export function filterButtonProps(options) {
  const pressed = booleanOption(options?.pressed, "filter pressed state");
  if (pressed === undefined) throw new TypeError("Filter pressed state is required");
  return { ...buttonProps({ size: options.size, disabled: options.disabled, className: classes("nui-filter-button", options.className) }), "aria-pressed": pressed };
}

function addClasses(element, value, managed = []) {
  element.classList.remove(...managed);
  element.classList.add(...value.split(" ").filter(Boolean));
}

function setOptionalAttribute(element, name, value) {
  if (value === undefined) element.removeAttribute(name);
  else element.setAttribute(name, String(value));
}

export function applyButton(button, options = {}) {
  if (button.localName !== "button") throw new TypeError("Expected a native button");
  const props = buttonProps({ ...options, type: options.type ?? button.type, disabled: options.disabled ?? button.disabled });
  addClasses(button, props.className, buttonClasses);
  button.type = props.type;
  button.disabled = props.disabled;
  return button;
}

export function createButton(document, label, options = {}) {
  const button = document.createElement("button");
  button.textContent = text(label, "Button label");
  return applyButton(button, { ...options, type: options.type ?? "button" });
}

const paths = Object.freeze({
  close: ["M6 6l12 12M18 6L6 18"],
  check: ["m5 12 4 4L19 6"],
  plus: ["M12 5v14M5 12h14"],
  search: ["M10 17a7 7 0 1 0 0-14 7 7 0 0 0 0 14Z", "m15 15 5 5"],
  refresh: ["M20 11a8 8 0 1 0-2.2 5.5", "M20 5v6h-6"],
  "chevron-left": ["m15 6-6 6 6 6"],
  "chevron-right": ["m9 6 6 6-6 6"],
  "chevron-down": ["m6 9 6 6 6-6"],
  logout: ["M12 4H5v16h7", "M10 12h12", "m18 8 4 4-4 4"],
  trash: ["M4 6h16M9 6V3h6v3", "m6 6 1.5 15h9L18 6", "M10 10v7m4-7v7"],
  download: ["M12 3v12", "m7 10 5 5 5-5", "M4 16v5h16v-5"],
});

export function iconPaths(name) {
  if (typeof name !== "string" || !Object.hasOwn(paths, name)) throw new TypeError("Unknown icon name");
  return [...paths[name]];
}

export function iconProps() {
  return { className: "nui-icon", viewBox: "0 0 24 24", fill: "none", stroke: "currentColor", strokeWidth: 2,
    strokeLinecap: "round", strokeLinejoin: "round", "aria-hidden": true, focusable: false };
}

export function createIcon(document, name) {
  const attributes = iconProps();
  const icon = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  for (const [key, value] of Object.entries(attributes)) {
    const attribute = key === "className" ? "class" : key.startsWith("stroke") ? key.replace(/[A-Z]/g, letter => `-${letter.toLowerCase()}`) : key;
    icon.setAttribute(attribute, String(value));
  }
  for (const data of iconPaths(name)) {
    const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
    path.setAttribute("d", data);
    icon.append(path);
  }
  return icon;
}

export function iconButtonProps(options) {
  iconPaths(options.icon);
  return { ...buttonProps({ ...options, className: classes("nui-button--icon", options.className) }), "aria-label": text(options.label, "Icon button label") };
}

export function createIconButton(document, options) {
  const props = iconButtonProps(options);
  const button = document.createElement("button");
  button.className = props.className;
  button.type = props.type;
  button.disabled = props.disabled ?? false;
  button.setAttribute("aria-label", props["aria-label"]);
  button.append(createIcon(document, options.icon));
  return button;
}

export function inputProps(options = {}) {
  const required = booleanOption(options.required, "required state");
  const disabled = booleanOption(options.disabled, "disabled state");
  const invalid = booleanOption(options.invalid, "invalid state");
  return {
    className: classes("nui-input", options.className),
    ...(options.id === undefined ? {} : { id: identifier(options.id, "Control ID") }),
    ...(required === undefined ? {} : { required }),
    ...(disabled === undefined ? {} : { disabled }),
    ...(invalid === undefined ? {} : { "aria-invalid": invalid }),
    ...(ariaIds(options.describedBy) ? { "aria-describedby": ariaIds(options.describedBy) } : {}),
  };
}

export function fieldProps(options) {
  const id = identifier(options.id, "Control ID");
  const description = booleanOption(options.description, "description state") ? { id: `${id}-description`, className: "nui-field__description" } : undefined;
  const error = booleanOption(options.error, "error state") ? { id: `${id}-error`, className: "nui-field__error" } : undefined;
  return {
    container: { className: "nui-field" },
    label: { htmlFor: id, className: "nui-field__label" },
    control: inputProps({ ...options, id, invalid: error ? true : options.invalid, describedBy: ariaIds(options.describedBy, description?.id, error?.id) }),
    description,
    error,
  };
}

export function applyField(elements, options) {
  const props = fieldProps(options);
  if (elements.label.localName !== "label" || !["input", "textarea", "select"].includes(elements.control.localName)) {
    throw new TypeError("Expected a native label and control");
  }
  if ((props.description && !elements.description) || (props.error && !elements.error)) throw new TypeError("Missing field description or error element");
  if (elements.control.localName === "input" && ["button", "checkbox", "color", "file", "hidden", "image", "radio", "range", "reset", "submit"].includes(elements.control.type)) {
    throw new TypeError("Use the native style for specialized inputs");
  }
  addClasses(elements.container, props.container.className);
  addClasses(elements.label, props.label.className);
  elements.label.htmlFor = props.label.htmlFor;
  const control = elements.control;
  control.id = props.control.id;
  addClasses(control, props.control.className);
  if (props.control.required !== undefined) control.required = props.control.required;
  if (props.control.disabled !== undefined) control.disabled = props.control.disabled;
  setOptionalAttribute(control, "aria-invalid", props.control["aria-invalid"]);
  setOptionalAttribute(control, "aria-describedby", props.control["aria-describedby"]);
  for (const name of ["description", "error"]) {
    if (!props[name]) continue;
    elements[name].id = props[name].id;
    addClasses(elements[name], props[name].className);
  }
  return props;
}

export function statusProps(options = {}) {
  const tone = choice(options.tone ?? "neutral", tones, "status tone");
  const urgency = choice(options.urgency ?? "polite", urgencies, "status urgency");
  return {
    className: classes("nui-status", tone !== "neutral" && `nui-tone--${tone}`, options.className),
    ...(urgency === "off" ? {} : { role: urgency === "assertive" ? "alert" : "status", "aria-atomic": true }),
  };
}

export function applyStatus(element, options = {}) {
  const props = statusProps(options);
  addClasses(element, props.className, statusClasses);
  setOptionalAttribute(element, "role", props.role);
  setOptionalAttribute(element, "aria-atomic", props["aria-atomic"]);
  return element;
}

export function spinnerProps(options) {
  const className = classes("nui-spinner", options?.className);
  if (options?.decorative === true && options.label === undefined) {
    return { className, "aria-hidden": true };
  }
  if (options?.decorative !== undefined) throw new TypeError("Choose a spinner label or decorative spinner");
  return { className, role: "progressbar", "aria-label": text(options?.label, "Spinner label") };
}

export function applySpinner(element, options) {
  if (element.localName !== "span") throw new TypeError("Expected a spinner span");
  const props = spinnerProps(options);
  addClasses(element, props.className);
  setOptionalAttribute(element, "role", props.role);
  setOptionalAttribute(element, "aria-label", props["aria-label"]);
  setOptionalAttribute(element, "aria-hidden", props["aria-hidden"]);
  return element;
}

export function badgeProps(options = {}) {
  const tone = choice(options.tone ?? "neutral", tones, "badge tone");
  return { className: classes("nui-badge", tone !== "neutral" && `nui-tone--${tone}`, options.className) };
}

export function dialogProps(options) {
  if (options.label !== undefined && options.labelledBy !== undefined) throw new TypeError("Choose a dialog label or label ID");
  const label = options.labelledBy !== undefined ? { "aria-labelledby": identifier(options.labelledBy, "Dialog label ID") } : { "aria-label": text(options.label, "Dialog label") };
  return { className: classes("nui-dialog", options.className), ...label,
    ...(ariaIds(options.describedBy) ? { "aria-describedby": ariaIds(options.describedBy) } : {}) };
}

const dialogReturns = new WeakMap();

function canFocus(element, document) {
  return element?.ownerDocument === document && element.isConnected && typeof element.focus === "function"
    && !element.matches(":disabled") && !element.closest("[hidden], [inert]") && element.getClientRects().length > 0
    && !["hidden", "collapse"].includes(document.defaultView.getComputedStyle(element).visibility);
}

function requireDialog(dialog) {
  if (dialog.localName !== "dialog" || typeof dialog.showModal !== "function") throw new TypeError("Expected a native dialog");
}

export function openDialog(dialog, options = {}) {
  requireDialog(dialog);
  if (dialog.open) return false;
  const document = dialog.ownerDocument;
  const before = document.activeElement;
  const trigger = options.trigger === undefined ? before : options.trigger;
  const old = dialogReturns.get(dialog);
  if (old) dialog.removeEventListener("close", old);
  const onClose = () => {
    if (dialog.open || dialogReturns.get(dialog) !== onClose) return;
    dialog.removeEventListener("close", onClose);
    dialogReturns.delete(dialog);
    const focused = document.activeElement;
    if ((focused === document.body || focused === document.documentElement || focused === before || focused === trigger || dialog.contains(focused)) && canFocus(trigger, document)) {
      trigger.focus({ preventScroll: true });
    }
  };
  dialogReturns.set(dialog, onClose);
  dialog.addEventListener("close", onClose);
  const previousValue = dialog.returnValue;
  try {
    dialog.returnValue = "";
    dialog.showModal();
  } catch (error) {
    dialog.returnValue = previousValue;
    dialog.removeEventListener("close", onClose);
    if (old) {
      dialogReturns.set(dialog, old);
      dialog.addEventListener("close", old);
    } else dialogReturns.delete(dialog);
    throw error;
  }
  if (options.initialFocus && dialog.contains(options.initialFocus) && canFocus(options.initialFocus, document)) {
    options.initialFocus.focus({ preventScroll: true });
  }
  return true;
}

export function closeDialog(dialog, returnValue) {
  requireDialog(dialog);
  if (!dialog.open) return false;
  if (returnValue === undefined) dialog.close();
  else dialog.close(returnValue);
  return true;
}
