import { useEffect, useRef, useState } from "preact/hooks";
import type { AppState } from "./types.ts";
import { api, serverNow } from "./api.ts";
import { useLoad, useTick } from "./hooks.ts";
import { Button, ErrorBox, IconButton, Toasts } from "./components/ui.tsx";
import { PageSkeleton } from "./components/Skeleton.tsx";
import { Icon } from "./components/icons.tsx";
import { Overview } from "./views/Overview.tsx";
import { TimelineView } from "./views/TimelineView.tsx";
import { LearningView } from "./views/LearningView.tsx";
import { ModelView } from "./views/ModelView.tsx";
import { SettingsView } from "./views/SettingsView.tsx";
import { LogView } from "./views/LogView.tsx";
import { ageText, cx, MODE_KO, STALE_AFTER_S } from "./util.ts";
import { apply, initialChoice, onSystemChange, remember, type ThemeChoice } from "./theme.ts";

const VIEWS = [
  { id: "overview", label: "개요", icon: "overview" },
  { id: "timeline", label: "기록", icon: "chart" },
  { id: "learning", label: "학습", icon: "brain" },
  { id: "model", label: "모델", icon: "cube" },
  { id: "settings", label: "설정", icon: "gear" },
  { id: "log", label: "로그", icon: "list" },
] as const;
type ViewId = typeof VIEWS[number]["id"];

function viewFromHash(): ViewId {
  const h = (globalThis.location?.hash ?? "").replace(/^#\/?/, "").split("?")[0];
  return VIEWS.find((v) => v.id === h)?.id ?? "overview";
}

/** Navigation as an ARIA tablist: arrow keys move, Home/End jump, the panel follows. */
function Tabs({ view, go, where }: { view: ViewId; go: (v: ViewId) => void; where: "top" | "bottom" }) {
  const refs = useRef<(HTMLButtonElement | null)[]>([]);
  const idx = VIEWS.findIndex((v) => v.id === view);
  const onKey = (e: KeyboardEvent) => {
    let j = -1;
    if (e.key === "ArrowRight") j = (idx + 1) % VIEWS.length;
    else if (e.key === "ArrowLeft") j = (idx - 1 + VIEWS.length) % VIEWS.length;
    else if (e.key === "Home") j = 0;
    else if (e.key === "End") j = VIEWS.length - 1;
    const v = VIEWS[j];
    if (!v) return;
    e.preventDefault();
    go(v.id);
    refs.current[j]?.focus();
  };
  return (
    <div class={where === "top" ? "toptabs" : "bottomnav"} role="tablist" aria-label="화면">
      {VIEWS.map((v, i) => (
        <button
          key={v.id}
          ref={(el) => {
            refs.current[i] = el;
          }}
          id={`tab-${where}-${v.id}`}
          type="button"
          role="tab"
          class={where === "top" ? "toptab" : "navtab"}
          aria-selected={v.id === view}
          aria-controls="panel"
          tabIndex={v.id === view ? 0 : -1}
          onKeyDown={onKey}
          onClick={() => go(v.id)}
        >
          <Icon name={v.icon} size={where === "top" ? 18 : 22} />
          <span>{v.label}</span>
        </button>
      ))}
    </div>
  );
}

const MODE_ICON: Record<string, string> = { heating: "flame", cooling: "snow", neutral: "leaf" };
const MODE_TONE: Record<string, string> = { heating: "tone-heat", cooling: "tone-cool", neutral: "tone-muted" };

/** Calm notice that the numbers on screen are old: the panel lost the service, or the service
 *  stopped producing new snapshots. Polling continues; it disappears by itself. */
function StaleBanner({ age, offline, onRetry }: { age: number; offline: boolean; onRetry: () => void }) {
  return (
    <div class="banner tone-muted stale-banner" role="status">
      <Icon name={offline ? "wifi" : "clock"} />
      <span>
        <b>{ageText(age)} 정보예요</b>
        {offline
          ? " · 서비스와 연결이 잠시 끊겼어요. 다시 연결되면 저절로 새로 고쳐요."
          : " · 서비스가 새 정보를 보내지 않고 있어요. 잠시 뒤 저절로 새로 고쳐요."}
      </span>
      <Button kind="text" icon="refresh" onClick={onRetry}>다시 시도</Button>
    </div>
  );
}

export function App() {
  const [view, setView] = useState<ViewId>(viewFromHash);
  const [choice, setChoice] = useState<ThemeChoice>(initialChoice);
  const [theme, setTheme] = useState<"light" | "dark">(() => apply(choice));
  const st = useLoad<AppState>(() => api.state(), [], 10000);
  useTick(10000); // the data ages even when no new response arrives

  useEffect(() => {
    const on = () => setView(viewFromHash());
    globalThis.addEventListener("hashchange", on);
    return () => globalThis.removeEventListener("hashchange", on);
  }, []);
  useEffect(() => {
    setTheme(apply(choice));
    remember(choice);
    return onSystemChange(() => setTheme(apply(choice)));
  }, [choice]);

  const go = (v: ViewId) => {
    if (globalThis.location && viewFromHash() !== v) globalThis.location.hash = `#/${v}`;
    setView(v);
  };
  const s = st.data;
  const cur = VIEWS.find((v) => v.id === view) ?? VIEWS[0];
  const age = s ? serverNow() - s.now : 0;
  const offline = s != null && st.error != null;
  // one failed poll is not worth a notice: only data older than STALE_AFTER_S is
  const stale = s != null && age > STALE_AFTER_S;

  let body;
  if (!s) body = st.error ? <ErrorBox error={st.error} onRetry={st.reload} /> : <PageSkeleton />;
  else if (view === "overview") body = <Overview s={s} onState={st.set} reload={st.reload} />;
  else if (view === "timeline") body = <TimelineView s={s} themeKey={theme} />;
  else if (view === "learning") body = <LearningView s={s} />;
  else if (view === "model") body = <ModelView s={s} onState={st.set} />;
  else if (view === "settings") body = <SettingsView />;
  else body = <LogView s={s} />;

  const nextChoice: ThemeChoice = theme === "dark" ? "light" : "dark";
  return (
    <div class="app">
      <header class="topbar">
        <div class="topbar-inner">
          <h1>{cur.label}</h1>
          <span class="grow" />
          {s && (
            <span class={cx("modebadge", MODE_TONE[s.mode])} title="난방과 냉방은 동시에 하지 않아요">
              <Icon name={MODE_ICON[s.mode] ?? "leaf"} size={15} />
              {MODE_KO[s.mode] ?? s.mode}
            </span>
          )}
          {s?.dry_run && (
            <span class="chip tone-info" title="추천만 계산하고 기록해요. 보일러·에어컨은 건드리지 않아요.">
              관찰 모드
            </span>
          )}
          <IconButton
            icon={theme === "dark" ? "sun" : "moon"}
            label={theme === "dark" ? "밝은 화면으로" : "어두운 화면으로"}
            onClick={() => setChoice(nextChoice)}
          />
          {choice !== "auto" && <IconButton icon="half" label="시스템 설정 따르기" onClick={() => setChoice("auto")} />}
        </div>
        <Tabs view={view} go={go} where="top" />
      </header>
      <main class={cx("content", stale && "is-stale")} id="panel" role="tabpanel" aria-labelledby={`tab-top-${view}`}>
        {stale && <StaleBanner age={age} offline={offline} onRetry={st.reload} />}
        {body}
      </main>
      <Tabs view={view} go={go} where="bottom" />
      <Toasts />
    </div>
  );
}
