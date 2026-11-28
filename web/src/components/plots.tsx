// Small SVG plots drawn at their real pixel width (readable labels on phones): a strip plot of
// learned times, an arrival range bar and a cost-vs-comfort Pareto scatter.
import type { ParetoPoint } from "../types.ts";
import { hoursToClock, wonPlain } from "../util.ts";
import { useWidth } from "../hooks.ts";

/** Observed values (decimal hours) on [lo, hi] with the estimate marker. */
export function Strip(
  { values, est, lo, hi, learned, label }: {
    values: number[];
    est: number | null;
    lo: number;
    hi: number;
    learned: boolean;
    label: string;
  },
) {
  const [ref, w] = useWidth<HTMLDivElement>();
  const W = Math.max(160, w || 260), H = 48, pad = 18;
  const x = (v: number) => pad + ((Math.min(hi, Math.max(lo, v)) - lo) / (hi - lo)) * (W - 2 * pad);
  const every = (W - 2 * pad) / (hi - lo) < 36 ? 2 : 1;
  const ticks: number[] = [];
  for (let t = Math.ceil(lo); t <= Math.floor(hi); t++) ticks.push(t);
  const seen = new Map<number, number>();
  return (
    <div ref={ref} style={{ width: "100%" }}>
      <svg class="strip" width={W} height={H} viewBox={`0 0 ${W} ${H}`} role="img" aria-label={label}>
        <line x1={pad} x2={W - pad} y1={26} y2={26} stroke="var(--divider-strong)" />
        {ticks.map((t) => (
          <g key={t}>
            <line x1={x(t)} x2={x(t)} y1={23} y2={29} stroke="var(--divider-strong)" />
            {(t - Math.ceil(lo)) % every === 0 && (
              <text x={x(t)} y={44} font-size="11" text-anchor="middle" fill="var(--secondary-text-color)">
                {hoursToClock(t)}
              </text>
            )}
          </g>
        ))}
        {values.map((v, i) => {
          const k = Math.round(v * 12);
          const n = seen.get(k) ?? 0;
          seen.set(k, n + 1);
          return <circle key={i} cx={x(v)} cy={20 - n * 5} r={3.6} fill="var(--primary-ui)" fill-opacity="0.65" />;
        })}
        {est != null && (
          <line
            x1={x(est)}
            x2={x(est)}
            y1={4}
            y2={32}
            stroke={learned ? "var(--primary-text-color)" : "var(--secondary-text-color)"}
            stroke-width="2.5"
            stroke-dasharray={learned ? undefined : "3 2"}
          />
        )}
      </svg>
    </div>
  );
}

/** Median with a p20-p80 band and the observed values. */
export function RangeBar(
  { median, p20, p80, values, lo = 12, hi = 24, label }: {
    median: number;
    p20: number;
    p80: number;
    values: number[];
    lo?: number;
    hi?: number;
    label: string;
  },
) {
  const [ref, w] = useWidth<HTMLDivElement>();
  const W = Math.max(160, w || 260), H = 42, pad = 18;
  const x = (v: number) => pad + ((Math.min(hi, Math.max(lo, v)) - lo) / (hi - lo)) * (W - 2 * pad);
  const step = (W - 2 * pad) / (hi - lo) < 14 ? 4 : 2;
  const ticks: number[] = [];
  for (let t = lo; t <= hi; t += step) ticks.push(t);
  return (
    <div ref={ref} style={{ width: "100%" }}>
      <svg class="strip" width={W} height={H} viewBox={`0 0 ${W} ${H}`} role="img" aria-label={label}>
        <line x1={pad} x2={W - pad} y1={17} y2={17} stroke="var(--divider-strong)" />
        <rect
          x={x(p20)}
          y={10}
          width={Math.max(3, x(p80) - x(p20))}
          height={14}
          rx={7}
          fill="var(--primary-tint)"
          stroke="var(--primary-ui)"
        />
        {values.map((v, i) => <circle key={i} cx={x(v)} cy={17} r={3} fill="var(--primary-ui)" fill-opacity="0.7" />)}
        <line x1={x(median)} x2={x(median)} y1={4} y2={30} stroke="var(--primary-text-color)" stroke-width="2.5" />
        {ticks.map((t) => (
          <text key={t} x={x(t)} y={40} font-size="11" text-anchor="middle" fill="var(--secondary-text-color)">
            {t}시
          </text>
        ))}
      </svg>
    </div>
  );
}

