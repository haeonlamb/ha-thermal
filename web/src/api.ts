// Fetch helpers. All URLs are RELATIVE (served under the HA ingress prefix).
import type { AppState, Learning, LogEntry, Model, Settings, Timeline } from "./types.ts";

export class ApiError extends Error {
  status: number;
  constructor(status: number, message: string) {
    super(message);
    this.status = status;
  }
}

// Client clock minus server clock (s), from the HTTP Date header of the latest response. Server
// timestamps (`state.now`, ...) are compared with `serverNow()`, so a phone whose clock is off
// does not make fresh data look old (or old data look fresh).
let skewS = 0;

/** The server's current time (unix seconds), estimated from the latest response. */
export function serverNow(): number {
  return Date.now() / 1000 - skewS;
}

function noteServerClock(res: Response) {
  const t = Date.parse(res.headers.get("Date") ?? "");
  if (Number.isFinite(t)) skewS = (Date.now() - t) / 1000;
}

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  let res: Response;
  try {
    res = await fetch(path, {
      ...init,
      headers: {
        "Accept": "application/json",
        ...(init?.body ? { "Content-Type": "application/json" } : {}),
        ...(init?.headers ?? {}),
      },
      cache: "no-store",
    });
  } catch (_e) {
    throw new ApiError(0, "서비스에 연결할 수 없어요");
  }
  noteServerClock(res);
  const text = await res.text();
  let body: unknown = null;
  try {
    body = text ? JSON.parse(text) : null;
  } catch (_e) {
    body = null;
  }
  if (!res.ok) {
    const msg = (body && typeof body === "object" && "error" in body)
      ? String((body as { error: unknown }).error)
      : `HTTP ${res.status}`;
    throw new ApiError(res.status, msg);
  }
  return body as T;
}

const post = <T>(path: string, body: unknown) => request<T>(path, { method: "POST", body: JSON.stringify(body) });

export const api = {
  state: () => request<AppState>("api/state"),
  timeline: (room: string, hours = 48, ahead = 12) =>
    request<Timeline>(`api/timeline?room=${encodeURIComponent(room)}&hours=${hours}&ahead=${ahead}`),
  learning: () => request<Learning>("api/learning"),
  model: () => request<Model>("api/model"),
  settings: () => request<Settings>("api/settings"),
  saveSettings: (s: unknown) => post<Settings>("api/settings", s),
  log: (limit = 300, kind?: string, room?: string) => {
    const q = new URLSearchParams({ limit: String(limit) });
    if (kind) q.set("kind", kind);
    if (room) q.set("room", room);
    return request<LogEntry[]>(`api/log?${q.toString()}`);
  },
  killSwitch: (on: boolean) => post<AppState>("api/kill_switch", { on }),
  roomHeating: (id: string, on: boolean) => post<AppState>(`api/room/${encodeURIComponent(id)}/heating`, { on }),
  roomCooling: (id: string, mode: string) => post<AppState>(`api/room/${encodeURIComponent(id)}/cooling`, { mode }),
  safetyReset: () => post<AppState>("api/safety_reset", {}),
  refit: () => post<AppState>("api/refit", {}),
  rollback: (id: string) => post<AppState>("api/rollback", { id }),
};
