// Mock API for `deno task dev` / `deno task preview`: serves the fixtures in this folder at the
// same relative paths and shapes as the service. Timestamps are shifted by whole days (the scene
// keeps its clock time); timelines are generated; POST api/settings is validated like the service.
//
// The scene clock runs from the fixture's `now` at real speed: `api/state` reports it as `now` and
// every response carries it as the HTTP Date header, as the service does, so the panel sees fresh
// data. THERMAL_MOCK_STALE=<seconds> makes `api/state` report a snapshot that old (stale banner).
import { readFileSync } from "node:fs";
import type { IncomingMessage, ServerResponse } from "node:http";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import type { AppState, Band, CommandMark, Learning, LogEntry, Model, Settings, Timeline } from "../src/types.ts";

const DIR = dirname(fileURLToPath(import.meta.url));
const TS_KEYS = new Set([
  "ts",
  "now",
  "from",
  "to",
  "since",
  "hold_until",
  "last",
  "next",
  "last_refit",
  "next_refit",
  "fitted",
  "last_bus_ts",
]);

/** Shift every timestamp field by `d` seconds (fixtures are plain JSON). Keys such as `to` also
 *  name temperatures (`next_change.to`), so only values that look like unix seconds move. */
function shift(v: unknown, d: number): unknown {
  if (Array.isArray(v)) return v.map((x) => shift(x, d));
  if (v && typeof v === "object") {
    const o: Record<string, unknown> = {};
    for (const [k, x] of Object.entries(v)) {
      o[k] = TS_KEYS.has(k) && typeof x === "number" && x > 1e9 ? x + d : shift(x, d);
    }
    return o;
  }
  return v;
}

function load<T>(name: string, delta: number): T {
  return shift(JSON.parse(readFileSync(join(DIR, name), "utf8")), delta) as T;
}

const FIX_NOW = (JSON.parse(readFileSync(join(DIR, "state.json"), "utf8")) as AppState).now;
const DELTA = Math.round((Date.now() / 1000 - FIX_NOW) / 86400) * 86400;
const NOW = FIX_NOW + DELTA;

const STARTED = Date.now() / 1000;
const sceneNow = () => NOW + (Date.now() / 1000 - STARTED);
const STALE_S = Number(Deno.env.get("THERMAL_MOCK_STALE") ?? 0) || 0;

const db = {
  state: load<AppState>("state.json", DELTA),
  learning: load<Learning>("learning.json", DELTA),
  model: load<Model>("model.json", DELTA),
  settings: load<Settings>("settings.json", DELTA),
  log: load<LogEntry[]>("log.json", DELTA),
};

// ---------------------------------------------------------------- timeline generator
function rng(seed: number): () => number {
  let s = seed >>> 0;
  return () => {
    s = (s * 1664525 + 1013904223) >>> 0;
    return s / 4294967296;
  };
}

const KST = 9 * 3600;
const hourOf = (ts: number) => ((((ts + KST) % 86400) + 86400) % 86400) / 3600;

interface RoomSpec {
  base: number;
  sleep: [number, number] | null;
  sp: number;
  deep: number;
  fine: number | null;
  hold?: [number, number];
  away?: boolean;
}

const LIVING: RoomSpec = { base: 22.2, sleep: null, sp: 20, deep: 20, fine: 0.4 };
const SPEC: Record<string, RoomSpec> = {
  living: LIVING,
  bedroom: { base: 21.0, sleep: [23.6, 6.7], sp: 20, deep: 19, fine: 2.9 },
  kids_room: { base: 20.4, sleep: [22.2, 7.05], sp: 20, deep: 20, fine: null, hold: [NOW - 50 * 60, NOW + 4800] },
  study: { base: 23.5, sleep: null, sp: 10, deep: 10, fine: null, away: true },
};

