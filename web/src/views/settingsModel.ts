// Settings: client-side validation and plain-language effects of each change.
// The service validates again and is authoritative.
import type { CoolMode, HeatRoomSettings, Settings, Tradeoff } from "../types.ts";
import { COOL_MODE_KO, num, wonPlain } from "../util.ts";

export type Errors = Partial<Record<"awake" | "idle" | "deep" | "band" | "sleep_band", string>>;

const fin = (v: number) => Number.isFinite(v);

/** The deep-sleep target may exceed the sleep band by this much (same rule as the server). */
export const DEEP_ABOVE_BAND_C = 1;

export function heatErrors(r: HeatRoomSettings, safe: [number, number]): Errors {
  const e: Errors = {};
  const [lo, hi] = safe;
  const inSafe = (v: number) => v >= lo && v <= hi;
  const [blo, bhi] = r.band;
  if (!fin(blo) || !fin(bhi) || blo >= bhi) e.band = "최저가 최고보다 낮아야 해요.";
  else if (!inSafe(blo) || !inSafe(bhi)) e.band = `${lo}–${hi}° 안에서 정해 주세요.`;
  const inBand = (v: number) => v >= blo && v <= bhi;
  if (!fin(r.awake) || !inBand(r.awake)) e.awake = `깨어 있을 때 허용 범위 ${blo}–${bhi}° 안이어야 해요.`;
  if (!fin(r.idle) || !inBand(r.idle)) e.idle = `깨어 있을 때 허용 범위 ${blo}–${bhi}° 안이어야 해요.`;
  if (r.sleep_band) {
    const [slo, shi] = r.sleep_band;
    if (!fin(slo) || !fin(shi) || slo >= shi) e.sleep_band = "최저가 최고보다 낮아야 해요.";
    else if (!inSafe(slo) || !inSafe(shi)) e.sleep_band = `${lo}–${hi}° 안에서 정해 주세요.`;
    // the optimiser may place the deep-sleep target up to 1 °C above the sleep band
    if (!fin(r.deep) || r.deep < slo || r.deep > shi + DEEP_ABOVE_BAND_C) {
      e.deep = `잘 때 허용 범위 ${slo}–${shi}°(최고보다 ${DEEP_ABOVE_BAND_C}°까지 허용) 안이어야 해요.`;
    }
  } else if (!fin(r.deep) || !inSafe(r.deep)) {
    e.deep = `${lo}–${hi}° 안이어야 해요.`;
  }
  if (!e.deep && fin(r.deep) && fin(r.awake) && r.deep > r.awake) {
    e.deep = "방을 쓸 때보다 높을 수 없어요.";
  }
  return e;
}

const DEPS: Record<keyof Errors, (keyof HeatRoomSettings)[]> = {
  awake: ["awake", "band"],
  idle: ["idle", "band"],
  deep: ["deep", "sleep_band", "band", "awake"],
  band: ["band"],
  sleep_band: ["sleep_band"],
};

/** Problems in values the user changed are errors (block saving); problems already present in
 *  the stored values are warnings (shown, not blocking - the service owns those values). */
export function checkRoom(
  r: HeatRoomSettings,
  base: HeatRoomSettings | undefined,
  safe: [number, number],
): { errors: Errors; warnings: Errors } {
  const errors: Errors = {}, warnings: Errors = {};
  for (const [k, msg] of Object.entries(heatErrors(r, safe))) {
    const key = k as keyof Errors;
    const unchanged = base != null && DEPS[key].every((f) => JSON.stringify(r[f]) === JSON.stringify(base[f]));
    if (unchanged) warnings[key] = msg;
    else errors[key] = msg;
  }
  return { errors, warnings };
}

export function errorCount(s: Settings, base: Settings): number {
  return s.heating.rooms.reduce((n, r) => {
    const b = base.heating.rooms.find((x) => x.room === r.room);
    return n + Object.keys(checkRoom(r, b, s.safe_bounds.heating).errors).length;
  }, 0);
}

