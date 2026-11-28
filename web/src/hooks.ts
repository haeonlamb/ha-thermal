import { useCallback, useEffect, useRef, useState } from "preact/hooks";

export interface Loadable<T> {
  /** data for the current deps only (null while the first response for them is pending) */
  data: T | null;
  error: string | null;
  /** a request for the current deps is in flight */
  loading: boolean;
  reload: () => void;
  set: (v: T) => void;
}

interface Slot<T> {
  key: string;
  data: T | null;
  error: string | null;
  loading: boolean;
}

/**
 * Fetch on mount and whenever `deps` change; optional polling interval (ms).
 *
 * Results are stored together with the deps they were requested for, so a view never shows the
 * previous room's (or filter's) data under the new title while the next response is pending.
 */
export function useLoad<T>(fn: () => Promise<T>, deps: unknown[] = [], pollMs?: number): Loadable<T> {
  const key = JSON.stringify(deps);
  const [slot, setSlot] = useState<Slot<T>>({ key, data: null, error: null, loading: true });
  const seq = useRef(0);
  const fnRef = useRef(fn);
  fnRef.current = fn;
  const keyRef = useRef(key);
  keyRef.current = key;

  const reload = useCallback(() => {
    const my = ++seq.current;
    const k = keyRef.current;
    setSlot((s) => (s.key === k ? { ...s, loading: true } : { key: k, data: null, error: null, loading: true }));
    fnRef.current().then(
      (v) => {
        if (my === seq.current) setSlot({ key: k, data: v, error: null, loading: false });
      },
      (e: unknown) => {
        if (my !== seq.current) return;
        const error = e instanceof Error ? e.message : String(e);
        // keep the last good data for the same deps (shown with the error); never another key's
        setSlot((s) => ({ key: k, data: s.key === k ? s.data : null, error, loading: false }));
      },
    );
  }, []);

  useEffect(() => {
    reload();
    if (!pollMs) return;
    const id = setInterval(() => {
      if (typeof document !== "undefined" && document.visibilityState === "hidden") return;
      reload();
    }, pollMs);
    return () => clearInterval(id);
  }, [key, pollMs]);

  const current = slot.key === key;
  const set = useCallback((v: T) => setSlot({ key: keyRef.current, data: v, error: null, loading: false }), []);
  return {
    data: current ? slot.data : null,
    error: current ? slot.error : null,
    loading: !current || slot.loading,
    reload,
    set,
  };
}

/** Re-render every `ms` (for "n분 전" texts that age without new data). */
export function useTick(ms: number): number {
  const [t, setT] = useState(() => Date.now());
  useEffect(() => {
    const id = setInterval(() => setT(Date.now()), ms);
    return () => clearInterval(id);
  }, [ms]);
  return t;
}

/** Element width tracker for responsive charts. */
export function useWidth<E extends HTMLElement>(): [preact.RefObject<E>, number] {
  const ref = useRef<E>(null);
  const [w, setW] = useState(0);
  useEffect(() => {
    const el = ref.current;
    if (!el) return;
    const update = () => setW(Math.floor(el.getBoundingClientRect().width));
    update();
    if (typeof ResizeObserver !== "undefined") {
      const ro = new ResizeObserver(update);
      ro.observe(el);
      return () => ro.disconnect();
    }
    globalThis.addEventListener("resize", update);
    return () => globalThis.removeEventListener("resize", update);
  }, []);
  return [ref, w];
}