function timeline(room: string, hours: number, ahead: number): Timeline {
  const spec = SPEC[room] ?? LIVING;
  const r = rng(room.length * 97 + 13);
  const step = 300;
  const from = NOW - hours * 3600;
  const inHold = (ts: number) => spec.hold != null && ts >= spec.hold[0] && ts < spec.hold[1];
  const asleepAt = (ts: number) => {
    if (!spec.sleep) return false;
    const h = hourOf(ts);
    return h >= spec.sleep[0] || h < spec.sleep[1];
  };
  const targetAt = (ts: number): number | null => {
    if (spec.away) return null;
    if (inHold(ts)) return 21;
    if (spec.sleep && asleepAt(ts)) {
      const h = hourOf(ts), w = spec.sleep[1];
      return h < w && h >= w - 1.2 ? spec.sp : spec.deep;
    }
    return spec.sp;
  };
  const outdoorAt = (ts: number) => 3 + 4.5 * Math.sin(((hourOf(ts) - 9) / 24) * 2 * Math.PI);
  const equilibrium = (
    sp: number,
    out: number,
  ) => (spec.away ? spec.base - 0.6 : spec.base - 0.3 + (sp - 20) * 0.45 + 0.15 * (out - 3));
  const mayCommand = (ts: number, tg: number | null, sp: number, last: number) =>
    !spec.away && tg != null && tg !== sp && ts - last >= 1800 && !(hourOf(ts) >= 1.5 && hourOf(ts) < 5) && !inHold(ts);

  const t: number[] = [], reading: number[] = [], fine: (number | null)[] = [], setpoint: number[] = [];
  const target: (number | null)[] = [], outdoor: number[] = [];
  const commands: CommandMark[] = [];
  let sp = spec.sp, temp = spec.base, shown = Math.round(temp), lastCmd = -1e9;
  for (let ts = from; ts <= NOW; ts += step) {
    const out = outdoorAt(ts) + (r() - 0.5) * 0.4;
    const tg = targetAt(ts);
    if (mayCommand(ts, tg, sp, lastCmd) && tg != null) {
      const nsp = sp + (tg > sp ? 1 : -1);
      commands.push({ ts, label: `설정 ${sp}→${nsp}°C`, ok: r() > 0.08, dry_run: true });
      sp = nsp;
      lastCmd = ts;
    }
    if (inHold(ts)) sp = 21;
    temp += (equilibrium(sp, out) - temp) * 0.04 + (r() - 0.5) * 0.06;
    if (Math.abs(temp - shown) >= 0.6) shown = Math.round(temp);
    t.push(ts);
    reading.push(shown);
    fine.push(spec.fine != null ? Math.round((temp + spec.fine + (r() - 0.5) * 0.15) * 10) / 10 : null);
    setpoint.push(spec.away ? 10 : sp);
    target.push(tg);
    outdoor.push(Math.round(out * 10) / 10);
  }

  const hi = NOW + ahead * 3600;
  const bands: Band[] = [];
  const day0 = Math.floor((from + KST) / 86400) - 1, day1 = Math.floor((hi + KST) / 86400) + 1;
  for (let d = day0; d <= day1; d++) {
    const mid = d * 86400 - KST;
    bands.push({ from: mid + 1.5 * 3600, to: mid + 5 * 3600, kind: "quiet" });
    if (spec.sleep) {
      bands.push({ from: mid + spec.sleep[0] * 3600, to: mid + 86400 + spec.sleep[1] * 3600, kind: "sleep" });
    }
  }
  if (spec.hold) bands.push({ from: spec.hold[0], to: spec.hold[1], kind: "hold" });
  if (spec.away) bands.push({ from, to: hi, kind: "away" });

  const ft: number[] = [], fr: number[] = [], fs: number[] = [], ftg: (number | null)[] = [];
  let ftemp = temp, fsp = sp, flast = lastCmd;
  for (let ts = NOW; ts <= hi; ts += step) {
    const tg = targetAt(ts);
    if (mayCommand(ts, tg, fsp, flast) && tg != null) {
      fsp += tg > fsp ? 1 : -1;
      flast = ts;
    }
    ftemp += (equilibrium(fsp, outdoorAt(ts)) - ftemp) * 0.04;
    ft.push(ts);
    fr.push(Math.round(ftemp * 10) / 10);
    fs.push(spec.away ? 10 : fsp);
    ftg.push(tg);
  }
  return {
    room,
    from,
    to: NOW,
    now: NOW,
    step_s: step,
    t,
    reading,
    fine,
    setpoint,
    target,
    outdoor,
    bands: bands.filter((b) => b.to > from && b.from < hi).map((b) => ({
      ...b,
      from: Math.max(b.from, from),
      to: Math.min(b.to, hi),
    })),
    commands,
    forecast: { t: ft, reading: fr, setpoint: fs, target: ftg },
  };
}

