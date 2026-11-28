// Formatting helpers (KST display; the service sends unix seconds UTC).
const KST = 9 * 3600;

function kst(ts: number) {
  const d = new Date((ts + KST) * 1000);
  return {
    y: d.getUTCFullYear(),
    mo: d.getUTCMonth() + 1,
    d: d.getUTCDate(),
    h: d.getUTCHours(),
    mi: d.getUTCMinutes(),
    wd: d.getUTCDay(),
  };
}

const p2 = (n: number) => String(n).padStart(2, "0");

export function hhmm(ts: number | null | undefined): string {
  if (ts == null) return "–";
  const k = kst(ts);
  return `${p2(k.h)}:${p2(k.mi)}`;
}

export function dayLabel(ts: number, now: number): string {
  const a = Math.floor((ts + KST) / 86400);
  const b = Math.floor((now + KST) / 86400);
  if (a === b) return "오늘";
  if (a === b + 1) return "내일";
  if (a === b - 1) return "어제";
  const k = kst(ts);
  return `${k.mo}/${k.d}`;
}

export function when(ts: number | null | undefined, now: number): string {
  if (ts == null) return "–";
  return `${dayLabel(ts, now)} ${hhmm(ts)}`;
}

const WD = ["일", "월", "화", "수", "목", "금", "토"];

/** "11/27(목)" in KST */
export function dayShort(ts: number): string {
  const k = kst(ts);
  return `${k.mo}/${k.d}(${WD[k.wd] ?? ""})`;
}

export function dateTime(ts: number | null | undefined): string {
  if (ts == null) return "–";
  const k = kst(ts);
  return `${k.mo}/${k.d} ${p2(k.h)}:${p2(k.mi)}`;
}

export function relative(ts: number | null | undefined, now: number): string {
  if (ts == null) return "–";
  const d = ts - now;
  const a = Math.abs(d);
  let s: string;
  if (a < 60) s = "방금";
  else if (a < 3600) s = `${Math.round(a / 60)}분`;
  else if (a < 86400) s = `${Math.round(a / 3600)}시간`;
  else s = `${Math.round(a / 86400)}일`;
  if (s === "방금") return s;
  return d >= 0 ? `${s} 후` : `${s} 전`;
}

/** decimal hours (onset may be > 24) -> "HH:MM" */
export function hoursToClock(h: number | null | undefined): string {
  if (h == null || !isFinite(h)) return "–";
  let m = Math.round(h * 60) % 1440;
  if (m < 0) m += 1440;
  return `${p2(Math.floor(m / 60))}:${p2(m % 60)}`;
}

export function num(v: number | null | undefined, digits = 0, unit = ""): string {
  if (v == null || !isFinite(v)) return "–";
  return v.toFixed(digits) + unit;
}

export function temp(v: number | null | undefined, digits = 0): string {
  return num(v, digits, "°");
}

export function won(v: number | null | undefined): string {
  if (v == null || !isFinite(v)) return "–";
  const sign = v > 0 ? "+" : v < 0 ? "−" : "";
  return `${sign}${Math.abs(Math.round(v)).toLocaleString("ko-KR")}원`;
}

export function wonPlain(v: number | null | undefined): string {
  if (v == null || !isFinite(v)) return "–";
  return `${Math.round(v).toLocaleString("ko-KR")}원`;
}

/** "n분 전" age of the data, for the stale banner and chip (`ageS` > 0). */
export function ageText(ageS: number): string {
  const m = Math.max(1, Math.round(ageS / 60));
  if (m < 60) return `${m}분 전`;
  const h = Math.round(m / 60);
  return h < 48 ? `${h}시간 전` : `${Math.round(h / 24)}일 전`;
}

/** Data older than this (seconds, by the server clock) is shown as stale. */
export const STALE_AFTER_S = 30;

export const OCC_KO: Record<string, string> = {
  unknown: "재실 확인 중",
  away: "집 비움",
  absent: "방 비어 있음",
  asleep: "자는 중",
  active: "활동 중",
  idle: "조용함",
};

export const STAGE_KO: Record<string, string> = {
  awake: "깨어 있음",
  early: "잠든 직후",
  deep: "깊은 잠",
  prewake: "일어날 준비",
};

export const STATUS_KO: Record<string, string> = {
  applied: "적용됨",
  commanded: "방금 조정",
  room_warm: "방이 따뜻해 그대로",
  manual_hold: "직접 바꾼 설정 유지",
  away: "외출 모드",
  waiting: "곧 조정",
  quiet_hours: "밤 조용한 시간",
  mild_outside: "바깥이 따뜻함",
  uncertain: "재실 확인 중",
  unavailable: "장치 응답 없음",
  aircon_on: "에어컨 가동 중",
  disabled: "꺼짐",
};

/** Status label: the service's own text first, then the local table, then the raw code. */
export function statusText(status: string | null | undefined, text: string | null | undefined): string {
  if (text) return text;
  if (!status) return "–";
  return STATUS_KO[status] ?? status;
}

