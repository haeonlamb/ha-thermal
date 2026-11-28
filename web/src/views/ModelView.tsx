import { useState } from "preact/hooks";
import type { AppState, CoolingModel, CoolingRoom, Model, ModelRoom, MonthSaving, Validation } from "../types.ts";
import { api } from "../api.ts";
import { useLoad } from "../hooks.ts";
import { Button, Card, Chip, Confirm, Empty, ErrorBox, Segmented, Stat, toast } from "../components/ui.tsx";
import { CardsSkeleton } from "../components/Skeleton.tsx";
import { Pareto } from "../components/plots.tsx";
import { Icon } from "../components/icons.tsx";
import { CHANNEL_KO, dateTime, modelKind, num, ruleText, when, wonPlain } from "../util.ts";

const DERIVED: { key: keyof ModelRoom["derived"]; label: string; digits: number; unit: string }[] = [
  { key: "tau_fast_h", label: "공기가 반응하는 시간", digits: 1, unit: "시간" },
  { key: "tau_slow_h", label: "바닥이 반응하는 시간", digits: 0, unit: "시간" },
  { key: "heatup_c_per_h", label: "난방하면 한 시간에 오르는 온도", digits: 1, unit: "°" },
  { key: "equilibrium_0c", label: "바깥 0°에서 난방 없이 머무는 온도", digits: 1, unit: "°" },
];

function Bars({ v }: { v: Validation }) {
  const rows: [string, number | null, number | null][] = [
    ["1시간 앞", v.rmse_1h, v.persistence_1h],
    ["6시간 앞", v.rmse_6h, v.persistence_6h],
  ];
  const max = Math.max(0.1, ...rows.flatMap((r) => [r[1] ?? 0, r[2] ?? 0]));
  const pct = (x: number | null) => `${((x ?? 0) / max) * 100}%`;
  return (
    <figure style={{ margin: 0 }}>
      <div class="bars">
        {rows.map(([lbl, m, p]) => (
          <div key={lbl} class="stack" style={{ gap: "4px" }}>
            <div class="bar">
              <span class="secondary">{lbl} · 모델</span>
              <span class="track">
                <span class="fill" style={{ width: pct(m) }} />
              </span>
              <span class="num">{num(m, 2)}°</span>
            </div>
            <div class="bar">
              <span class="secondary">{lbl} · 단순 예측</span>
              <span class="track">
                <span class="fill alt" style={{ width: pct(p) }} />
              </span>
              <span class="num">{num(p, 2)}°</span>
            </div>
          </div>
        ))}
      </div>
      <figcaption class="secondary xs" style={{ marginTop: "6px" }}>
        평균 오차 (짧을수록 정확)
        {v.fold ? ` · 검증 기간: ${v.fold}` : ""}
        {v.channel ? ` · 기준 센서: ${CHANNEL_KO[v.channel] ?? v.channel}` : ""}
      </figcaption>
    </figure>
  );
}

