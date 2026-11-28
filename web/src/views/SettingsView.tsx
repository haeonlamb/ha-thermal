import { useEffect, useMemo, useRef, useState } from "preact/hooks";
import type { CoolMode, CoolRoomSettings, HeatRoomSettings, Settings, TariffSettings } from "../types.ts";
import { api } from "../api.ts";
import { useLoad } from "../hooks.ts";
import {
  Button,
  Card,
  Chip,
  Dialog,
  Empty,
  ErrorBox,
  Field,
  NumberInput,
  Segmented,
  toast,
  Toggle,
} from "../components/ui.tsx";
import { CardsSkeleton } from "../components/Skeleton.tsx";
import { Icon } from "../components/icons.tsx";
import { COOL_MODE_KO, cx, variantDetail } from "../util.ts";
import {
  checkRoom,
  comfortText,
  costText,
  describeChanges,
  errorCount,
  type Errors,
  MODE_EFFECT,
  noticeText,
  tradeoffText,
} from "./settingsModel.ts";

const clone = <T,>(v: T): T => JSON.parse(JSON.stringify(v)) as T;
const MODES: CoolMode[] = ["off", "assist", "auto"];

function BandBar({ r, safe }: { r: HeatRoomSettings; safe: [number, number] }) {
  const [lo, hi] = safe;
  const pos = (v: number) => `${((Math.min(hi, Math.max(lo, v)) - lo) / (hi - lo)) * 100}%`;
  const span = (a: number, b: number) => `${(Math.max(0, Math.min(hi, b) - Math.max(lo, a)) / (hi - lo)) * 100}%`;
  const ticks: number[] = [];
  for (let t = lo; t <= hi; t++) ticks.push(t);
  return (
    <div class="bandbar" aria-hidden="true">
      <div class="rail" />
      <div class="band" style={{ left: pos(r.band[0]), width: span(r.band[0], r.band[1]) }} />
      {r.sleep_band && (
        <div class="band sleep" style={{ left: pos(r.sleep_band[0]), width: span(r.sleep_band[0], r.sleep_band[1]) }} />
      )}
      <div class="pin awake" style={{ left: pos(r.awake) }} />
      <div class="pin idle" style={{ left: pos(r.idle) }} />
      <div class="pin deep" style={{ left: pos(r.deep) }} />
      {ticks.filter((t) => hi - lo <= 10 || t % 2 === 0).map((t) => (
        <span key={t} class="tick" style={{ left: pos(t) }}>{t}</span>
      ))}
    </div>
  );
}

function Pair(
  { id, value, onChange, invalid, label }: {
    id: string;
    value: [number, number];
    onChange: (v: [number, number]) => void;
    invalid: boolean;
    label: string;
  },
) {
  return (
    <span class="row" style={{ gap: "6px" }}>
      <NumberInput
        id={id}
        label={`${label} 최저`}
        width="84px"
        value={value[0]}
        invalid={invalid}
        suffix="°C"
        onChange={(v) => onChange([v ?? NaN, value[1]])}
      />
      <span class="secondary" aria-hidden="true">–</span>
      <NumberInput
        label={`${label} 최고`}
        width="84px"
        value={value[1]}
        invalid={invalid}
        suffix="°C"
        onChange={(v) => onChange([value[0], v ?? NaN])}
      />
    </span>
  );
}

const deg = (v: number) => (Number.isFinite(v) ? `${v}°` : "–");

/** One line per room: the temperatures a family member cares about and the switch state. */
function heatSummary(r: HeatRoomSettings): string {
  const parts = [`평소 ${deg(r.awake)}`];
  if (r.idle !== r.awake) parts.push(`조용할 때 ${deg(r.idle)}`);
  if (r.sleep_room) parts.push(`잘 때 ${deg(r.deep)}`);
  else if (r.deep !== r.awake) parts.push(`밤 ${deg(r.deep)}`);
  parts.push(r.enabled ? "자동 조절 켜짐" : "자동 조절 꺼짐");
  return parts.join(" · ");
}