export function toneOf(status: string | null | undefined): Tone {
  return (status && STATUS_TONE[status]) || "muted";
}

export type Tone = "ok" | "info" | "warn" | "bad" | "muted" | "heat" | "cool";

export const STATUS_TONE: Record<string, Tone> = {
  applied: "ok",
  commanded: "heat",
  room_warm: "info",
  manual_hold: "warn",
  away: "muted",
  waiting: "info",
  quiet_hours: "muted",
  mild_outside: "info",
  uncertain: "warn",
  unavailable: "bad",
  aircon_on: "warn",
  disabled: "muted",
};

export const MODE_KO: Record<string, string> = { heating: "난방 시즌", cooling: "냉방 시즌", neutral: "간절기" };

export const COOL_MODE_KO: Record<string, string> = { off: "끔", assist: "보조", auto: "자동" };

export const AC_MODE_KO: Record<string, string> = {
  off: "꺼짐",
  cool: "냉방",
  dry: "제습",
  fan_only: "송풍",
  auto: "자동",
  heat: "난방",
};

/** aircon status codes from the service (falls back to the raw code) */
export const AIRCON_STATUS_KO: Record<string, string> = {
  off_season: "냉방 시즌 아님",
  off: "꺼짐",
  idle: "대기",
  assist: "보조 중",
  auto: "자동 조절 중",
  applied: "적용됨",
  manual_hold: "직접 바꾼 설정 유지",
  waiting: "곧 조정",
  quiet_hours: "밤 조용한 시간",
  disabled: "꺼짐",
  unavailable: "응답 없음",
};

/** validation channel names from the service */
export const CHANNEL_KO: Record<string, string> = {
  "fine (0.1C)": "정밀 센서 (0.1°C)",
  "heater (1C)": "보일러 온도계 (1°C)",
  "aux": "보조 센서",
};

/** The fitted boiler rule ("on:y<sp off:y>=sp") in words; unknown shapes are shown as they are. */
export function ruleText(rule: string): string {
  const m = /^on:y(<=?)sp(?:-(\d+))? off:y(>=?)sp(?:\+(\d+))?$/.exec(rule);
  if (!m) return rule;
  const [, onOp, onK, offOp, offK] = m;
  const on = onK ? `설정보다 ${onK}° 이상 낮으면` : onOp === "<" ? "설정보다 낮으면" : "설정 이하이면";
  const off = offK ? `설정보다 ${offK}° 이상 높아지면` : offOp === ">=" ? "설정에 닿으면" : "설정보다 높아지면";
  return `보일러는 온도계가 ${on} 켜지고 ${off} 꺼져요`;
}

/** What a simulated cooling variant does, without the mode prefix the card already shows. */
export function variantDetail(t: { variant?: string | null; detail?: string | null } | null | undefined): string {
  if (!t) return "";
  if (t.detail != null) return t.detail;
  const v = t.variant ?? "";
  const i = v.indexOf(": ");
  return i >= 0 ? v.slice(i + 2) : "";
}

export const NOTICE_KO: Record<string, string> = {
  hot_sleep: "더운 수면",
  too_cold_sleep: "추운 수면",
  night_noise: "밤 소음",
  swing: "출렁임",
  unexpected_power: "예상 못한 켜짐·꺼짐",
  reactions: "가족이 직접 조작",
};

/** "2R2C+wind+solar+boiler+coupling" -> Korean model description */
export function modelKind(kind: string): string {
  const parts: Record<string, string> = {
    wind: "바람",
    solar: "일사",
    boiler: "보일러 공유",
    coupling: "방 사이 열교환",
  };
  const [base, ...rest] = kind.split("+");
  const states = base?.startsWith("2R2C")
    ? "2상태(공기·바닥)"
    : base?.startsWith("1R1C")
    ? "1상태(공기)"
    : (base ?? kind);
  return [states, ...rest.map((r) => parts[r] ?? r)].join(" + ");
}

export const PRESENCE_KO: Record<string, string> = { home: "집", away: "외출", unknown: "확인 중" };

export const LOG_KIND_KO: Record<string, string> = {
  decision: "목표",
  command: "명령",
  verify: "확인",
  guard: "규칙",
  manual: "수동",
  learn: "학습",
  season: "시즌",
  refit: "재학습",
  system: "시스템",
};

export const BAND_KO: Record<string, string> = {
  sleep: "잠자는 시간",
  away: "외출 (설정 10°)",
  hold: "직접 바꾼 설정 유지",
  quiet: "밤 조용한 시간",
  absent: "방 비어 있음",
};

export function cx(...c: (string | false | null | undefined)[]): string {
  return c.filter(Boolean).join(" ");
}

export function storageGet(k: string): string | null {
  try {
    return globalThis.localStorage?.getItem(k) ?? null;
  } catch (_e) {
    return null;
  }
}

export function storageSet(k: string, v: string | null) {
  try {
    if (v == null) globalThis.localStorage?.removeItem(k);
    else globalThis.localStorage?.setItem(k, v);
  } catch (_e) {
    // private mode / blocked storage: ignore
  }
}
