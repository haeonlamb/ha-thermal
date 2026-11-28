// Theme: "auto" follows the system; a manual choice is remembered per viewer.
// The resolved theme is always written to <html data-theme>, which the CSS reads.
import { storageGet, storageSet } from "./util.ts";

export type ThemeChoice = "auto" | "light" | "dark";

const KEY = "thermal.theme";

function forcedFromUrl(): ThemeChoice | null {
  try {
    const f = new URLSearchParams(globalThis.location?.search ?? "").get("theme");
    return f === "light" || f === "dark" ? f : null;
  } catch (_e) {
    return null;
  }
}

export function initialChoice(): ThemeChoice {
  const forced = forcedFromUrl();
  if (forced) return forced;
  const saved = storageGet(KEY);
  return saved === "light" || saved === "dark" ? saved : "auto";
}

export function systemDark(): boolean {
  try {
    return globalThis.matchMedia?.("(prefers-color-scheme: dark)").matches ?? false;
  } catch (_e) {
    return false;
  }
}

export function resolve(choice: ThemeChoice): "light" | "dark" {
  if (choice === "auto") return systemDark() ? "dark" : "light";
  return choice;
}

export function apply(choice: ThemeChoice): "light" | "dark" {
  const t = resolve(choice);
  document.documentElement.setAttribute("data-theme", t);
  return t;
}

export function remember(choice: ThemeChoice) {
  if (forcedFromUrl()) return;
  storageSet(KEY, choice === "auto" ? null : choice);
}

/** Calls `cb` when the system preference changes; returns an unsubscribe function. */
export function onSystemChange(cb: () => void): () => void {
  let mq: MediaQueryList | null = null;
  try {
    mq = globalThis.matchMedia?.("(prefers-color-scheme: dark)") ?? null;
  } catch (_e) {
    mq = null;
  }
  mq?.addEventListener?.("change", cb);
  return () => mq?.removeEventListener?.("change", cb);
}