function HeatRoom(
  { r, safe, check, onChange }: {
    r: HeatRoomSettings;
    safe: [number, number];
    check: { errors: Errors; warnings: Errors };
    onChange: (p: Partial<HeatRoomSettings>) => void;
  },
) {
  const p = `h-${r.room}`;
  const errors = check.errors, warn = check.warnings;
  const nErr = Object.keys(errors).length, nWarn = Object.keys(warn).length;
  const deepLabel = r.sleep_room ? "깊이 잘 때" : "밤에 안 쓸 때";
  return (
    // a room with a problem opens by itself; otherwise the summary line is enough
    <details class="set-room" open={nErr + nWarn > 0 || undefined}>
      <summary class="set-summary">
        <span class="set-title">
          <h3 class="set-name">{r.name}</h3>
          <span class="set-line">{heatSummary(r)}</span>
        </span>
        {nErr > 0 && <Chip tone="bad">고칠 값 {nErr}개</Chip>}
        {nErr === 0 && nWarn > 0 && <Chip tone="warn">확인 필요</Chip>}
      </summary>
      <div class="set-body">
        <div class="set-switch">
          <span aria-hidden="true">이 방 자동 조절</span>
          <Toggle on={r.enabled} label={`${r.name} 자동 조절`} onChange={(v) => onChange({ enabled: v })} />
        </div>
        <div class="set-grid">
          <Field id={`${p}-awake`} label="방을 쓸 때" error={errors.awake} warn={warn.awake}>
            <NumberInput
              id={`${p}-awake`}
              value={r.awake}
              invalid={!!errors.awake}
              suffix="°C"
              onChange={(v) => onChange({ awake: v ?? NaN })}
            />
          </Field>
          <Field
            id={`${p}-idle`}
            label="조용할 때"
            hint="집에 있지만 이 방을 안 쓸 때"
            error={errors.idle}
            warn={warn.idle}
          >
            <NumberInput
              id={`${p}-idle`}
              value={r.idle}
              invalid={!!errors.idle}
              suffix="°C"
              onChange={(v) => onChange({ idle: v ?? NaN })}
            />
          </Field>
          <Field
            id={`${p}-deep`}
            label={deepLabel}
            hint={r.sleep_room ? "일어나기 전에 다시 데워요" : "밤 11시–아침 7시"}
            error={errors.deep}
            warn={warn.deep}
          >
            <NumberInput
              id={`${p}-deep`}
              value={r.deep}
              invalid={!!errors.deep}
              suffix="°C"
              onChange={(v) => onChange({ deep: v ?? NaN })}
            />
          </Field>
          <Field
            id={`${p}-band`}
            label="허용 범위 (깨어 있을 때)"
            hint="재학습도 이 범위 안에서만 바꿔요"
            error={errors.band}
            warn={warn.band}
          >
            <Pair
              id={`${p}-band`}
              label="깨어 있을 때 허용 범위"
              value={r.band}
              invalid={!!errors.band}
              onChange={(v) => onChange({ band: v })}
            />
          </Field>
          {r.sleep_band && (
            <Field id={`${p}-sleep`} label="허용 범위 (잘 때)" error={errors.sleep_band} warn={warn.sleep_band}>
              <Pair
                id={`${p}-sleep`}
                label="잘 때 허용 범위"
                value={r.sleep_band}
                invalid={!!errors.sleep_band}
                onChange={(v) =>
                  onChange({ sleep_band: v })}
              />
            </Field>
          )}
        </div>
        <BandBar r={r} safe={safe} />
        <div class="secondary xs">
          <span class="pinkey awake" />방을 쓸 때 · <span class="pinkey idle" />조용할 때 · <span class="pinkey deep" />
          {r.sleep_room ? "잘 때" : "밤"} · 막대 = 허용 범위
        </div>
      </div>
    </details>
  );
}