/** One plain sentence per cooling mode. */
export const MODE_EFFECT: Record<CoolMode, string> = {
  off: "가족이 켜고 끄는 대로 그대로 둬요.",
  assist: "사람이 켠 에어컨의 온도만 살짝 조절해요.",
  auto: "빈 방 에어컨을 끄는 것까지 해요.",
};

/** Change of the monthly bill against "끔" (what the family does today). */
export function costText(t: Tradeoff | null | undefined): string {
  if (t?.dcost_month == null) return "–";
  const v = Math.round(t.dcost_month);
  if (v === 0) return "지금과 같음";
  return v < 0 ? `${wonPlain(-v)} 아낌` : `${wonPlain(v)} 더 듦`;
}

/** Discomfort against "끔": the simulated index has no everyday scale, a percentage does. */
export function comfortText(t: Tradeoff | null | undefined, off: Tradeoff | null | undefined): string {
  if (t?.comfort == null) return "–";
  if (t === off) return "지금과 같음";
  const base = off?.comfort;
  if (base == null || base <= 0) return t.comfort <= 0 ? "지금과 같음" : "–";
  const rel = (t.comfort - base) / base;
  if (Math.abs(rel) < 0.03) return "지금과 비슷";
  const pct = Math.round(Math.abs(rel) * 100);
  return rel < 0 ? `${pct}% 줄어듦` : `${pct}% 늘어남`;
}

/** Simulated events the family would notice (unexpected on/off, swings, night noise, cold sleep). */
export function noticeText(t: Tradeoff | null | undefined): string {
  if (t?.noticeable == null) return "–";
  if (t.noticeable <= 0) return "없음";
  return `월 ${num(t.noticeable, t.noticeable < 1 ? 1 : 0)}건`;
}

export function tradeoffText(t: Tradeoff | null | undefined, off: Tradeoff | null | undefined): string {
  if (!t) return "아직 계산 전이에요";
  return `한 달 예상(올여름 기준) ${costText(t)}, 덥거나 추운 불편 ${comfortText(t, off)}, 가족이 느낄 변화 ${
    noticeText(t)
  }`;
}

const VOLTAGE_KO: Record<string, string> = { low: "저압", high: "고압" };

export interface Change {
  title: string;
  effect: string;
}

