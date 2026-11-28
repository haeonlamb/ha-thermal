import { useState } from "preact/hooks";
import type { AppState, LogEntry } from "../types.ts";
import { api } from "../api.ts";
import { useLoad } from "../hooks.ts";
import { Button, Card, Chip, Empty, ErrorBox } from "../components/ui.tsx";
import { ListSkeleton } from "../components/Skeleton.tsx";
import { Icon } from "../components/icons.tsx";
import { dayLabel, hhmm, LOG_KIND_KO, type Tone } from "../util.ts";

const KIND_TONE: Record<string, Tone> = {
  decision: "info",
  command: "heat",
  verify: "ok",
  guard: "warn",
  manual: "warn",
  learn: "muted",
  season: "info",
  refit: "info",
  system: "muted",
};

const KINDS = ["decision", "command", "verify", "guard", "manual", "learn", "season", "refit", "system"];

function groupByDay(rows: LogEntry[], now: number): [string, LogEntry[]][] {
  const out: [string, LogEntry[]][] = [];
  for (const e of [...rows].sort((a, b) => b.ts - a.ts)) {
    const day = dayLabel(e.ts, now);
    const last = out.at(-1);
    if (last && last[0] === day) last[1].push(e);
    else out.push([day, [e]]);
  }
  return out;
}

export function LogView({ s }: { s: AppState }) {
  const [kind, setKind] = useState("");
  const [room, setRoom] = useState("");
  const lg = useLoad<LogEntry[]>(() => api.log(300, kind || undefined, room || undefined), [kind, room], 30000);
  const roomName = (id: string | null) => (id ? s.rooms.find((r) => r.id === id)?.name ?? id : null);
  return (
    <div class="fade">
      <div class="filters">
        <label class="sr-only" for="log-kind">종류</label>
        <select id="log-kind" value={kind} onChange={(e) => setKind(e.currentTarget.value)}>
          <option value="">모든 종류</option>
          {KINDS.map((k) => <option key={k} value={k}>{LOG_KIND_KO[k] ?? k}</option>)}
        </select>
        <label class="sr-only" for="log-room">방</label>
        <select id="log-room" value={room} onChange={(e) => setRoom(e.currentTarget.value)}>
          <option value="">모든 방</option>
          {s.rooms.map((r) => <option key={r.id} value={r.id}>{r.name}</option>)}
        </select>
        <span class="grow" />
        <Button kind="text" icon="refresh" busy={lg.loading && lg.data != null} onClick={lg.reload}>새로고침</Button>
      </div>
      {lg.error && <ErrorBox error={lg.error} onRetry={lg.reload} />}
      <Card>
        {!lg.data ? <ListSkeleton /> : lg.data.length === 0 ? <Empty icon="list">조건에 맞는 기록이 없어요.</Empty> : (
          groupByDay(lg.data, s.now).map(([day, rows]) => (
            <section key={day} aria-label={day}>
              <h2 class="section-title" style={{ margin: "12px 0 2px" }}>{day}</h2>
              <ul style={{ listStyle: "none", padding: 0, margin: 0 }}>
                {rows.map((e, i) => (
                  <li class="logrow" key={`${e.ts}-${i}`}>
                    <span class="logtime">{hhmm(e.ts)}</span>
                    <span class="logkind">
                      <Chip tone={KIND_TONE[e.kind] ?? "muted"}>{LOG_KIND_KO[e.kind] ?? e.kind}</Chip>
                    </span>
                    <span class="logtext">
                      {e.ok === true && (
                        <span class="text-ok" role="img" aria-label="성공">
                          <Icon name="check" size={15} />
                          {" "}
                        </span>
                      )}
                      {e.ok === false && (
                        <span class="text-bad" role="img" aria-label="실패">
                          <Icon name="x" size={15} />
                          {" "}
                        </span>
                      )}
                      {e.text}
                      {e.room && <span class="logroom">{` · ${roomName(e.room)}`}</span>}
                    </span>
                  </li>
                ))}
              </ul>
            </section>
          ))
        )}
      </Card>
    </div>
  );
}