function CoolRoom({ r, onMode }: { r: CoolRoomSettings; onMode: (m: CoolMode) => void }) {
  const refs = useRef<(HTMLButtonElement | null)[]>([]);
  const idx = Math.max(0, MODES.indexOf(r.mode));
  const onKey = (e: KeyboardEvent) => {
    const d = e.key === "ArrowRight" || e.key === "ArrowDown"
      ? 1
      : e.key === "ArrowLeft" || e.key === "ArrowUp"
      ? -1
      : 0;
    if (!d) return;
    e.preventDefault();
    const j = (idx + d + MODES.length) % MODES.length;
    const m = MODES[j];
    if (m) onMode(m);
    refs.current[j]?.focus();
  };
  const off = r.tradeoff?.off ?? null;
  return (
    <div class="set-room">
      <div class="set-head">
        <h3 class="set-name" id={`c-${r.room}`}>{r.name}</h3>
        <span class="secondary small">지금: {COOL_MODE_KO[r.mode]}</span>
      </div>
      <div class="trade" role="radiogroup" aria-labelledby={`c-${r.room}`}>
        {MODES.map((m, i) => {
          const t = r.tradeoff?.[m] ?? null;
          const detail = m === "off" ? "" : variantDetail(t);
          return (
            <button
              key={m}
              ref={(el) => {
                refs.current[i] = el;
              }}
              type="button"
              class="trade-cell"
              role="radio"
              aria-checked={r.mode === m}
              tabIndex={r.mode === m ? 0 : -1}
              onKeyDown={onKey}
              aria-label={`${COOL_MODE_KO[m]}: ${MODE_EFFECT[m]} ${tradeoffText(t, off)}`}
              onClick={() => onMode(m)}
            >
              <span class="tm">{COOL_MODE_KO[m]}</span>
              <span class="tdesc">{MODE_EFFECT[m]}</span>
              {detail && <span class="tvar">{detail}</span>}
              {t
                ? (
                  <span class="tnums">
                    <span class="tv">
                      <span>한 달 예상 (올여름 기준)</span>
                      <span class="num">{costText(t)}</span>
                    </span>
                    <span class="tv">
                      <span>덥거나 추운 불편</span>
                      <span class="num">{comfortText(t, off)}</span>
                    </span>
                    <span class="tv">
                      <span>가족이 느낄 변화</span>
                      <span class={cx("num", (t.noticeable ?? 0) > 0 && "text-warn")}>{noticeText(t)}</span>
                    </span>
                  </span>
                )
                : <span class="secondary xs">아직 계산 전이에요</span>}
            </button>
          );
        })}
      </div>
    </div>
  );
}

const TARIFF_FALLBACK: Record<string, string> = {
  name: "요금제",
  summer_months: "하계 월",
};

const TARIFF_ORDER = [
  "name",
  "tier1_kwh",
  "tier2_kwh",
  "summer_tier1_kwh",
  "summer_tier2_kwh",
  "summer_months",
  "base_low",
  "base_mid",
  "base_high",
  "rate_low",
  "rate_mid",
  "rate_high",
  "superuser_kwh",
  "superuser_rate",
  "climate_rate",
  "fuel_adj_rate",
  "vat",
  "fund",
  "standby_w",
  "untracked_kwh_month",
];

function orderedEntries(values: Record<string, unknown>): [string, unknown][] {
  const rank = (k: string) => {
    const i = TARIFF_ORDER.indexOf(k);
    return i < 0 ? TARIFF_ORDER.length : i;
  };
  return Object.entries(values).sort((a, b) => rank(a[0]) - rank(b[0]));
}

function TariffValues(
  { values, labels, onChange }: {
    values: Record<string, unknown>;
    labels: Record<string, string>;
    onChange: (v: Record<string, unknown>) => void;
  },
) {
  return (
    <div class="set-grid" style={{ gridTemplateColumns: "repeat(auto-fill, minmax(210px, 1fr))" }}>
      {orderedEntries(values).map(([k, v]) => {
        const id = `tariff-${k}`;
        const label = labels[k] ?? TARIFF_FALLBACK[k] ?? k.replace(/_/g, " ");
        const set = (nv: unknown) => onChange({ ...values, [k]: nv });
        if (typeof v === "number") {
          return (
            <Field key={k} id={id} label={label}>
              <NumberInput
                id={id}
                width="100%"
                step={v !== 0 && Math.abs(v) < 1 ? 0.001 : 0.1}
                value={v}
                onChange={(n) => set(n ?? 0)}
              />
            </Field>
          );
        }
        if (typeof v === "string") {
          return (
            <Field key={k} id={id} label={label}>
              <input id={id} class="textinput" value={v} onInput={(e) => set(e.currentTarget.value)} />
            </Field>
          );
        }
        if (Array.isArray(v) && v.every((x) => typeof x === "number")) {
          return (
            <Field key={k} id={id} label={label} hint="쉼표로 구분">
              <input
                id={id}
                class="textinput"
                value={(v as number[]).join(", ")}
                onChange={(e) =>
                  set(e.currentTarget.value.split(",").map((x) => Number(x.trim())).filter(Number.isFinite))}
              />
            </Field>
          );
        }
        return null;
      })}
    </div>
  );
}