function RoomModel({ r }: { r: ModelRoom }) {
  return (
    <Card labelId={`mdl-${r.room}`} title={`${r.name} · ${modelKind(r.kind)}`}>
      <div class="stack">
        <div class="kv">
          {DERIVED.map((d) => (
            <div key={d.key}>
              <div class="k">{d.label}</div>
              <div class="v">{num(r.derived[d.key] ?? null, d.digits, d.unit)}</div>
            </div>
          ))}
        </div>
        {r.validation ? <Bars v={r.validation} /> : <div class="secondary small">검증 결과가 아직 없어요.</div>}
        <details>
          <summary>모델 내부 값 {Object.keys(r.params).length}개 (전문가용)</summary>
          <div class="kv" style={{ marginTop: "8px" }}>
            {Object.entries(r.params).map(([k, v]) => (
              <div key={k}>
                <div class="k code">{k}</div>
                <div class="v">{num(v, Math.abs(v) >= 10 ? 1 : 3)}</div>
              </div>
            ))}
          </div>
        </details>
        {r.history.length > 0 && (
          <div class="scroll-x">
            <table class="table">
              <caption class="sr-only">{r.name} 재학습 이력</caption>
              <thead>
                <tr>
                  <th scope="col">다시 학습한 날</th>
                  <th scope="col">결과</th>
                  <th scope="col">이전 평균 오차</th>
                  <th scope="col">새 평균 오차</th>
                </tr>
              </thead>
              <tbody>
                {[...r.history].reverse().slice(0, 6).map((h) => (
                  <tr key={h.ts}>
                    <td class="secondary">{dateTime(h.ts)}</td>
                    <td>{h.accepted ? <Chip tone="ok">새 모델 채택</Chip> : <Chip tone="muted">기존 유지</Chip>}</td>
                    <td>{num(h.rmse_old, 2)}°</td>
                    <td>{num(h.rmse_new, 2)}°</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </div>
    </Card>
  );
}

const MONTHS: Record<string, string> = { jun: "6월", jul: "7월", aug: "8월", sep: "9월" };

function isSaving(v: unknown): v is MonthSaving {
  return v != null && typeof v === "object" && "won_saved" in v;
}

/** A coefficient of determination (R²) as "how much of the change it explains", in percent. */
function pct(r2: number | null): string {
  return r2 == null || !Number.isFinite(r2) ? "–" : `${Math.round(Math.max(0, r2) * 100)}%`;
}

function CoolingRoomsTable({ rooms }: { rooms: CoolingRoom[] }) {
  return (
    <div class="scroll-x">
      <table class="table">
        <caption class="sr-only">방별 냉방 모델</caption>
        <thead>
          <tr>
            <th scope="col">방</th>
            <th scope="col">켠 시간</th>
            <th scope="col">평소 설정</th>
            <th scope="col">한 시간에 내리는 온도</th>
            <th scope="col">1° 낮추는 전력 (1시간)</th>
            <th scope="col">1시간 변화 설명력</th>
            <th scope="col">하루 앞 예측 오차</th>
            <th scope="col">무풍</th>
          </tr>
        </thead>
        <tbody>
          {rooms.map((r) => (
            <tr key={r.room}>
              <td class="wrap">{r.name}</td>
              <td>{r.on_hours != null ? `${num(r.on_hours, 0)}시간` : "–"}</td>
              <td>{r.setpoint_median != null ? `${num(r.setpoint_median, 0)}°` : "–"}</td>
              <td>{r.pulldown_c_per_h != null ? `${num(r.pulldown_c_per_h, 1)}°` : "–"}</td>
              <td>{r.kwh_per_c_hour != null ? `${num(r.kwh_per_c_hour, 2)} kWh` : "–"}</td>
              <td>{pct(r.validation?.r2 ?? r.gain?.r2 ?? null)}</td>
              <td>
                {r.validation?.rmse_c != null ? `${num(r.validation.rmse_c, 1)}°` : "–"}
                {r.validation?.persistence_rmse_c != null
                  ? ` (단순 예측 ${num(r.validation.persistence_rmse_c, 1)}°)`
                  : ""}
              </td>
              <td>{r.has_wind_free == null ? "–" : r.has_wind_free ? "있음" : "없음"}</td>
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

function CoolingSection({ c }: { c: CoolingModel | null }) {
  const [scope, setScope] = useState("house");
  if (!c) return <Empty icon="snow">냉방 분석 결과가 아직 없어요. 여름 기록을 분석하면 여기에 나와요.</Empty>;
  const roomKeys = Object.keys(c.pareto?.rooms ?? {});
  const nameOf = (id: string) => c.rooms.find((r) => r.room === id)?.name ?? id;
  const pts = scope === "house" ? c.pareto?.house ?? [] : c.pareto?.rooms[scope] ?? [];
  const order = Object.keys(MONTHS);
  const months = Object.entries(c.summary ?? {})
    .filter((e): e is [string, MonthSaving] => isSaving(e[1]))
    .sort((a, b) => order.indexOf(a[0]) - order.indexOf(b[0]));
  const chosen = c.pareto?.chosen ?? null;
  const knee = c.pareto?.knee ?? null;
  const marginal = c.tariff?.marginal_krw_per_kwh?.[0];
  const loop = c.energy_model?.closed_loop_validation?.months ?? [];
  return (
    <div class="stack">
      {c.period && (
        <p class="hint" style={{ margin: 0 }}>
          분석 기간 {c.period.from} – {c.period.to}
          {c.period.hours != null ? ` (${num(c.period.hours, 0)}시간)` : ""}
          {c.mc_runs != null ? ` · 귀가·잠드는 시각을 바꿔 본 여름 ${c.mc_runs}가지` : ""}
          {c.tariff?.month_kwh_baseline != null
            ? ` · 에어컨 외 전기 월 ${num(c.tariff.month_kwh_baseline, 0)} kWh를 더해 누진 구간 계산`
            : ""}
          {marginal != null ? ` · 1 kWh 더 쓸 때 약 ${num(marginal, 0)}원` : ""}
        </p>
      )}
      <div class="stats">
        {months.map(([m, v]) => (
          <Stat
            key={m}
            label={`${MONTHS[m] ?? m}에 아끼는 돈 (예상)`}
            value={v.won_saved != null ? wonPlain(v.won_saved) : "–"}
            sub={`${num(v.kwh_saved, 0)} kWh${v.ci ? ` · 대개 ${wonPlain(v.ci[0])}–${wonPlain(v.ci[1])}` : ""}${
              v.baseline_bill != null ? ` · 지금 요금 ${wonPlain(v.baseline_bill)}` : ""
            }`}
            tone="ok"
          />
        ))}
        {c.energy_model && (
          <Stat
            label="전력 계산이 설명하는 정도"
            value={pct(c.energy_model.r2 ?? null)}
            sub={c.energy_model.holdout_r2 != null ? `학습에 안 쓴 기간 ${pct(c.energy_model.holdout_r2)}` : undefined}
          />
        )}
      </div>
      {(chosen || knee) && (
        <Card labelId="cool-pick" title="고른 방식">
          <div class="stack" style={{ gap: "6px" }}>
            {chosen && (
              <div>
                <Chip tone="info">선택</Chip> <b>{chosen.label}</b>
                <span class="secondary small">{` · 한 달 ${wonPlain(chosen.cost_month)}`}</span>
              </div>
            )}
            {knee && knee.label !== chosen?.label && (
              <div>
                <Chip tone="muted">비용 대비 효과가 가장 큰 곳</Chip> {knee.label}
                <span class="secondary small">{` · 한 달 ${wonPlain(knee.cost_month)}`}</span>
              </div>
            )}
            {chosen?.rule && <p class="hint" style={{ margin: 0 }}>고른 기준: {chosen.rule}</p>}
          </div>
        </Card>
      )}
      {c.pareto && (
        <Card labelId="pareto" title="요금과 쾌적의 균형">
          {roomKeys.length > 0 && (
            <div style={{ marginBottom: "10px" }}>
              <Segmented
                label="범위"
                value={scope}
                onChange={setScope}
                options={[
                  { value: "house", label: "집 전체" },
                  ...roomKeys.map((k) => ({ value: k, label: nameOf(k) })),
                ]}
              />
            </div>
          )}
          <Pareto
            points={pts}
            kneeLabel={scope === "house" ? (chosen?.label ?? knee?.label ?? null) : null}
            label={`${scope === "house" ? "집 전체" : nameOf(scope)} 냉방 방식 ${pts.length}가지의 한 달 요금과 불편함`}
          />
        </Card>
      )}
      <Card labelId="cool-rooms" title="방별 냉방 모델">
        <CoolingRoomsTable rooms={c.rooms} />
      </Card>
      {loop.length > 0 && (
        <Card labelId="cool-loop" title="월별 에어컨 전력: 실제와 계산 비교">
          <div class="scroll-x">
            <table class="table">
              <thead>
                <tr>
                  <th scope="col">월</th>
                  <th scope="col">실제 kWh</th>
                  <th scope="col">계산 kWh</th>
                </tr>
              </thead>
              <tbody>
                {loop.map((mo) => (
                  <tr key={mo.month}>
                    <td>{mo.month}</td>
                    <td>{num(mo.actual_kwh, 1)}</td>
                    <td>{num(mo.sim_kwh, 1)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
          {c.energy_model?.note && <p class="hint" style={{ margin: "8px 0 0" }}>{c.energy_model.note}</p>}
        </Card>
      )}
      {(c.limits?.length ?? 0) > 0 && (
        <details>
          <summary>분석의 한계 {c.limits?.length}가지</summary>
          <ul class="effects">
            {(c.limits ?? []).map((l) => <li key={l} class="small">{l}</li>)}
          </ul>
        </details>
      )}
    </div>
  );
}

type Ask = { kind: "refit" } | { kind: "rollback"; id: string; note: string };

export function ModelView({ s, onState }: { s: AppState; onState: (s: AppState) => void }) {
  const m = useLoad<Model>(() => api.model());
  const [ask, setAsk] = useState<Ask | null>(null);
  const [busy, setBusy] = useState(false);
  const act = async () => {
    const a = ask;
    setAsk(null);
    if (!a) return;
    setBusy(true);
    try {
      if (a.kind === "refit") {
        onState(await api.refit());
        toast("다시 학습을 시작했어요. 몇 시간 걸릴 수 있어요.", "info");
      } else {
        onState(await api.rollback(a.id));
        toast("고른 버전으로 되돌렸어요", "ok");
      }
      m.reload();
    } catch (e) {
      toast(`실패했어요: ${(e as Error).message}`, "bad");
    } finally {
      setBusy(false);
    }
  };
  if (!m.data) return m.error ? <ErrorBox error={m.error} onRetry={m.reload} /> : <CardsSkeleton n={4} lines={5} />;
  const h = m.data.heating;
  const sim = h.simulation;
  return (
    <div class="fade">
      {m.error && <ErrorBox error={m.error} onRetry={m.reload} />}
      <div class="section-title">
        <Icon name="flame" size={16} />
        <h2 class="section-h">난방 열모델</h2>
        <span class="grow" />
        <Button kind="text" icon="refresh" onClick={m.reload} busy={m.loading}>새로고침</Button>
      </div>
      <div class="grid grid-2">
        <Card labelId="refit" title="매달 다시 학습">
          <div class="stack">
            <div class="stats">
              <Stat label="마지막으로 학습한 때" value={h.last_refit ? when(h.last_refit, s.now) : "아직 없음"} />
              <Stat label="다음 예정" value={h.next_refit ? when(h.next_refit, s.now) : "–"} />
            </div>
            <div class="row-wrap">
              {h.running
                ? <Chip tone="info" icon="refresh">학습 중</Chip>
                : (
                  <Button kind="primary" icon="refresh" busy={busy} onClick={() => setAsk({ kind: "refit" })}>
                    지금 다시 학습
                  </Button>
                )}
            </div>
            <p class="hint" style={{ margin: 0 }}>
              최근 기록으로 모델을 다시 맞추고, 예측이 더 정확해질 때만 새 모델을 써요. 그다음 허용 범위 안에서 조절
              규칙도 다시 맞춰요.
              {h.rule ? ` 기록으로 본 월패드 동작: ${ruleText(h.rule)}.` : ""}
            </p>
          </div>
        </Card>
        <Card labelId="sim" title="미리 돌려 본 결과">
          {sim
            ? (
              <div class="stack">
                <p class="hint" style={{ margin: 0 }}>
                  같은 조절 규칙을 기록한 날들에 그대로 적용해 본 결과예요. ‘불편’은 가족이 알아챌 만한 순간(깨어 있는데
                  추움, 일어났는데 덜 따뜻함, 설정이 자주 바뀜 등)을 세요.
                </p>
                <div class="stats">
                  <Stat
                    label="기록한 날들 그대로"
                    value={`불편 ${num(sim.history_events, 0)}건`}
                    sub="기록 기간 전체"
                    tone={sim.history_events === 0 ? "ok" : "warn"}
                  />
                  <Stat
                    label="같은 날들이 −10° 한파라면"
                    value={`불편 ${num(sim.cold_snap_events, 0)}건`}
                    sub="기록 기간 전체"
                  />
                  {sim.severe_cold_events != null && (
                    <Stat
                      label="−15° 강추위에 바람까지"
                      value={`불편 ${num(sim.severe_cold_events, 0)}건`}
                      sub="기록 기간 전체"
                    />
                  )}
                  <Stat
                    label="생활이 들쭉날쭉한 주"
                    value={`주 ${num(sim.mc_p95_per_week, 1)}건`}
                    sub={`20주 중 가장 나쁜 1주 수준${sim.mc_mean != null ? ` · 보통 ${num(sim.mc_mean, 1)}건` : ""}`}
                  />
                  <Stat label="하루 설정 변경" value={`${num(sim.cmds_per_day, 1)}번`} sub="방 전체 합" />
                  {sim.guard_rejects != null && (
                    <Stat
                      label="안전 규칙이 막은 명령"
                      value={`${num(sim.guard_rejects, 0)}건`}
                      tone={sim.guard_rejects === 0 ? "ok" : "warn"}
                    />
                  )}
                </div>
                {sim.note && <p class="hint" style={{ margin: 0 }}>{sim.note}</p>}
                {h.policy?.summary && <p class="hint" style={{ margin: 0 }}>지금 규칙: {h.policy.summary}</p>}
              </div>
            )
            : <div class="secondary small">아직 결과가 없어요.</div>}
        </Card>
      </div>

      {h.policy && h.policy.versions.length > 0 && (
        <>
          <h2 class="section-title">
            <Icon name="list" size={16} />모델·규칙 버전
          </h2>
          <Card>
            <ul style={{ listStyle: "none", padding: 0, margin: 0 }}>
              {[...h.policy.versions].reverse().map((v) => (
                <li class="list-row" key={v.id}>
                  <span class="secondary num" style={{ width: "96px" }}>{dateTime(v.ts)}</span>
                  <span class="grow">{v.note}</span>
                  {v.current
                    ? <Chip tone="ok">사용 중</Chip>
                    : (
                      <Button kind="text" onClick={() => setAsk({ kind: "rollback", id: v.id, note: v.note })}>
                        되돌리기
                      </Button>
                    )}
                </li>
              ))}
            </ul>
          </Card>
        </>
      )}

      {(h.refit_log?.length ?? 0) > 0 && (
        <details style={{ marginTop: "12px" }}>
          <summary>다시 학습한 기록 {h.refit_log?.length}건</summary>
          <Card>
            <ul style={{ listStyle: "none", padding: 0, margin: 0 }}>
              {[...(h.refit_log ?? [])].reverse().slice(0, 20).map((e) => (
                <li class="list-row" key={`${e.ts}-${e.text}`}>
                  <span class="secondary num" style={{ width: "96px" }}>{dateTime(e.ts)}</span>
                  <span class="grow">{e.text}</span>
                  {e.ok === false && <Chip tone="bad">실패</Chip>}
                </li>
              ))}
            </ul>
          </Card>
        </details>
      )}

      <h2 class="section-title">
        <Icon name="cube" size={16} />방별 모델
      </h2>
      <p class="hint">
        막대는 학습에 쓰지 않은 기간의 방 온도를 1시간·6시간 앞서 맞혀 본 평균 오차예요. ‘단순 예측’은 지금 온도가
        그대로 간다고 본 것으로, 모델 막대가 더 짧으면 모델이 더 잘 맞히는 거예요.
      </p>
      {h.rooms.length === 0 ? <Empty icon="cube">아직 맞춘 모델이 없어요.</Empty> : (
        <div class="grid grid-2">
          {h.rooms.map((r) => <RoomModel key={r.room} r={r} />)}
        </div>
      )}

      <h2 class="section-title">
        <Icon name="snow" size={16} />냉방 분석 (여름 기록)
      </h2>
      <CoolingSection c={m.data.cooling} />

      <Confirm
        open={ask !== null}
        title={ask?.kind === "rollback" ? "이 버전으로 되돌릴까요?" : "지금 다시 학습할까요?"}
        body={ask?.kind === "rollback"
          ? `“${ask.note}” 버전의 모델과 규칙으로 바꿔요. 지금 버전은 목록에 남아요.`
          : "Home Assistant 기록을 가져와 모델을 다시 맞춰요. 천천히 실행되고, 그동안에도 조절은 계속해요."}
        confirm={ask?.kind === "rollback" ? "되돌리기" : "시작"}
        onConfirm={act}
        onCancel={() => setAsk(null)}
      />
    </div>
  );
}
