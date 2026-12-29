export type ButtonVariant = "default" | "primary" | "secondary" | "quiet" | "destructive";
export type ButtonSize = "default" | "compact" | "large";
export type ButtonType = "button" | "submit" | "reset";
export interface ButtonOptions {
  variant?: ButtonVariant;
  size?: ButtonSize;
  type?: ButtonType;
  disabled?: boolean;
  className?: string;
}
export interface ButtonProps {
  className: string;
  type: ButtonType;
  disabled?: boolean;
}
export function buttonProps(options?: ButtonOptions): ButtonProps;
export function applyButton(button: HTMLButtonElement, options?: ButtonOptions): HTMLButtonElement;
export function createButton(document: Document, label: string, options?: ButtonOptions): HTMLButtonElement;

export interface FilterButtonOptions {
  pressed: boolean;
  size?: ButtonSize;
  disabled?: boolean;
  className?: string;
}
export interface FilterButtonProps extends ButtonProps {
  type: "button";
  "aria-pressed": boolean;
}
export function filterButtonProps(options: FilterButtonOptions): FilterButtonProps;

export type IconName = "close" | "check" | "plus" | "search" | "refresh" | "chevron-left" | "chevron-right" | "chevron-down" | "logout" | "trash" | "download";
export interface IconProps {
  className: string;
  viewBox: string;
  fill: "none";
  stroke: "currentColor";
  strokeWidth: number;
  strokeLinecap: "round";
  strokeLinejoin: "round";
  "aria-hidden": true;
  focusable: false;
}
export interface IconButtonOptions extends ButtonOptions {
  icon: IconName;
  label: string;
}
export function iconPaths(name: IconName): string[];
export function iconProps(): IconProps;
export function createIcon(document: Document, name: IconName): SVGSVGElement;
export function iconButtonProps(options: IconButtonOptions): ButtonProps & { "aria-label": string };
export function createIconButton(document: Document, options: IconButtonOptions): HTMLButtonElement;

export interface InputOptions {
  id?: string;
  required?: boolean;
  disabled?: boolean;
  invalid?: boolean;
  describedBy?: string;
  className?: string;
}
export interface InputProps {
  className: string;
  id?: string;
  required?: boolean;
  disabled?: boolean;
  "aria-invalid"?: boolean;
  "aria-describedby"?: string;
}
export type NativeInput = HTMLInputElement | HTMLTextAreaElement | HTMLSelectElement;
export interface FieldOptions extends InputOptions {
  id: string;
  description?: boolean;
  error?: boolean;
}
export interface FieldTextProps { id: string; className: string; }
export interface FieldProps {
  container: { className: string };
  label: { htmlFor: string; className: string };
  control: InputProps & { id: string };
  description?: FieldTextProps;
  error?: FieldTextProps;
}
export interface FieldElements {
  container: HTMLElement;
  label: HTMLLabelElement;
  control: NativeInput;
  description?: HTMLElement;
  error?: HTMLElement;
}
export function inputProps(options?: InputOptions): InputProps;
export function fieldProps(options: FieldOptions): FieldProps;
export function applyField(elements: FieldElements, options: FieldOptions): FieldProps;

export type StatusTone = "neutral" | "success" | "warning" | "error";
export interface BadgeOptions { tone?: StatusTone; className?: string; }
export interface StatusOptions extends BadgeOptions { urgency?: "polite" | "assertive" | "off"; }
export interface StatusProps {
  className: string;
  role?: "status" | "alert";
  "aria-atomic"?: true;
}
export function badgeProps(options?: BadgeOptions): { className: string };
export function statusProps(options?: StatusOptions): StatusProps;
export function applyStatus(element: HTMLElement, options?: StatusOptions): HTMLElement;

export type SpinnerOptions = { className?: string } & (
  { label: string; decorative?: never } | { decorative: true; label?: never }
);
export type SpinnerProps = { className: string } & (
  { role: "progressbar"; "aria-label": string; "aria-hidden"?: never }
  | { "aria-hidden": true; role?: never; "aria-label"?: never }
);
export function spinnerProps(options: SpinnerOptions): SpinnerProps;
export function applySpinner(element: HTMLSpanElement, options: SpinnerOptions): HTMLSpanElement;

export type DialogOptions = { className?: string; describedBy?: string } & (
  { labelledBy: string; label?: never } | { label: string; labelledBy?: never }
);
export interface DialogProps {
  className: string;
  "aria-label"?: string;
  "aria-labelledby"?: string;
  "aria-describedby"?: string;
}
export interface OpenDialogOptions {
  trigger?: HTMLElement | null;
  initialFocus?: HTMLElement;
}
export function dialogProps(options: DialogOptions): DialogProps;
export function openDialog(dialog: HTMLDialogElement, options?: OpenDialogOptions): boolean;
export function closeDialog(dialog: HTMLDialogElement, returnValue?: string): boolean;