function TariffSection({ t, onChange }: { t: TariffSettings; onChange: (t: TariffSettings) => void }) {
  const presets = t.presets ?? {};
  const keys = Object.keys(presets).sort((a, b) => (a === "low" ? -1 : b === "low" ? 1 : a.localeCompare(b)));
  const presetName = (k: string) => {
    const n = presets[k]?.name;
    return typeof n === "string" ? n : k;
  };
  return (
    <div class="stack">
      {keys.length > 0 && (
        <div class="field">
          <span class="field-label" id="tariff-preset">계약 종류</span>
          <Segmented
            label="계약 종류"
            value={t.voltage ?? keys[0] ?? ""}
            onChange={(v) => onChange({ ...t, voltage: v, values: { ...t.values, ...(presets[v] ?? {}) } })}
            options={keys.map((k) => ({
              value: k,
              label: k === "low" ? "저압 (기본)" : k === "high" ? "고압" : k,
              hint: presetName(k),
            }))}
          />
          <span class="field-hint">
            아파트·주택은 대부분 저압이에요. 관리비 고지서에 ‘고압’이나 ‘단일계약’으로 나오면 고압을 고르세요.
          </span>
        </div>
      )}
      <details class="advanced">
        <summary>요금표 직접 수정 (고급)</summary>
        <div class="stack" style={{ marginTop: "8px" }}>
          <p class="hint" style={{ margin: 0 }}>
            한국전력 요금표가 바뀌었을 때만 고치세요. 계약 종류를 다시 고르면 그 요금표로 돌아가요.
          </p>
          <TariffValues values={t.values} labels={t.labels ?? {}} onChange={(v) => onChange({ ...t, values: v })} />
          {(t.note || t.source) && (
            <p class="hint" style={{ margin: 0 }}>
              {t.note}
              {t.note && t.source ? " · " : ""}
              {t.source ? `출처: ${t.source}` : ""}
            </p>
          )}
        </div>
      </details>
    </div>
  );
}

