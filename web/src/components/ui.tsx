// Small UI primitives. Every interactive element is a native button/input with a >= 44 px
// target (see styles.css), visible focus and the matching ARIA role.
import type { ComponentChildren, JSX } from "preact";
import { useEffect, useId, useRef, useState } from "preact/hooks";
import { Icon } from "./icons.tsx";
import { cx, type Tone } from "../util.ts";

export function Card(
  props: {
    class?: string;
    children: ComponentChildren;
    title?: ComponentChildren;
    actions?: ComponentChildren;
    pad?: boolean;
    labelId?: string;
  },
) {
  return (
    <section class={cx("card", props.class)} aria-labelledby={props.title ? props.labelId : undefined}>
      {(props.title || props.actions) && (
        <header class="card-head">
          <h2 class="card-title" id={props.labelId}>{props.title}</h2>
          {props.actions && <div class="card-actions">{props.actions}</div>}
        </header>
      )}
      <div class={props.pad === false ? "" : "card-body"}>{props.children}</div>
    </section>
  );
}

export function Chip(props: { tone?: Tone; icon?: string; children: ComponentChildren; title?: string }) {
  return (
    <span class={cx("chip", `tone-${props.tone ?? "muted"}`)} title={props.title}>
      {props.icon && <Icon name={props.icon} size={14} />}
      <span>{props.children}</span>
    </span>
  );
}

/** On/off switch (role="switch"). `label` is the accessible name. */
export function Toggle(
  props: { on: boolean; onChange: (v: boolean) => void; label: string; disabled?: boolean; busy?: boolean },
) {
  return (
    <button
      type="button"
      role="switch"
      aria-checked={props.on}
      aria-label={props.label}
      aria-busy={props.busy || undefined}
      class="toggle"
      disabled={props.disabled || props.busy}
      onClick={() => props.onChange(!props.on)}
    >
      <span class="track" aria-hidden="true" />
      <span class="knob" aria-hidden="true" />
    </button>
  );
}

/** Single choice among options: radiogroup with roving focus and arrow keys. */
export function Segmented<T extends string>(
  props: {
    value: T;
    options: { value: T; label: string; hint?: string }[];
    onChange: (v: T) => void;
    label: string;
    disabled?: boolean;
  },
) {
  const refs = useRef<(HTMLButtonElement | null)[]>([]);
  const idx = Math.max(0, props.options.findIndex((o) => o.value === props.value));
  const move = (d: number) => {
    const n = props.options.length;
    const j = (idx + d + n) % n;
    const opt = props.options[j];
    if (!opt) return;
    props.onChange(opt.value);
    refs.current[j]?.focus();
  };
  const onKey = (e: KeyboardEvent) => {
    if (e.key === "ArrowRight" || e.key === "ArrowDown") {
      e.preventDefault();
      move(1);
    } else if (e.key === "ArrowLeft" || e.key === "ArrowUp") {
      e.preventDefault();
      move(-1);
    }
  };
  return (
    <div class="seg" role="radiogroup" aria-label={props.label}>
      {props.options.map((o, i) => (
        <button
          key={o.value}
          type="button"
          role="radio"
          ref={(el) => {
            refs.current[i] = el;
          }}
          aria-checked={o.value === props.value}
          tabIndex={o.value === props.value ? 0 : -1}
          onKeyDown={onKey}
          class="seg-btn"
          disabled={props.disabled}
          title={o.hint}
          onClick={() => props.onChange(o.value)}
        >
          {o.label}
        </button>
      ))}
    </div>
  );
}

export function Button(
  props: {
    onClick?: () => void;
    children: ComponentChildren;
    kind?: "primary" | "text" | "danger" | "plain";
    icon?: string;
    disabled?: boolean;
    busy?: boolean;
    title?: string;
  },
) {
  return (
    <button
      type="button"
      class={cx("btn", props.kind && props.kind !== "plain" && `btn-${props.kind}`)}
      disabled={props.disabled || props.busy}
      aria-busy={props.busy || undefined}
      onClick={props.onClick}
      title={props.title}
    >
      {props.busy ? <span class="spinner" aria-hidden="true" /> : props.icon && <Icon name={props.icon} size={18} />}
      <span>{props.children}</span>
    </button>
  );
}

export function IconButton(props: { icon: string; label: string; onClick: () => void; pressed?: boolean }) {
  return (
    <button
      type="button"
      class="iconbtn"
      aria-label={props.label}
      title={props.label}
      aria-pressed={props.pressed}
      onClick={props.onClick}
    >
      <Icon name={props.icon} size={20} />
    </button>
  );
}

export function ErrorBox({ error, onRetry }: { error: string; onRetry?: () => void }) {
  return (
    <div class="errorbox" role="alert">
      <Icon name="alert" size={18} />
      <span>{error}</span>
      {onRetry && <Button kind="text" icon="refresh" onClick={onRetry}>다시 시도</Button>}
    </div>
  );
}

export function Empty({ children, icon = "leaf" }: { children: ComponentChildren; icon?: string }) {
  return (
    <div class="empty">
      <Icon name={icon} size={28} />
      <div>{children}</div>
    </div>
  );
}

