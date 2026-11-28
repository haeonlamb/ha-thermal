import { useState } from "preact/hooks";
import type { AppState, Person } from "../types.ts";
import { api } from "../api.ts";
import { Button, Card, Confirm, Empty, IconButton, toast, Toggle } from "../components/ui.tsx";
import { RoomCard } from "../components/RoomCard.tsx";
import { Icon } from "../components/icons.tsx";
import { cx, MODE_KO, PRESENCE_KO, relative } from "../util.ts";

/** Home / away / unknown only: no signal strength, source or location (family rule). */
function PersonChip({ p }: { p: Person }) {
  return (
    <li class="person">
      <span class={cx("avatar", p.state)} aria-hidden="true">{p.name.slice(0, 1)}</span>
      <span>{p.name}</span>
      <span class="secondary small">{PRESENCE_KO[p.state] ?? p.state}</span>
    </li>
  );
}

const MODE_ICON: Record<string, string> = { heating: "flame", cooling: "snow", neutral: "leaf" };
const MODE_TONE: Record<string, string> = { heating: "tone-heat", cooling: "tone-cool", neutral: "tone-muted" };

/** What the master switch means right now, without claiming changes that do not happen. */
function heroSubtitle(s: AppState): string {
  if (!s.kill_switch) return "꺼짐 · 장치를 건드리지 않아요 (학습과 기록은 계속해요)";
  if (s.dry_run) return "관찰 중 · 추천만 계산하고 실제로 바꾸지는 않아요";
  if (s.mode === "neutral") return "간절기라 난방과 냉방 모두 쉬고 있어요";
  return `${MODE_KO[s.mode] ?? s.mode} · 방마다 1°씩, 30분에 한 번까지만 바꿔요`;
}

export function Overview({ s, onState, reload }: { s: AppState; onState: (s: AppState) => void; reload: () => void }) {
  const [ask, setAsk] = useState<null | boolean>(null);
  const [busy, setBusy] = useState(false);
  const run = async (f: () => Promise<AppState>, ok: string) => {
    setBusy(true);
    try {
      onState(await f());
      toast(ok, "ok");
    } catch (e) {
      toast(`실패했어요: ${(e as Error).message}`, "bad");
    } finally {
      setBusy(false);
    }
  };
  const conn = s.connection;
  const out = s.outdoor;
  return (
    <div class="fade">
      {s.dry_run && (
        <div class="banner tone-info">
          <Icon name="shield" />
          <span>
            <b>관찰 모드</b> · 추천만 계산하고 기록해요. 보일러·에어컨은 건드리지 않아요.
          </span>
        </div>
      )}
      {s.safety_stop && (
        <div class="banner tone-bad" role="alert">
          <Icon name="alert" />
          <span>
            <b>안전 정지</b> · {s.safety_stop.reason} ({relative(s.safety_stop.since, s.now)})
          </span>
          <Button kind="danger" busy={busy} onClick={() => run(api.safetyReset, "안전 정지를 풀었어요")}>
            해제
          </Button>
        </div>
      )}
      {conn && !conn.ha && (
        <div class="banner tone-warn" role="alert">
          <Icon name="wifi" />
          <span>Home Assistant와 연결이 끊겼어요. 다시 연결될 때까지 아무것도 바꾸지 않아요.</span>
        </div>
      )}
      {conn && conn.ha && !conn.mqtt && !s.dry_run && (
        <div class="banner tone-warn">
          <Icon name="wifi" />
          <span>MQTT 연결이 끊겨 Home Assistant 엔티티가 늦게 갱신돼요. 조절은 계속해요.</span>
        </div>
      )}

      <div class="hero">
        <Card>
          <div class="hero-row">
            <span class={cx("hero-icon", MODE_TONE[s.mode])} aria-hidden="true">
              <Icon name={MODE_ICON[s.mode] ?? "leaf"} size={22} />
            </span>
            <div class="grow">
              <div class="hero-title" id="ks-label">자동 조절</div>
              <div class="secondary small">{heroSubtitle(s)}</div>
            </div>
            <Toggle on={s.kill_switch} busy={busy} label="자동 조절" onChange={(v) => setAsk(v)} />
          </div>
        </Card>
        <Card>
          <div class="wx">
            <div>
              <div class="numlabel">바깥</div>
              <div class="wx-temp num">{out?.t != null ? `${out.t.toFixed(1)}°` : "–"}</div>
            </div>
            <div class="stack small" style={{ gap: "2px" }}>
              <span>
                <Icon name="wind" size={15} /> 바람 {out?.wind_kmh != null ? `${out.wind_kmh.toFixed(0)} km/h` : "–"}
              </span>
              <span>
                <Icon name="drop" size={15} /> 습도 {out?.rh != null ? `${out.rh.toFixed(0)}%` : "–"}
              </span>
            </div>
            <div class="grow" style={{ minWidth: "160px" }}>
              <div class="numlabel">마지막 변경</div>
              <div class="small">{s.last_change ? s.last_change.text : "아직 없어요"}</div>
              {s.last_change && <div class="secondary xs">{relative(s.last_change.ts, s.now)}</div>}
            </div>
          </div>
        </Card>
      </div>

      {s.persons.length > 0 && (
        <>
          <h2 class="section-title">
            <Icon name="home" size={16} />가족
          </h2>
          <ul class="people">
            {s.persons.map((p) => <PersonChip key={p.id} p={p} />)}
          </ul>
        </>
      )}

      <div class="section-title">
        <Icon name="overview" size={16} />
        <h2 class="section-h">방</h2>
        <span class="grow" />
        <IconButton icon="refresh" label="새로고침" onClick={reload} />
      </div>
      {s.rooms.length === 0 ? <Empty>설정된 방이 없어요.</Empty> : (
        <div class="grid grid-rooms">
          {s.rooms.map((r) => <RoomCard key={r.id} r={r} s={s} />)}
        </div>
      )}

      <div class="foot">
        ha-thermal {s.version}
        {s.queue ? ` · 대기 중인 명령 ${s.queue.pending}건` : ""}
        {s.queue?.sent_last_hour != null ? ` · 최근 1시간 ${s.queue.sent_last_hour}건` : ""}
      </div>

      <Confirm
        open={ask !== null}
        title={ask ? "자동 조절을 켤까요?" : "자동 조절을 끌까요?"}
        body={ask
          ? s.dry_run
            ? "관찰 모드라 실제로 바꾸지는 않고, 켜져 있을 때 할 일을 기록해요."
            : "방별 추천에 맞춰 설정온도를 1°씩, 방마다 30분에 한 번까지만 바꿔요. 직접 바꾼 설정은 그대로 존중해요."
          : "자동으로 바꾸는 것을 모두 멈춰요. 지금 설정온도는 그대로 두고, 학습과 기록은 계속해요."}
        confirm={ask ? "켜기" : "끄기"}
        danger={ask === false}
        onConfirm={() => {
          const on = !!ask;
          setAsk(null);
          run(() => api.killSwitch(on), on ? "자동 조절을 켰어요" : "자동 조절을 껐어요");
        }}
        onCancel={() => setAsk(null)}
      />
    </div>
  );
}