/** Discomfort (lower is better) vs monthly bill; the chosen point is highlighted. */
export function Pareto(
  { points, kneeLabel, label }: { points: ParetoPoint[]; kneeLabel?: string | null; label: string },
) {
  const [ref, w] = useWidth<HTMLDivElement>();
  if (!points.length) return <div ref={ref} class="secondary small">아직 계산한 결과가 없어요.</div>;
  const W = Math.max(280, w || 320), H = 240;
  const L = 58, R = 70, T = 20, B = 40;
  const xs = points.map((p) => p.cost_month), ys = points.map((p) => p.discomfort);
  let x0 = Math.min(...xs), x1 = Math.max(...xs);
  const ylo = Math.min(...ys), yhi = Math.max(...ys);
  const ypad = Math.max(0.1, (yhi - ylo) * 0.15);
  const y0 = Math.max(0, ylo - ypad);
  let y1 = yhi + ypad;
  if (x1 - x0 < 1) {
    x0 -= 1000;
    x1 += 1000;
  }
  if (y1 - y0 < 0.1) y1 += 1;
  const px = (v: number) => L + ((v - x0) / (x1 - x0)) * (W - L - R);
  const py = (v: number) => T + (1 - (v - y0) / (y1 - y0)) * (H - T - B);
  const sorted = [...points].sort((a, b) => a.cost_month - b.cost_month);
  const front: ParetoPoint[] = [];
  if (points.some((p) => p.on_frontier != null)) {
    front.push(...sorted.filter((p) => p.on_frontier));
  } else {
    let best = Infinity;
    for (const p of sorted) {
      if (p.discomfort < best) {
        front.push(p);
        best = p.discomfort;
      }
    }
  }
  // highlight exactly one point: an explicit knee flag, else the cheapest point with the label
  const kneePoint = points.find((p) => p.knee === true) ??
    [...points].filter((p) => kneeLabel != null && p.label === kneeLabel).sort((a, b) =>
      a.cost_month - b.cost_month
    )[0];
  const isKnee = (p: ParetoPoint) => p === kneePoint;
  const dense = points.length > 20;
  const xt = [x0, (x0 + x1) / 2, x1];
  const yt = [y0, (y0 + y1) / 2, y1];
  const midY = (T + H - B) / 2;
  return (
    <div ref={ref} style={{ width: "100%" }}>
      <svg width={W} height={H} viewBox={`0 0 ${W} ${H}`} role="img" aria-label={label}>
        {yt.map((v) => (
          <g key={`y${v}`}>
            <line x1={L} x2={W - R} y1={py(v)} y2={py(v)} stroke="var(--divider-color)" />
            <text x={L - 6} y={py(v) + 4} font-size="11" text-anchor="end" fill="var(--secondary-text-color)">
              {v.toFixed(1)}
            </text>
          </g>
        ))}
        {xt.map((v) => (
          <text
            key={`x${v}`}
            x={px(v)}
            y={H - 22}
            font-size="11"
            text-anchor="middle"
            fill="var(--secondary-text-color)"
          >
            {wonPlain(v)}
          </text>
        ))}
        <text x={(L + W - R) / 2} y={H - 4} font-size="12" text-anchor="middle" fill="var(--secondary-text-color)">
          한 달 전기요금 (7·8월 평균)
        </text>
        <text
          x={14}
          y={midY}
          font-size="12"
          text-anchor="middle"
          fill="var(--secondary-text-color)"
          transform={`rotate(-90 14 ${midY})`}
        >
          불편함 (낮을수록 쾌적)
        </text>
        <polyline
          fill="none"
          stroke="var(--cool-color)"
          stroke-width="1.5"
          stroke-dasharray="4 3"
          points={front.map((p) => `${px(p.cost_month)},${py(p.discomfort)}`).join(" ")}
        />
        {points.map((p) => {
          const k = isKnee(p);
          const right = px(p.cost_month) > W - R - 60;
          return (
            <g key={p.label}>
              <circle
                cx={px(p.cost_month)}
                cy={py(p.discomfort)}
                r={k ? 7 : dense ? 3.5 : 5}
                fill={k
                  ? "var(--cool-color)"
                  : p.noticeable > 0
                  ? "var(--warning-color)"
                  : "var(--card-background-color)"}
                stroke={p.noticeable > 0 && !k ? "var(--warning-text)" : "var(--cool-text)"}
                stroke-width="2"
              >
                <title>
                  {`${p.label}: 한 달 ${wonPlain(p.cost_month)}, 불편함 ${
                    p.discomfort.toFixed(2)
                  }, 가족이 느낄 변화 월 ${p.noticeable}건`}
                </title>
              </circle>
              {(k || points.length <= 8) && (k ? true : p.label.length <= 18) && (
                <text
                  x={px(p.cost_month) + (right ? -10 : 10)}
                  y={py(p.discomfort) - 9}
                  font-size="12"
                  text-anchor={right ? "end" : "start"}
                  fill={k ? "var(--cool-text)" : "var(--primary-text-color)"}
                  font-weight={k ? "500" : "400"}
                >
                  {k ? "고른 방식" : p.label}
                </text>
              )}
            </g>
          );
        })}
      </svg>
      <div class="band-legend">
        <span>● 파란 채움 = 고른 방식</span>
        <span>● 주황 = 가족이 느낄 변화가 있는 방식</span>
        <span>점선 = 더 싸면서 더 쾌적한 대안이 없는 방식들</span>
      </div>
    </div>
  );
}