export function Stat(
  props: { label: ComponentChildren; value: ComponentChildren; sub?: ComponentChildren; tone?: Tone },
) {
  return (
    <div class="stat">
      <div class="stat-label">{props.label}</div>
      <div class={cx("stat-value", props.tone && `text-${props.tone}`)}>{props.value}</div>
      {props.sub && <div class="stat-sub">{props.sub}</div>}
    </div>
  );
}

/** Modal dialog (native <dialog>): focus is trapped, Escape cancels. */
export function Dialog(
  props: {
    open: boolean;
    title: string;
    children: ComponentChildren;
    actions: ComponentChildren;
    onCancel: () => void;
  },
) {
  const ref = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    const d = ref.current;
    if (!d) return;
    if (props.open && !d.open) {
      if (typeof d.showModal === "function") d.showModal();
      else d.setAttribute("open", "");
    } else if (!props.open && d.open) {
      if (typeof d.close === "function") d.close();
      else d.removeAttribute("open");
    }
  }, [props.open]);
  const titleId = useId();
  return (
    <dialog
      ref={ref}
      class="dialog"
      aria-labelledby={titleId}
      onCancel={(e: Event) => {
        e.preventDefault();
        props.onCancel();
      }}
    >
      {props.open && (
        <>
          <h2 id={titleId}>{props.title}</h2>
          <div class="dialog-body">{props.children}</div>
          <div class="dialog-actions">{props.actions}</div>
        </>
      )}
    </dialog>
  );
}

export function Confirm(
  props: {
    open: boolean;
    title: string;
    body: ComponentChildren;
    confirm: string;
    danger?: boolean;
    onConfirm: () => void;
    onCancel: () => void;
  },
) {
  return (
    <Dialog
      open={props.open}
      title={props.title}
      onCancel={props.onCancel}
      actions={
        <>
          <Button kind="text" onClick={props.onCancel}>취소</Button>
          <Button kind={props.danger ? "danger" : "primary"} onClick={props.onConfirm}>{props.confirm}</Button>
        </>
      }
    >
      {props.body}
    </Dialog>
  );
}

// ---- toasts (aria-live), a tiny module-level bus
type ToastMsg = { id: number; text: string; tone: Tone };
let listeners: ((m: ToastMsg[]) => void)[] = [];
let toasts: ToastMsg[] = [];
let nextId = 1;

export function toast(text: string, tone: Tone = "info") {
  const m = { id: nextId++, text, tone };
  toasts = [...toasts, m];
  listeners.forEach((l) => l(toasts));
  setTimeout(() => {
    toasts = toasts.filter((t) => t.id !== m.id);
    listeners.forEach((l) => l(toasts));
  }, 4200);
}

export function Toasts() {
  const [list, setList] = useState<ToastMsg[]>(toasts);
  useEffect(() => {
    listeners.push(setList);
    return () => {
      listeners = listeners.filter((l) => l !== setList);
    };
  }, []);
  return (
    <div class="toasts" role="status" aria-live="polite">
      {list.map((t) => <div key={t.id} class={cx("toast", `tone-${t.tone}`)}>{t.text}</div>)}
    </div>
  );
}

export function Field(
  props: {
    label: string;
    hint?: string;
    error?: string | null;
    warn?: string | null;
    children: ComponentChildren;
    id?: string;
  },
) {
  return (
    <div class="field">
      <label class="field-label" for={props.id}>{props.label}</label>
      {props.children}
      {props.error
        ? <span class="field-error" id={props.id ? `${props.id}-err` : undefined} role="alert">{props.error}</span>
        : props.warn
        ? <span class="field-warn">지금 저장된 값: {props.warn}</span>
        : props.hint && <span class="field-hint">{props.hint}</span>}
    </div>
  );
}

export function NumberInput(
  props: {
    id?: string;
    value: number | null;
    onChange: (v: number | null) => void;
    step?: number;
    min?: number;
    max?: number;
    suffix?: string;
    invalid?: boolean;
    width?: string;
    label?: string;
  },
): JSX.Element {
  const [text, setText] = useState(props.value == null || !Number.isFinite(props.value) ? "" : String(props.value));
  useEffect(() => {
    const cur = text === "" ? null : Number(text);
    if (cur !== props.value) setText(props.value == null || !Number.isFinite(props.value) ? "" : String(props.value));
    // only resync when the value changes from outside (keeps "20." while typing)
  }, [props.value]);
  return (
    <span class={cx("numinput", props.invalid && "invalid")} style={props.width ? { width: props.width } : undefined}>
      <input
        id={props.id}
        type="number"
        inputMode="decimal"
        aria-label={props.label}
        aria-invalid={props.invalid || undefined}
        aria-describedby={props.invalid && props.id ? `${props.id}-err` : undefined}
        value={text}
        step={props.step ?? 1}
        min={props.min}
        max={props.max}
        onInput={(e) => {
          const t = e.currentTarget.value;
          setText(t);
          if (t === "") {
            props.onChange(null);
          } else if (!isNaN(Number(t))) {
            props.onChange(Number(t));
          }
        }}
      />
      {props.suffix && <span class="suffix" aria-hidden="true">{props.suffix}</span>}
    </span>
  );
}
