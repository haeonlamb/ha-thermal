// One room on the overview: every number is labelled, every automatic decision shows the
// service's own reason (status_text + reason).
import { useId, useState } from "preact/hooks";
import type { AppState, Compare, RoomState } from "../types.ts";
import { Chip } from "./ui.tsx";
import { Icon } from "./icons.tsx";
import {
  AC_MODE_KO,
  AIRCON_STATUS_KO,
  COOL_MODE_KO,
  cx,
  OCC_KO,
  STAGE_KO,
  statusText,
  temp,
  toneOf,
  when,
} from "../util.ts";

const OCC_ICON: Record<string, string> = {
  asleep: "moon",
  active: "user",
  idle: "sofa",
  away: "exit",
  absent: "userOff",
  unknown: "alert",
};

/** Statuses after which the setpoint is about to follow the recommendation. */
const CHANGING = new Set(["waiting", "commanded"]);

function Num({ label, value, big, tone }: { label: string; value: string; big?: boolean; tone?: string }) {
  return (
    <div>
      <div class="numlabel">{label}</div>
      <div class={cx(big ? "bigval" : "numval", tone)}>{value}</div>
    </div>
  );
}

function sinceText(minutes: number): string {
  return minutes < 60 ? `최근 ${minutes}분` : `최근 ${Math.round(minutes / 60)}시간`;
}

/** Observe mode: the legacy automation's recommendation and how often the two agreed. The
 *  chip is a toggle that explains the percentage (works on touch, unlike a title tooltip). */
function CompareChip({ c }: { c: Compare }) {
  const [open, setOpen] = useState(false);
  const id = useId();
  if (c.yaml_target == null) return null;
  const yamlAway = c.yaml_target <= 10;
  let text: string;
  if (c.away) {
    text = yamlAway ? "기존 자동화도 외출 유지" : `기존 자동화 추천 ${temp(c.yaml_target)} · 외출 중이라 비교 안 함`;
  } else {
    text = `기존 자동화 추천 ${temp(c.yaml_target)}`;
    if (c.agree_pct != null && c.samples > 0) {
      text += ` · 일치율 ${Math.round(c.agree_pct)}% (${sinceText(c.samples)})`;
    }
  }
  const low = !c.away && c.agree_pct != null && c.agree_pct < 95;
  return (
    <div class="compare-wrap">
      <button type="button" class="compare-btn" aria-expanded={open} aria-controls={id} onClick={() => setOpen(!open)}>
        <span class={cx("compare", low && "diff")}>
          <span>{text}</span>
          <Icon name="info" size={15} />
        </span>
      </button>
      <span id={id} class="compare-help" hidden={!open}>
        관찰 모드에서 1분마다 이 방의 추천을 기존 자동화의 추천과 비교해요. 일치율은 비교한 시간 중 같은 온도(±0.5°)를
        추천한 비율이고, 외출 중인 시간은 빼고 계산해요.
      </span>
    </div>
  );
}

