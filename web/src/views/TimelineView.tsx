import { useState } from "preact/hooks";
import type { AppState } from "../types.ts";
import { api } from "../api.ts";
import { useLoad } from "../hooks.ts";
import { Button, Card, Empty, ErrorBox, Segmented } from "../components/ui.tsx";
import { ChartSkeleton } from "../components/Skeleton.tsx";
import { chartSummary, type SeriesKey, TimeChart } from "../components/TimeChart.tsx";
import { Icon } from "../components/icons.tsx";
import { BAND_KO, cx, storageGet, storageSet, when } from "../util.ts";

const SERIES: { key: SeriesKey; label: string; color: string; dashed?: boolean }[] = [
  { key: "reading", label: "방 온도", color: "var(--chart-reading)" },
  { key: "fine", label: "정밀 센서", color: "var(--chart-fine)" },
  { key: "setpoint", label: "설정", color: "var(--chart-setpoint)" },
  { key: "target", label: "추천", color: "var(--chart-target)", dashed: true },
  { key: "outdoor", label: "바깥 (오른쪽 눈금)", color: "var(--chart-outdoor)", dashed: true },
];

const BANDS = [
  { key: "sleep", color: "var(--sleep-band)" },
  { key: "away", color: "var(--away-band)" },
  { key: "hold", color: "var(--hold-band)" },
  { key: "quiet", color: "var(--quiet-band)" },
];

function initialRoom(rooms: AppState["rooms"]): string {
  // deep link: #/timeline?room=<id>
  const q = (globalThis.location?.hash ?? "").split("?")[1];
  const linked = q ? new URLSearchParams(q).get("room") : null;
  if (linked && rooms.some((r) => r.id === linked)) return linked;
  const saved = storageGet("thermal.tlroom");
  return saved && rooms.some((r) => r.id === saved) ? saved : rooms[0]?.id ?? "";
}

export function TimelineView({ s, themeKey }: { s: AppState; themeKey: string }) {
  const rooms = s.rooms;
  const [room, setRoom] = useState(() => initialRoom(rooms));
  const [hours, setHours] = useState<"24" | "48">("48");
  const [hidden, setHidden] = useState<Record<string, boolean>>({});
  // keyed on [room, hours]: while the next response is pending the chart shows a skeleton, never
  // the previous room's data under the new title
  const tl = useLoad(() => api.timeline(room, Number(hours), 12), [room, hours]);
  if (!rooms.length) return <Empty>방이 없어요.</Empty>;
  const roomName = rooms.find((r) => r.id === room)?.name ?? room;
  const pick = (id: string) => {
    setRoom(id);
    storageSet("thermal.tlroom", id);
  };
  const d = tl.data;
  const narrow = (globalThis.innerWidth ?? 1000) < 600;
  return (
    <div class="fade stack">
      <div class="row-wrap">
        <Segmented
          label="방 선택"
          value={room}
          onChange={pick}
          options={rooms.map((r) => ({ value: r.id, label: r.name }))}
        />
        <span class="grow" />
        <Segmented
          label="기간"
          value={hours}
          onChange={setHours}
          options={[{ value: "24", label: "24시간" }, { value: "48", label: "48시간" }]}
        />
        <Button kind="text" icon="refresh" onClick={tl.reload} busy={tl.loading && d != null}>새로고침</Button>
      </div>
      {tl.error && <ErrorBox error={tl.error} onRetry={tl.reload} />}
      <Card labelId="tl-title" title={`${roomName} · 지난 ${hours}시간과 앞으로 12시간`}>
        {!d
          ? (tl.error
            ? <Empty>기록을 불러오지 못했어요.</Empty>
            : <ChartSkeleton height={narrow ? 260 : 340} label={`${roomName} 기록 불러오는 중`} />)
          : d.t.length === 0
          ? <Empty>아직 기록이 없어요.</Empty>
          : (
            <>
              <TimeChart
                tl={d}
                themeKey={themeKey}
                hidden={hidden}
                height={narrow ? 260 : 340}
                summary={chartSummary(d, roomName)}
              />
              <div class="legend" role="group" aria-label="표시할 선">
                {SERIES.map((x) => (
                  <button
                    key={x.key}
                    type="button"
                    class="legend-item"
                    aria-pressed={!hidden[x.key]}
                    onClick={() => setHidden({ ...hidden, [x.key]: !hidden[x.key] })}
                  >
                    <span
                      class={cx("swatch", x.dashed && "dashed")}
                      style={x.dashed ? { borderColor: x.color } : { background: x.color }}
                    />
                    {x.label}
                  </button>
                ))}
              </div>
              <div class="band-legend">
                {BANDS.map((b) => (
                  <span key={b.key}>
                    <span class="swatch band" style={{ background: b.color }} />
                    {BAND_KO[b.key]}
                  </span>
                ))}
                <span>▲ 설정 변경 (흐린 것은 관찰 모드에서 기록만 한 것)</span>
                <span>빨간 점선은 지금, 그 오른쪽은 예측</span>
              </div>
            </>
          )}
      </Card>
      {d && (
        <Card labelId="tl-cmds" title={`설정 변경 ${d.commands.length}건`}>
          {d.commands.length === 0
            ? <div class="secondary small">이 기간에는 설정 변경이 없었어요.</div>
            : (
              <ul style={{ listStyle: "none", padding: 0, margin: 0 }}>
                {[...d.commands].reverse().map((c) => (
                  <li class="list-row" key={`${c.ts}-${c.label}`}>
                    <span class="secondary num" style={{ width: "96px" }}>{when(c.ts, d.now)}</span>
                    <span class="grow">{c.label}{c.dry_run ? " · 관찰 모드(보내지 않음)" : ""}</span>
                    {c.ok === true && (
                      <span class="text-ok" role="img" aria-label="반영됨">
                        <Icon name="check" size={18} />
                      </span>
                    )}
                    {c.ok === false && (
                      <span class="text-bad" role="img" aria-label="반영 안 됨">
                        <Icon name="x" size={18} />
                      </span>
                    )}
                  </li>
                ))}
              </ul>
            )}
        </Card>
      )}
    </div>
  );
}