// ---------------------------------------------------------------- settings validation (as the service)
function validate(s: Settings): string | null {
  const [lo, hi] = db.settings.safe_bounds.heating;
  for (const r of s.heating.rooms) {
    const [a, b] = r.band;
    if (!(a < b) || a < lo || b > hi) return `${r.name}: 허용 범위 ${a}–${b}°C가 ${lo}–${hi}°C를 벗어나요`;
    if (!(r.awake >= a && r.awake <= b)) return `${r.name}: 방을 쓸 때 ${r.awake}°C가 허용 범위 밖이에요`;
    if (!(r.idle >= a && r.idle <= b)) return `${r.name}: 조용할 때 ${r.idle}°C가 허용 범위 밖이에요`;
    if (r.sleep_band) {
      const [c, d] = r.sleep_band;
      if (!(c < d) || c < lo || d > hi) return `${r.name}: 잘 때 허용 범위가 ${lo}–${hi}°C를 벗어나요`;
      if (!(r.deep >= c && r.deep <= d + 1)) return `${r.name}: 깊이 잘 때 온도가 허용 범위 밖이에요`;
    }
  }
  for (const r of s.cooling.rooms) {
    if (!["off", "assist", "auto"].includes(r.mode)) return `${r.name}: 알 수 없는 냉방 모드예요`;
  }
  return null;
}

// ---------------------------------------------------------------- HTTP
function send(res: ServerResponse, code: number, body: unknown) {
  res.statusCode = code;
  res.setHeader("Content-Type", "application/json; charset=utf-8");
  res.setHeader("Cache-Control", "no-store");
  res.setHeader("Date", new Date(sceneNow() * 1000).toUTCString());
  res.end(JSON.stringify(body));
}

function readBody(req: IncomingMessage): Promise<Record<string, unknown>> {
  return new Promise((resolve) => {
    let s = "";
    req.on("data", (c: Buffer) => (s += c.toString()));
    req.on("end", () => {
      try {
        const v: unknown = s ? JSON.parse(s) : {};
        resolve(v && typeof v === "object" && !Array.isArray(v) ? (v as Record<string, unknown>) : {});
      } catch (_e) {
        resolve({});
      }
    });
  });
}

/** `api/state` as of the scene clock (optionally aged by THERMAL_MOCK_STALE). */
function liveState(): AppState {
  return { ...db.state, now: Math.round(sceneNow() - STALE_S) };
}

function stateRoom(id: string) {
  return db.state.rooms.find((x) => x.id === id);
}

async function post(path: string, req: IncomingMessage, res: ServerResponse) {
  const body = await readBody(req);
  if (path === "settings") {
    const next = { ...db.settings, ...(body as Partial<Settings>), safe_bounds: db.settings.safe_bounds };
    const err = validate(next);
    if (err) return send(res, 400, { error: err });
    db.settings = next;
    for (const r of next.heating.rooms) {
      const st = stateRoom(r.room);
      if (st) st.heating_enabled = r.enabled;
    }
    for (const r of next.cooling.rooms) {
      const st = stateRoom(r.room);
      if (st && st.cool_mode != null) st.cool_mode = r.mode;
    }
    return send(res, 200, db.settings);
  }
  if (path === "kill_switch") db.state.kill_switch = body.on === true;
  else if (path === "safety_reset") db.state.safety_stop = null;
  else if (path === "refit") {
    db.state.refit = { last: db.state.refit?.last ?? null, next: db.state.refit?.next ?? null, running: true };
    db.model.heating.running = true;
  } else if (path === "rollback") {
    for (const v of db.model.heating.policy?.versions ?? []) v.current = v.id === body.id;
  } else {
    const m = /^room\/([^/]+)\/(heating|cooling)$/.exec(path);
    const st = m?.[1] ? stateRoom(decodeURIComponent(m[1])) : undefined;
    if (!m || !st) return send(res, 404, { error: "not found" });
    if (m[2] === "heating") st.heating_enabled = body.on === true;
    else if (body.mode === "off" || body.mode === "assist" || body.mode === "auto") st.cool_mode = body.mode;
  }
  return send(res, 200, liveState());
}

/** Connect-style middleware for Vite's dev and preview servers. */
export function mockApi() {
  return async (req: IncomingMessage, res: ServerResponse, next: () => void) => {
    const url = new URL(req.url ?? "/", "http://mock");
    const path = /\/api\/(.*)$/.exec(url.pathname)?.[1];
    if (path == null) return next();
    await new Promise((r) => setTimeout(r, 120)); // feel of a real request
    if (req.method !== "GET") return post(path, req, res);
    const q = url.searchParams;
    switch (path) {
      case "state":
        return send(res, 200, liveState());
      case "timeline":
        return send(
          res,
          200,
          timeline(q.get("room") ?? "living", Number(q.get("hours") ?? 48), Number(q.get("ahead") ?? 12)),
        );
      case "learning":
        return send(res, 200, db.learning);
      case "model":
        return send(res, 200, db.model);
      case "settings":
        return send(res, 200, db.settings);
      case "log": {
        const kind = q.get("kind"), room = q.get("room");
        return send(res, 200, db.log.filter((e) => (!kind || e.kind === kind) && (!room || e.room === room)));
      }
      default:
        return send(res, 404, { error: "not found" });
    }
  };
}