export function RoomCard({ r, s }: { r: RoomState; s: AppState }) {
  const id = useId();
  const occ = r.occupancy ?? "unknown";
  const stage = r.stage && r.stage !== "awake" ? STAGE_KO[r.stage] : null;
  const away = r.heater?.preset === "away" || (r.setpoint != null && r.setpoint <= 10);
  const disabled = s.mode === "heating" && !r.heating_enabled;
  // highlight the recommendation only when the setpoint is about to follow it
  const changing = r.target != null && r.setpoint != null && r.target !== r.setpoint && !away &&
    CHANGING.has(r.status ?? "");
  const showAc = r.aircon != null && (s.mode === "cooling" || (r.aircon.mode != null && r.aircon.mode !== "off"));
  const label = s.dry_run && r.status === "commanded" ? "조정 기록함" : statusText(r.status, r.status_text);
  const nextSp = r.next_change?.setpoint ?? null;
  // a changed setpoint is news; an unchanged one is not, then the new recommendation is
  const showNextSp = nextSp != null && nextSp > 10 && nextSp !== r.setpoint;
  return (
    <section class={cx("card room fade", disabled && "room-disabled")} aria-labelledby={id}>
      <div class="room-head">
        <div class="grow">
          <h3 class="room-name" id={id}>{r.name}</h3>
          <div class="room-occ">
            <Icon name={OCC_ICON[occ] ?? "alert"} size={16} />
            <span>{OCC_KO[occ] ?? occ}{stage ? ` · ${stage}` : ""}</span>
          </div>
        </div>
        <Chip tone={toneOf(r.status)}>{label}</Chip>
      </div>

      <div class="room-nums" aria-hidden="true">
        <Num big label="방 온도" value={r.reading != null ? `${r.reading.toFixed(0)}°` : "–"} />
        <Num label="설정" value={away ? "외출" : temp(r.setpoint)} />
        <Num label="추천" value={temp(r.target)} tone={changing ? "text-heat" : undefined} />
      </div>
      <p class="sr-only">
        {`방 온도 ${temp(r.reading)}, 설정 ${away ? "외출" : temp(r.setpoint)}, 추천 ${temp(r.target)}`}
      </p>

      {r.reason && (
        <div class="room-why">
          <div class="why-title">추천 이유</div>
          <div>{r.reason}</div>
        </div>
      )}

      <div class="room-meta">
        {r.fine != null && (
          <span>
            <Icon name="thermo" size={15} />정밀 센서 {r.fine.toFixed(1)}°
          </span>
        )}
        {r.humidity != null && (
          <span>
            <Icon name="drop" size={15} />습도 {Math.round(r.humidity)}%
          </span>
        )}
        {r.heater != null && !r.heater.available && (
          <span class="text-bad">
            <Icon name="alert" size={15} />보일러 응답 없음
          </span>
        )}
        {r.hold_until != null && r.hold_until > s.now && (
          <span class="text-warn">
            <Icon name="hand" size={15} />
            {when(r.hold_until, s.now)}까지 직접 바꾼 설정 유지
          </span>
        )}
        {disabled && <span>이 방은 자동 조절 꺼짐</span>}
        {r.compare && <CompareChip c={r.compare} />}
      </div>

      {showAc && r.aircon && (
        <div class="aircon-line">
          <div class="row-wrap">
            <span class="row" style={{ gap: "5px" }}>
              <Icon name="snow" size={15} />에어컨 {AC_MODE_KO[r.aircon.mode ?? "off"] ?? r.aircon.mode}
            </span>
            {r.aircon.mode !== "off" && r.aircon.setpoint != null && <span>설정 {temp(r.aircon.setpoint)}</span>}
            {r.aircon.target != null && <span>추천 {temp(r.aircon.target)}</span>}
            {r.aircon.current != null && <span>실내 {r.aircon.current.toFixed(1)}°</span>}
            {r.cool_mode && <span>{COOL_MODE_KO[r.cool_mode] ?? r.cool_mode} 모드</span>}
          </div>
          {(r.aircon.status || r.aircon.reason) && (
            <div class="xs" style={{ marginTop: "4px" }}>
              {[r.aircon.status ? (AIRCON_STATUS_KO[r.aircon.status] ?? r.aircon.status) : null, r.aircon.reason]
                .filter(Boolean).join(" · ")}
            </div>
          )}
        </div>
      )}

      <ul class="room-plan">
        {r.bed_est && (
          <li>
            <Icon name="moon" size={15} />
            <span>
              취침 <b>{r.bed_est}</b>
            </span>
          </li>
        )}
        {r.wake_est && (
          <li>
            <Icon name="sunrise" size={15} />
            <span>
              기상 <b>{r.wake_est}</b>
            </span>
          </li>
        )}
        {r.next_change
          ? (
            <li>
              <Icon name="clock" size={15} />
              <span>
                {"다음 변경 "}
                <b>{when(r.next_change.ts, s.now)}</b>
                {r.next_change.to != null && (
                  <>
                    {" · 추천 "}
                    <b>{temp(r.next_change.to)}</b>
                  </>
                )}
                {r.next_change.why ? ` · ${r.next_change.why}` : ""}
                {showNextSp && nextSp != null && (
                  <>
                    {" · 설정 "}
                    <b>{`${r.setpoint != null && r.setpoint > 10 ? `${r.setpoint}→` : ""}${nextSp}°`}</b>
                  </>
                )}
              </span>
            </li>
          )
          : (
            <li>
              <Icon name="check" size={15} />
              <span>앞으로 12시간 변경 없음</span>
            </li>
          )}
      </ul>
    </section>
  );
}
