// Headless-Chrome screenshots of the UI (mobile + desktop, light + dark) via the DevTools
// protocol, so mobile widths below Chrome's minimum window width are emulated correctly.
//
//   deno run -A scripts/screenshots.ts --base http://127.0.0.1:4173/ --out ./shots [--full]
//
// --base   UI root (mock preview, or the service's ingress port in dev mode)
// --out    output folder
// --full   capture the full page height instead of the viewport
// --chrome path to the Chrome binary (default: macOS Google Chrome)
// --views  comma-separated views (default: all), e.g. "settings,timeline?room=bedroom"
// --eval   JavaScript run in the page before each capture (e.g. open every <details>)
// --suffix appended to the file names (to keep variants side by side)

const args = new Map<string, string>();
for (let i = 0; i < Deno.args.length; i++) {
  const a = Deno.args[i] ?? "";
  if (a.startsWith("--")) {
    const next = Deno.args[i + 1];
    if (next && !next.startsWith("--")) {
      args.set(a.slice(2), next);
      i++;
    } else args.set(a.slice(2), "1");
  }
}
const BASE = args.get("base") ?? "http://127.0.0.1:4173/";
const OUT = args.get("out") ?? "./shots";
const FULL = args.has("full");
const CHROME = args.get("chrome") ?? "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
const VIEWS = (args.get("views") ?? "overview,timeline,learning,model,settings,log").split(",");
const EVAL = args.get("eval");
const SUFFIX = args.get("suffix") ? `_${args.get("suffix")}` : "";
const SIZES: [string, number, number, boolean][] = [
  ["mobile", 390, 844, true],
  ["desktop", 1440, 900, false],
];
const THEMES = ["light", "dark"];
const PORT = 9300 + Math.floor(Math.random() * 500);

await Deno.mkdir(OUT, { recursive: true });
const profile = await Deno.makeTempDir({ prefix: "thermal-shots-" });
const chrome = new Deno.Command(CHROME, {
  args: [
    "--headless=new",
    "--disable-gpu",
    "--hide-scrollbars",
    "--no-first-run",
    "--no-default-browser-check",
    `--remote-debugging-port=${PORT}`,
    `--user-data-dir=${profile}`,
    "about:blank",
  ],
  stdout: "null",
  stderr: "null",
}).spawn();

async function wsUrl(): Promise<string> {
  for (let i = 0; i < 50; i++) {
    try {
      const r = await fetch(`http://127.0.0.1:${PORT}/json/version`);
      const j = (await r.json()) as { webSocketDebuggerUrl?: string };
      if (j.webSocketDebuggerUrl) return j.webSocketDebuggerUrl;
    } catch (_e) {
      await new Promise((r) => setTimeout(r, 200));
    }
  }
  throw new Error("chrome did not start");
}

// Minimal DevTools-protocol client (typed loosely: CDP payloads are plain JSON).
type Json = Record<string, unknown>;
interface CdpMsg {
  id?: number;
  method?: string;
  params?: Json;
  result?: Json;
  error?: { message: string };
}

const ws = new WebSocket(await wsUrl());
await new Promise((r) => ws.addEventListener("open", r, { once: true }));
let id = 0;
const pending = new Map<number, (m: CdpMsg) => void>();
const events: ((m: CdpMsg) => void)[] = [];
ws.addEventListener("message", (e) => {
  const m = JSON.parse(String(e.data)) as CdpMsg;
  const cb = m.id != null ? pending.get(m.id) : undefined;
  if (cb && m.id != null) {
    pending.delete(m.id);
    cb(m);
  } else events.forEach((f) => f(m));
});
function send(method: string, params: Json = {}, sessionId?: string): Promise<Json> {
  const i = ++id;
  ws.send(JSON.stringify({ id: i, method, params, sessionId }));
  return new Promise((res, rej) =>
    pending.set(i, (m) => (m.error ? rej(new Error(`${method}: ${m.error.message}`)) : res(m.result ?? {})))
  );
}
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));
const str = (v: unknown) => (typeof v === "string" ? v : "");

const targetId = str((await send("Target.createTarget", { url: "about:blank" })).targetId);
const sessionId = str((await send("Target.attachToTarget", { targetId, flatten: true })).sessionId);
await send("Page.enable", {}, sessionId);
await send("Runtime.enable", {}, sessionId);
const consoleErrors: string[] = [];
events.push((m) => {
  const p = m.params ?? {};
  if (m.method === "Runtime.exceptionThrown") {
    consoleErrors.push(JSON.stringify(p.exceptionDetails ?? "exception").slice(0, 300));
  }
  if (m.method === "Runtime.consoleAPICalled" && p.type === "error") {
    consoleErrors.push(JSON.stringify(p.args ?? []).slice(0, 300));
  }
});

for (const [size, w, h, mobile] of SIZES) {
  for (const theme of THEMES) {
    await send(
      "Emulation.setDeviceMetricsOverride",
      { width: w, height: h, deviceScaleFactor: mobile ? 2 : 1, mobile },
      sessionId,
    );
    await send("Emulation.setEmulatedMedia", { features: [{ name: "prefers-color-scheme", value: theme }] }, sessionId);
    for (const v of VIEWS) {
      const url = `${BASE}${BASE.includes("?") ? "&" : "?"}theme=${theme}#/${v}`;
      await send("Page.navigate", { url }, sessionId);
      await sleep(1800);
      if (EVAL) {
        await send("Runtime.evaluate", { expression: EVAL, awaitPromise: true }, sessionId);
        await sleep(500);
      }
      let clip: Json | undefined = undefined;
      if (FULL) {
        const m = await send("Page.getLayoutMetrics", {}, sessionId);
        const size = (m.cssContentSize ?? m.contentSize) as { height?: number } | undefined;
        const ch = Math.ceil(size?.height ?? h);
        await send("Emulation.setDeviceMetricsOverride", {
          width: w,
          height: Math.max(h, ch),
          deviceScaleFactor: mobile ? 2 : 1,
          mobile,
        }, sessionId);
        await sleep(600);
        clip = { x: 0, y: 0, width: w, height: Math.max(h, ch), scale: 1 };
      }
      const shot = await send("Page.captureScreenshot", {
        format: "png",
        ...(clip ? { clip, captureBeyondViewport: true } : {}),
      }, sessionId);
      const file = `${OUT}/${v.replace(/[^a-z0-9]+/gi, "_")}_${size}_${theme}${SUFFIX}.png`;
      await Deno.writeFile(file, Uint8Array.from(atob(str(shot.data)), (c) => c.charCodeAt(0)));
      console.log(file);
      if (FULL) {
        await send("Emulation.setDeviceMetricsOverride", {
          width: w,
          height: h,
          deviceScaleFactor: mobile ? 2 : 1,
          mobile,
        }, sessionId);
      }
    }
  }
}
if (consoleErrors.length) console.log(`console errors:\n${consoleErrors.join("\n")}`);
else console.log("no console errors");
ws.close();
chrome.kill();
await Deno.remove(profile, { recursive: true }).catch(() => {});