/** Human-readable list of what changes and what it will do. */
export function describeChanges(a: Settings, b: Settings): Change[] {
  const out: Change[] = [];
  b.heating.rooms.forEach((r, i) => {
    const o = a.heating.rooms[i];
    if (!o) return;
    if (o.enabled !== r.enabled) {
      out.push({
        title: `${r.name} 자동 난방 ${r.enabled ? "켬" : "끔"}`,
        effect: r.enabled
          ? "이 방도 추천에 맞춰 1°씩 천천히 바꿔요."
          : "이 방은 더 이상 바꾸지 않아요. 지금 설정온도는 그대로 둬요.",
      });
    }
    if (o.awake !== r.awake) {
      out.push({
        title: `${r.name} 방을 쓸 때 ${o.awake}→${r.awake}°`,
        effect: "방을 쓰는 동안의 추천이 바뀌어요. 실제 설정은 30분에 1°씩 따라가요.",
      });
    }
    if (o.idle !== r.idle) {
      out.push({
        title: `${r.name} 조용할 때 ${o.idle}→${r.idle}°`,
        effect: "집에 있지만 이 방을 쓰지 않을 때의 추천이 바뀌어요.",
      });
    }
    if (o.deep !== r.deep) {
      out.push({
        title: `${r.name} ${r.sleep_room ? "깊이 잘 때" : "밤"} ${o.deep}→${r.deep}°`,
        effect: r.sleep_room
          ? `깊이 잘 때의 추천이 바뀌어요. 방을 쓸 때보다 ${r.awake - r.deep}° 낮고, 일어나기 전에 다시 데워요.`
          : "밤 11시–아침 7시에 이 방을 쓰지 않을 때의 추천이 바뀌어요.",
      });
    }
    if (o.band[0] !== r.band[0] || o.band[1] !== r.band[1]) {
      out.push({
        title: `${r.name} 깨어 있을 때 허용 범위 ${o.band.join("–")}→${r.band.join("–")}°`,
        effect: "추천과 월간 재학습이 이 범위를 벗어나지 않아요.",
      });
    }
    if (JSON.stringify(o.sleep_band) !== JSON.stringify(r.sleep_band)) {
      out.push({
        title: `${r.name} 잘 때 허용 범위 ${o.sleep_band?.join("–") ?? "없음"}→${r.sleep_band?.join("–") ?? "없음"}°`,
        effect: "잠든 동안의 추천이 이 범위를 벗어나지 않아요.",
      });
    }
  });
  b.cooling.rooms.forEach((r, i) => {
    const o = a.cooling.rooms[i];
    if (!o || o.mode === r.mode) return;
    out.push({
      title: `${r.name} 냉방 ${COOL_MODE_KO[o.mode]}→${COOL_MODE_KO[r.mode]}`,
      effect: `${MODE_EFFECT[r.mode]} 미리 계산해 본 결과: ${tradeoffText(r.tradeoff?.[r.mode], r.tradeoff?.off)}.`,
    });
  });
  const ca = a.cooling, cb = b.cooling;
  if (ca.sleep_offset_early !== cb.sleep_offset_early) {
    out.push({
      title: `잠든 직후 냉방 +${ca.sleep_offset_early}→+${cb.sleep_offset_early}°`,
      effect: "잠든 직후 사람이 맞춘 온도보다 이만큼 높게 둬요(보조·자동 방).",
    });
  }
  if (ca.sleep_offset_deep !== cb.sleep_offset_deep) {
    out.push({
      title: `깊이 잘 때 냉방 +${ca.sleep_offset_deep}→+${cb.sleep_offset_deep}°`,
      effect: "깊이 자는 동안 설정을 이만큼 높이고, 일어나기 전에 원래 온도로 돌려놔요.",
    });
  }
  if (ca.precool !== cb.precool) {
    out.push({
      title: `귀가 전 미리 냉방 ${cb.precool ? "켬" : "끔"}`,
      effect: cb.precool ? "자동 모드 방에서 평소 귀가 시각 전에 미리 켜요. 요금이 늘 수 있어요." : "미리 켜지 않아요.",
    });
  }
  if (ca.off_after_empty_min !== cb.off_after_empty_min) {
    out.push({
      title: `빈 방 끄기 ${ca.off_after_empty_min}→${cb.off_after_empty_min}분`,
      effect: "자동 모드 방이 이 시간 동안 비어 있으면 에어컨을 꺼요.",
    });
  }
  const ta = a.tariff, tb = b.tariff;
  if (ta && tb) {
    if (ta.voltage !== tb.voltage) {
      out.push({
        title: `전기요금 계약 ${VOLTAGE_KO[ta.voltage ?? ""] ?? ta.voltage ?? "–"}→${
          VOLTAGE_KO[tb.voltage ?? ""] ?? tb.voltage ?? "–"
        }`,
        effect: "요금표 전체가 바뀌어요. 냉방 요금 비교도 새 요금으로 다시 계산해요.",
      });
    }
    const changed = Object.keys(tb.values).filter((k) => JSON.stringify(ta.values[k]) !== JSON.stringify(tb.values[k]));
    if (changed.length && ta.voltage === tb.voltage) {
      const names = changed.slice(0, 3).map((k) => tb.labels?.[k] ?? k).join(", ");
      out.push({
        title: `전기요금 값 ${changed.length}개 (${names}${changed.length > 3 ? " 외" : ""})`,
        effect: "냉방 요금 비교를 새 요금으로 다시 계산해요.",
      });
    }
  }
  return out;
}
