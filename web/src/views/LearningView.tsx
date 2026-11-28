import type { AppState, ArrivalDist, Dist, Learning, SleepLearn } from "../types.ts";
import { api } from "../api.ts";
import { useLoad } from "../hooks.ts";
import { Button, Card, Chip, Empty, ErrorBox } from "../components/ui.tsx";
import { CardsSkeleton } from "../components/Skeleton.tsx";
import { RangeBar, Strip } from "../components/plots.tsx";
import { Icon } from "../components/icons.tsx";
import { dateTime, hoursToClock } from "../util.ts";

function clockToHours(s: string | null, onset: boolean): number | null {
  const m = s ? /^(\d{1,2}):(\d{2})$/.exec(s) : null;
  if (!m?.[1] || !m[2]) return null;
  const h = Number(m[1]) + Number(m[2]) / 60;
  return onset && h < 12 ? h + 24 : h;
}

function DistRow({ label, what, d, onset }: { label: string; what: string; d: Dist | null; onset: boolean }) {
  if (!d) {
    return (
      <div class="dist-row">
        <span class="dist-label">{label}</span>
        <span class="secondary small">기록 없음</span>
      </div>
    );
  }
  const lo = onset ? 20 : 4, hi = onset ? 28 : 11;
  const values = d.values.map((v) => (onset && v < 12 ? v + 24 : v));
  const summary = `${label} ${what}: 보통 ${d.est ?? "없음"}, ${d.values.length}번 기록, ${
    d.learned ? "학습됨" : "기본값 사용"
  }`;
  return (
    <div class="dist-row">
      <div>
        <div class="dist-label">{label}</div>
        <div class="est">{d.est ?? "–"}</div>
        <Chip tone={d.learned ? "ok" : "muted"}>{d.learned ? "학습됨" : "기본값"}</Chip>
      </div>
      <div>
        <Strip values={values} est={clockToHours(d.est, onset)} lo={lo} hi={hi} learned={d.learned} label={summary} />
        <div class="secondary xs">
          {d.values.length === 0
            ? "기록 없음 · 기본값 사용"
            : d.n === d.values.length
            ? `${d.values.length}번 기록 · 모두 사용`
            : `${d.values.length}번 중 ${d.n}번 사용`}
        </div>
      </div>
    </div>
  );
}

const EV_KO: Record<string, string> = { onset: "잠듦", wake: "일어남", retract: "취소 (다시 깸)" };

function SleepCard({ r }: { r: SleepLearn }) {
  return (
    <Card labelId={`sl-${r.room}`} title={r.person ? `${r.name} · ${r.person}` : r.name}>
      <div class="stack" style={{ gap: "2px" }}>
        <div class="numlabel">잠드는 시각</div>
        <DistRow label="평일 밤" what="잠드는 시각" d={r.onset.weekday} onset />
        <DistRow label="주말 밤" what="잠드는 시각" d={r.onset.weekend} onset />
        <div class="numlabel" style={{ marginTop: "8px" }}>일어나는 시각</div>
        <DistRow label="평일" what="일어나는 시각" d={r.wake.weekday} onset={false} />
        <DistRow label="주말" what="일어나는 시각" d={r.wake.weekend} onset={false} />
      </div>
      {r.events.length > 0 && (
        <details>
          <summary>최근 기록 {r.events.length}건</summary>
          <ul class="evlist" style={{ listStyle: "none", padding: 0, margin: 0 }}>
            {[...r.events].reverse().slice(0, 30).map((e) => (
              <li class="list-row" key={`${e.ts}-${e.kind}`}>
                <span class="secondary num" style={{ width: "92px" }}>{dateTime(e.ts)}</span>
                <span class="grow">{EV_KO[e.kind] ?? e.kind}</span>
                <span class="num">{hoursToClock(e.value)}</span>
              </li>
            ))}
          </ul>
        </details>
      )}
    </Card>
  );
}

function ArrivalRow({ label, name, v }: { label: string; name: string; v: ArrivalDist | null }) {
  return (
    <div class="dist-row">
      <div>
        <div class="dist-label">{label}</div>
        <div class="est">{v ? hoursToClock(v.median) : "–"}</div>
      </div>
      {v
        ? (
          <div>
            <RangeBar
              median={v.median}
              p20={v.p20}
              p80={v.p80}
              values={v.values}
              label={`${name} ${label} 귀가: 보통 ${hoursToClock(v.median)}, 대개 ${hoursToClock(v.p20)}–${
                hoursToClock(v.p80)
              }, ${v.n}번 기록`}
            />
            <div class="secondary xs">대개 {hoursToClock(v.p20)}–{hoursToClock(v.p80)} 사이 · {v.n}번 기록</div>
          </div>
        )
        : <span class="secondary small">아직 기록이 부족해요 (3번 이상 필요)</span>}
    </div>
  );
}

/** Presence is summarised for the household only: no per-person signal, source or trust. */
function presenceLine(s: AppState): string {
  if (s.persons.length === 0) return "재실을 판단할 가족이 설정되지 않았어요.";
  return s.persons.some((p) => p.state === "unknown")
    ? "지금은 확인 중인 가족이 있어서, 그 가족의 방은 조절을 미루고 있어요."
    : "지금은 모든 가족의 재실이 확실해요.";
}

export function LearningView({ s }: { s: AppState }) {
  const l = useLoad<Learning>(() => api.learning());
  if (!l.data) return l.error ? <ErrorBox error={l.error} onRetry={l.reload} /> : <CardsSkeleton n={2} lines={5} />;
  const d = l.data;
  return (
    <div class="fade">
      {l.error && <ErrorBox error={l.error} onRetry={l.reload} />}
      <div class="section-title">
        <Icon name="moon" size={16} />
        <h2 class="section-h">잠드는 시각과 일어나는 시각</h2>
        <span class="grow" />
        <Button kind="text" icon="refresh" onClick={l.reload} busy={l.loading}>새로고침</Button>
      </div>
      <p class="hint">
        사람이 직접 끈 조명·PC로만 배워요(자동화가 끈 조명은 빼요). 최근 7번을 평일 밤과 주말(금·토) 밤으로 나눠 보고,
        평소와 1시간 30분 넘게 다른 날은 빼요. 3번이 안 되면 기본값을 써요.
      </p>
      {d.sleep.length === 0 ? <Empty icon="moon">잠자는 방이 설정되지 않았어요.</Empty> : (
        <div class="grid grid-2">
          {d.sleep.map((r) => <SleepCard key={r.room} r={r} />)}
        </div>
      )}

      <h2 class="section-title">
        <Icon name="home" size={16} />귀가 시각
      </h2>
      {d.arrival.length === 0 ? <Empty icon="home">아직 배운 귀가 시각이 없어요.</Empty> : (
        <div class="grid grid-2">
          {d.arrival.map((a) => (
            <Card key={a.person} labelId={`ar-${a.person}`} title={a.name}>
              <ArrivalRow label="평일" name={a.name} v={a.weekday} />
              <ArrivalRow label="주말" name={a.name} v={a.weekend} />
            </Card>
          ))}
        </div>
      )}

      <h2 class="section-title">
        <Icon name="wifi" size={16} />재실 판단
      </h2>
      <Card>
        <p class="presence-now">{presenceLine(s)}</p>
        <p class="hint" style={{ margin: 0 }}>
          휴대폰 Wi-Fi, 위치 구역(집/외출), 공유기 접속으로 집에 있는지만 판단해요. 재실이 불확실하면 조절을 미뤄요.
          위치 좌표와 배터리는 읽지도 보여 주지도 않아요.
        </p>
      </Card>
    </div>
  );
}
