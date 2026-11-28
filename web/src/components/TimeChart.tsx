// Time-series chart (uPlot): history solid, forecast dashed, shaded bands, command markers,
// a "now" line, KST time axis (HH:mm with day labels), °C units and a tooltip. The canvas is
// exposed to assistive technology as one image with a text summary.
import { useEffect, useRef, useState } from "preact/hooks";
import uPlot from "uplot";
import "uplot/dist/uPlot.min.css";
import type { Band, CommandMark, Series, Timeline } from "../types.ts";
import { BAND_KO, dateTime, dayShort, hhmm } from "../util.ts";
import { useWidth } from "../hooks.ts";

function cssVar(name: string, fallback: string): string {
  try {
    return getComputedStyle(document.documentElement).getPropertyValue(name).trim() || fallback;
  } catch (_e) {
    return fallback;
  }
}

interface Palette {
  axis: string;
  text: string;
  grid: string;
  reading: string;
  fine: string;
  setpoint: string;
  target: string;
  outdoor: string;
  now: string;
  bad: string;
  bands: Record<string, string>;
}

function palette(): Palette {
  return {
    axis: cssVar("--secondary-text-color", "#616161"),
    text: cssVar("--primary-text-color", "#212121"),
    grid: cssVar("--divider-color", "#e0e0e0"),
    reading: cssVar("--chart-reading", "#d35400"),
    fine: cssVar("--chart-fine", "#0288d1"),
    setpoint: cssVar("--chart-setpoint", "#212121"),
    target: cssVar("--chart-target", "#2e7d32"),
    outdoor: cssVar("--chart-outdoor", "#757575"),
    now: cssVar("--chart-now", "#db4437"),
    bad: cssVar("--error-text", "#b3261e"),
    bands: {
      sleep: cssVar("--sleep-band", "rgba(92,107,192,.14)"),
      away: cssVar("--away-band", "rgba(117,117,117,.14)"),
      absent: cssVar("--away-band", "rgba(117,117,117,.14)"),
      hold: cssVar("--hold-band", "rgba(255,166,0,.18)"),
      quiet: cssVar("--quiet-band", "rgba(0,0,0,.05)"),
    },
  };
}

export type SeriesKey = "reading" | "fine" | "setpoint" | "target" | "outdoor";

interface Built {
  data: uPlot.AlignedData;
  nHist: number;
}

function build(tl: Timeline): Built {
  const t = [...tl.t];
  const nHist = t.length;
  const last = t[nHist - 1] ?? -Infinity;
  const fc = tl.forecast;
  const fIdx = fc ? fc.t.map((x, i) => [x, i] as const).filter(([x]) => x > last) : [];
  for (const [x] of fIdx) t.push(x);
  const nF = fIdx.length;
  const hist = (a: Series): Series => {
    const out = a.slice(0, nHist);
    while (out.length < nHist) out.push(null);
    return out.concat(new Array<number | null>(nF).fill(null));
  };
  const fut = (h: Series, a: Series | undefined): Series => {
    const out = new Array<number | null>(nHist).fill(null);
    // join the forecast to the last history value
    for (let i = nHist - 1; i >= 0; i--) {
      const v = h[i];
      if (v != null) {
        out[nHist - 1] = v;
        break;
      }
    }
    for (const [, i] of fIdx) out.push(a?.[i] ?? null);
    return out;
  };
  // a setpoint of 10 is the wall-pad away preset: drawn as the grey band, not as a line
  const noAway = (a: Series): Series => a.map((v) => (v != null && v <= 10 ? null : v));
  const hr = hist(tl.reading), hs = hist(noAway(tl.setpoint)), ht = hist(tl.target);
  const data = [
    t,
    hr,
    hist(tl.fine),
    hs,
    ht,
    hist(tl.outdoor),
    fut(hr, fc?.reading),
    fut(hs, fc ? noAway(fc.setpoint) : undefined),
    fut(ht, fc?.target),
  ];
  return { data: data as unknown as uPlot.AlignedData, nHist };
}

function range(a: Series): [number, number] | null {
  let lo = Infinity, hi = -Infinity;
  for (const v of a) {
    if (v == null) continue;
    lo = Math.min(lo, v);
    hi = Math.max(hi, v);
  }
  return Number.isFinite(lo) ? [lo, hi] : null;
}

/** Plain-language summary for screen readers. */
export function chartSummary(tl: Timeline, roomName: string): string {
  const f = (r: [number, number] | null, d = 0) => (r ? `${r[0].toFixed(d)}–${r[1].toFixed(d)}°C` : "기록 없음");
  const hours = Math.round((tl.to - tl.from) / 3600);
  const parts = [
    `${roomName}, 지난 ${hours}시간`,
    `방 온도 ${f(range(tl.reading))}`,
    `설정 ${f(range(tl.setpoint))}`,
    `추천 ${f(range(tl.target))}`,
    `바깥 ${f(range(tl.outdoor), 1)}`,
    `설정 변경 ${tl.commands.length}건`,
  ];
  const sleepN = tl.bands.filter((b) => b.kind === "sleep").length;
  if (sleepN) parts.push(`잠자는 시간 ${sleepN}번`);
  if (tl.forecast?.t.length) parts.push(`앞으로 ${Math.round((tl.forecast.t.at(-1)! - tl.now) / 3600)}시간 예측 포함`);
  return parts.join(", ");
}