export function SettingsView() {
  const st = useLoad<Settings>(() => api.settings());
  const [draft, setDraft] = useState<Settings | null>(null);
  const [review, setReview] = useState(false);
  const [saving, setSaving] = useState(false);
  const [serverError, setServerError] = useState<string | null>(null);
  useEffect(() => {
    if (st.data) setDraft(clone(st.data));
  }, [st.data]);
  const changes = useMemo(() => (st.data && draft ? describeChanges(st.data, draft) : []), [st.data, draft]);
  if (!st.data || !draft) {
    return st.error ? <ErrorBox error={st.error} onRetry={st.reload} /> : <CardsSkeleton n={2} lines={5} />;
  }
  const base = st.data;
  const safeH = draft.safe_bounds.heating;
  const nErr = errorCount(draft, base);
  const setHeat = (i: number, p: Partial<HeatRoomSettings>) => {
    const d = clone(draft);
    const cur = d.heating.rooms[i];
    if (cur) d.heating.rooms[i] = { ...cur, ...p };
    setDraft(d);
  };
  const setCoolMode = (i: number, m: CoolMode) => {
    const d = clone(draft);
    const cur = d.cooling.rooms[i];
    if (cur) cur.mode = m;
    setDraft(d);
  };
  const setCool = (p: Partial<Settings["cooling"]>) => setDraft({ ...draft, cooling: { ...draft.cooling, ...p } });
  const save = async () => {
    setSaving(true);
    setServerError(null);
    try {
      const res = await api.saveSettings(draft);
      st.set(res);
      setDraft(clone(res));
      setReview(false);
      toast("설정을 저장했어요", "ok");
    } catch (e) {
      setServerError((e as Error).message);
    } finally {
      setSaving(false);
    }
  };
  return (
    <div class="fade">
      {st.error && <ErrorBox error={st.error} onRetry={st.reload} />}
      <h2 class="section-title">
        <Icon name="flame" size={16} />난방
      </h2>
      <Card>
        <p class="hint">
          월패드에 보이는 온도(1° 단위)로 정해요. 방을 누르면 자세히 바꿀 수 있어요. 각 온도는 허용 범위 안에서, 허용
          범위는 {safeH[0]}–{safeH[1]}° 안에서 정할 수 있어요.
        </p>
        {draft.heating.rooms.length === 0 ? <Empty>방이 없어요.</Empty> : draft.heating.rooms.map((r, i) => (
          <HeatRoom
            key={r.room}
            r={r}
            safe={safeH}
            check={checkRoom(r, base.heating.rooms.find((b) => b.room === r.room), safeH)}
            onChange={(p) => setHeat(i, p)}
          />
        ))}
      </Card>

      <h2 class="section-title">
        <Icon name="snow" size={16} />냉방
      </h2>
      <Card>
        <p class="hint">
          방마다 에어컨을 얼마나 맡길지 골라요. 숫자는 올여름 기록으로 미리 계산해 본 값으로, ‘끔’(지금처럼 가족이 직접
          켜고 끄는 것)과 비교한 차이예요. ‘가족이 느낄 변화’는 예상 못 한 켜짐·꺼짐, 온도 출렁임, 밤 소음, 추운
          잠자리를 세요. 냉방 시즌이 아니면 어떤 모드든 에어컨을 건드리지 않아요.
        </p>
        {draft.cooling.rooms.length === 0
          ? <Empty icon="snow">에어컨이 있는 방이 없어요.</Empty>
          : draft.cooling.rooms.map((r, i) => <CoolRoom key={r.room} r={r} onMode={(m) => setCoolMode(i, m)} />)}
        <div class="set-room">
          <div class="set-head">
            <h3 class="set-name">모든 방 공통</h3>
          </div>
          <div class="set-grid" style={{ gridTemplateColumns: "repeat(auto-fill, minmax(190px, 1fr))" }}>
            <Field id="c-early" label="잠든 직후 설정 높이기" hint="사람이 맞춘 온도보다 이만큼 높게">
              <NumberInput
                id="c-early"
                value={draft.cooling.sleep_offset_early}
                step={0.5}
                min={0}
                max={3}
                suffix="°C"
                onChange={(v) => setCool({ sleep_offset_early: v ?? 0 })}
              />
            </Field>
            <Field id="c-deep" label="깊이 잘 때 설정 높이기" hint="일어나기 전에 원래대로">
              <NumberInput
                id="c-deep"
                value={draft.cooling.sleep_offset_deep}
                step={0.5}
                min={0}
                max={4}
                suffix="°C"
                onChange={(v) => setCool({ sleep_offset_deep: v ?? 0 })}
              />
            </Field>
            <Field id="c-empty" label="빈 방 끄기 (자동 모드)" hint="이만큼 비어 있으면 꺼요">
              <NumberInput
                id="c-empty"
                value={draft.cooling.off_after_empty_min}
                step={5}
                min={10}
                max={240}
                suffix="분"
                onChange={(v) => setCool({ off_after_empty_min: v ?? 30 })}
              />
            </Field>
            <div class="field">
              <span class="field-label" aria-hidden="true">귀가 전 미리 냉방 (자동 모드)</span>
              <Toggle
                on={draft.cooling.precool}
                label="귀가 전 미리 냉방 (자동 모드)"
                onChange={(v) => setCool({ precool: v })}
              />
              <span class="field-hint">기본은 꺼짐 · 요금이 늘 수 있어요</span>
            </div>
          </div>
        </div>
      </Card>

      {draft.tariff && (
        <>
          <h2 class="section-title">
            <Icon name="bolt" size={16} />전기요금
          </h2>
          <Card>
            <p class="hint">
              냉방 요금 비교에 쓰는 한국전력 주택용 요금표예요. 누진 구간이 바뀌는 지점까지 반영해 계산해요.
            </p>
            <TariffSection t={draft.tariff} onChange={(t) => setDraft({ ...draft, tariff: t })} />
          </Card>
        </>
      )}

      {(changes.length > 0 || nErr > 0) && (
        <div class="savebar fade" role="region" aria-label="저장하지 않은 변경">
          <Icon name="gear" />
          <div class="grow" style={{ minWidth: "160px" }}>
            <b>바꾼 것 {changes.length}개</b>
            {nErr > 0 && <span class="text-bad small">{` · 고칠 값 ${nErr}개`}</span>}
            <div class="secondary xs">
              {changes.slice(0, 3).map((c) => c.title).join(" · ")}
              {changes.length > 3 ? ` 외 ${changes.length - 3}개` : ""}
            </div>
          </div>
          <Button kind="text" onClick={() => setDraft(clone(base))}>되돌리기</Button>
          <Button
            kind="primary"
            icon="check"
            disabled={nErr > 0 || changes.length === 0}
            onClick={() => setReview(true)}
          >
            검토 후 저장
          </Button>
        </div>
      )}

      <Dialog
        open={review}
        title="이렇게 바뀌어요"
        onCancel={() => setReview(false)}
        actions={
          <>
            <Button kind="text" onClick={() => setReview(false)}>취소</Button>
            <Button kind="primary" icon="check" busy={saving} onClick={save}>저장</Button>
          </>
        }
      >
        <ul class="effects">
          {changes.map((c) => (
            <li key={c.title}>
              <b>{c.title}</b>
              <span class="eff">{c.effect}</span>
            </li>
          ))}
        </ul>
        {serverError && (
          <div class="errorbox" role="alert" style={{ marginTop: "12px" }}>
            <Icon name="alert" size={18} />
            <span>저장하지 못했어요: {serverError}</span>
          </div>
        )}
      </Dialog>
    </div>
  );
}