export function TimeChart(
  { tl, height, themeKey, hidden, summary }: {
    tl: Timeline;
    height: number;
    themeKey: string;
    hidden: Record<string, boolean>;
    summary: string;
  },
) {
  const [wrapRef, width] = useWidth<HTMLDivElement>();
  const elRef = useRef<HTMLDivElement>(null);
  const plotRef = useRef<uPlot | null>(null);
  const builtRef = useRef<Built | null>(null);
  const [tip, setTip] = useState<{ left: number; top: number; idx: number } | null>(null);
  const widthBucket = width > 0 ? Math.round(width / 40) : 0;
  const hiddenKey = JSON.stringify(hidden);

  useEffect(() => {
    if (!elRef.current || width < 50) return;
    const pal = palette();
    const b = build(tl);
    builtRef.current = b;
    const stepped = uPlot.paths.stepped?.({ align: 1 });
    const bands: Band[] = tl.bands;
    const cmds: CommandMark[] = tl.commands;
    const now = tl.now;
    const narrow = width < 560;
    const font = getComputedStyle(document.body).fontFamily;
    const show = (k: SeriesKey) => !hidden[k];
    // sparse series (e.g. a target that only exists since the service started) get markers so
    // short stretches and single values stay visible
    const sparse = (k: number) => {
      const col = b.data[k] as Series | undefined;
      return (col?.filter((v) => v != null).length ?? 0) < 40;
    };
    const pts = (k: number, color: string) => ({ show: sparse(k), size: 5, stroke: color, fill: color });
    const opts: uPlot.Options = {
      width,
      height,
      padding: [14, 6, 0, 0],
      legend: { show: false },
      cursor: { drag: { x: false, y: false }, points: { size: 7 }, y: false },
      scales: { x: { time: true }, y: { auto: true }, o: { auto: true } },
      axes: [
        {
          stroke: pal.axis,
          grid: { stroke: pal.grid, width: 1 },
          ticks: { stroke: pal.grid, width: 1 },
          space: narrow ? 52 : 64,
          values: (_u: uPlot, splits: number[]) => splits.map((sp) => (hhmm(sp) === "00:00" ? dayShort(sp) : hhmm(sp))),
        },
        {
          stroke: pal.axis,
          grid: { stroke: pal.grid, width: 1 },
          ticks: { show: false },
          size: 46,
          values: (_u: uPlot, s: number[]) => s.map((v) => `${v}°C`),
        },
        {
          scale: "o",
          side: 1,
          stroke: pal.axis,
          grid: { show: false },
          ticks: { show: false },
          size: narrow ? 40 : 46,
          values: (_u: uPlot, s: number[]) => s.map((v) => `${v}°`),
        },
      ],
      series: [
        {},
        { label: "방 온도", stroke: pal.reading, width: 2, paths: stepped, show: show("reading") },
        { label: "정밀 센서", stroke: pal.fine, width: 1.25, show: show("fine") },
        {
          label: "설정",
          stroke: pal.setpoint,
          width: 1.75,
          paths: stepped,
          show: show("setpoint"),
          points: pts(3, pal.setpoint),
        },
        {
          label: "추천",
          stroke: pal.target,
          width: 1.75,
          dash: [6, 4],
          paths: stepped,
          show: show("target"),
          points: pts(4, pal.target),
        },
        { label: "바깥", stroke: pal.outdoor, width: 1, scale: "o", dash: [2, 3], show: show("outdoor") },
        { label: "방 온도 예측", stroke: pal.reading, width: 2, dash: [3, 4], show: show("reading") },
        { label: "설정 예측", stroke: pal.setpoint, width: 1.5, dash: [3, 4], paths: stepped, show: show("setpoint") },
        { label: "추천 예측", stroke: pal.target, width: 1.5, dash: [2, 4], paths: stepped, show: show("target") },
      ],
      hooks: {
        drawClear: [
          (u: uPlot) => {
            const ctx = u.ctx;
            const { top, height: h } = u.bbox;
            const xmin = u.scales.x?.min ?? 0, xmax = u.scales.x?.max ?? 0;
            ctx.save();
            for (const bd of bands) {
              const x0 = u.valToPos(Math.max(bd.from, xmin), "x", true);
              const x1 = u.valToPos(Math.min(bd.to, xmax), "x", true);
              if (x1 <= x0) continue;
              ctx.fillStyle = pal.bands[bd.kind] ?? pal.bands.quiet ?? "transparent";
              ctx.fillRect(x0, top, x1 - x0, h);
            }
            ctx.restore();
          },
        ],
        draw: [
          (u: uPlot) => {
            const ctx = u.ctx;
            const { top, height: h } = u.bbox;
            const dpr = devicePixelRatio || 1;
            const xmin = u.scales.x?.min ?? 0, xmax = u.scales.x?.max ?? 0;
            ctx.save();
            if (now >= xmin && now <= xmax) {
              const xn = Math.round(u.valToPos(now, "x", true)) + 0.5;
              ctx.strokeStyle = pal.now;
              ctx.lineWidth = 1.5 * dpr;
              ctx.setLineDash([4 * dpr, 3 * dpr]);
              ctx.beginPath();
              ctx.moveTo(xn, top);
              ctx.lineTo(xn, top + h);
              ctx.stroke();
              ctx.setLineDash([]);
              ctx.fillStyle = pal.now;
              ctx.font = `500 ${11 * dpr}px ${font}`;
              const label = `지금 ${hhmm(now)}`;
              // near the right edge the label goes left of the line (never over the right axis)
              const flip = xn + 4 * dpr + ctx.measureText(label).width > u.bbox.left + u.bbox.width;
              ctx.textAlign = flip ? "right" : "left";
              const tx = flip ? xn - 4 * dpr : xn + 4 * dpr;
              ctx.fillText(label, tx, top + 11 * dpr);
              if (!flip) {
                ctx.fillStyle = pal.axis;
                ctx.fillText("예측 →", tx, top + 25 * dpr);
              }
              ctx.textAlign = "left";
            }
            ctx.font = `${11 * dpr}px ${font}`;
            let lastLabelX = -1e9;
            for (const c of cmds) {
              if (c.ts < xmin || c.ts > xmax) continue;
              const x = u.valToPos(c.ts, "x", true);
              const y = top + h - 2 * dpr;
              ctx.fillStyle = c.ok === false ? pal.bad : pal.reading;
              ctx.globalAlpha = c.dry_run ? 0.55 : 1;
              ctx.beginPath();
              ctx.moveTo(x, y - 9 * dpr);
              ctx.lineTo(x - 5 * dpr, y);
              ctx.lineTo(x + 5 * dpr, y);
              ctx.closePath();
              ctx.fill();
              ctx.globalAlpha = 1;
              if (!narrow && x - lastLabelX > 56 * dpr) {
                ctx.fillStyle = pal.text;
                ctx.fillText(c.label, x + 6 * dpr, y - 2 * dpr);
                lastLabelX = x;
              }
            }
            ctx.restore();
          },
        ],
        setCursor: [
          (u: uPlot) => {
            const idx = u.cursor.idx;
            if (idx == null || u.cursor.left == null || u.cursor.left < 0) setTip(null);
            else setTip({ left: u.cursor.left, top: u.cursor.top ?? 0, idx });
          },
        ],
      },
    };
    plotRef.current?.destroy();
    plotRef.current = new uPlot(opts, b.data, elRef.current);
    return () => {
      plotRef.current?.destroy();
      plotRef.current = null;
    };
    // widthBucket rebuilds on large resizes (axis density); small ones use setSize below
  }, [tl, themeKey, widthBucket, height, hiddenKey]);

  useEffect(() => {
    if (plotRef.current && width > 50) plotRef.current.setSize({ width, height });
  }, [width, height]);

  const b = builtRef.current;
  let tipBox = null;
  if (tip && b) {
    const i = tip.idx;
    const col = (k: number) => (b.data[k] as Series | undefined)?.[i] ?? null;
    const t = (b.data[0] as number[])[i];
    const isFc = i >= b.nHist;
    const rows: [string, number | null, number][] = isFc
      ? [["방 온도(예측)", col(6), 1], ["설정(예측)", col(7), 0], ["추천(예측)", col(8), 0]]
      : [["방 온도", col(1), 0], ["정밀 센서", col(2), 1], ["설정", col(3), 0], ["추천", col(4), 0], [
        "바깥",
        col(5),
        1,
      ]];
    const band = t != null ? tl.bands.find((x) => t >= x.from && t < x.to) : undefined;
    const left = Math.min(Math.max(tip.left + 56, 8), Math.max(8, width - 180));
    tipBox = (
      <div class="tt" style={{ left: `${left}px`, top: `${Math.max(4, tip.top - 10)}px` }} aria-hidden="true">
        <div class="tt-t">{t != null ? dateTime(t) : ""}{isFc ? " · 예측" : ""}</div>
        {rows.filter((r) => r[1] != null).map((r) => (
          <div class="tt-r" key={r[0]}>
            <span class="secondary">{r[0]}</span>
            <span class="num">{(r[1] as number).toFixed(r[2])}°C</span>
          </div>
        ))}
        {band && (
          <div class="tt-r">
            <span class="secondary">상태</span>
            <span>{BAND_KO[band.kind] ?? band.kind}</span>
          </div>
        )}
      </div>
    );
  }

  return (
    <div class="chart-wrap" ref={wrapRef}>
      <div ref={elRef} role="img" aria-label={summary} />
      {tipBox}
    </div>
  );
}
