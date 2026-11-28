// WCAG contrast check of the theme tokens in src/styles.css (light and dark).
// Text pairs must reach 4.5:1 (AA, normal text); UI component pairs 3:1 (WCAG 1.4.11).
//   deno run --allow-read scripts/contrast.ts

type RGB = [number, number, number];

const css = await Deno.readTextFile(new URL("../src/styles.css", import.meta.url));

function block(selector: string): Record<string, string> {
  const i = css.indexOf(`${selector} {`);
  if (i < 0) throw new Error(`selector ${selector} not found`);
  const body = css.slice(i, css.indexOf("}", i));
  const out: Record<string, string> = {};
  for (const m of body.matchAll(/(--[a-z0-9-]+):\s*([^;]+);/g)) {
    const [, k, v] = m;
    if (k && v) out[k] = v.trim();
  }
  return out;
}

function parse(c: string): { rgb: RGB; a: number } {
  const hex = /^#([0-9a-f]{6})$/i.exec(c);
  if (hex?.[1]) {
    const n = parseInt(hex[1], 16);
    return { rgb: [(n >> 16) & 255, (n >> 8) & 255, n & 255], a: 1 };
  }
  const rgba = /^rgba?\(([^)]+)\)$/.exec(c);
  if (rgba?.[1]) {
    const p = rgba[1].split(",").map((x) => Number(x.trim()));
    return { rgb: [p[0] ?? 0, p[1] ?? 0, p[2] ?? 0], a: p[3] ?? 1 };
  }
  throw new Error(`unsupported colour ${c}`);
}

function over(fg: { rgb: RGB; a: number }, bg: RGB): RGB {
  return [0, 1, 2].map((i) => fg.rgb[i]! * fg.a + bg[i]! * (1 - fg.a)) as RGB;
}

function lum([r, g, b]: RGB): number {
  const f = (v: number) => {
    const s = v / 255;
    return s <= 0.03928 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  };
  return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b);
}

function ratio(a: RGB, b: RGB): number {
  const [x, y] = [lum(a), lum(b)].sort((p, q) => q - p) as [number, number];
  return (x + 0.05) / (y + 0.05);
}

// [foreground, background (tints are composited over the card), minimum ratio, note]
const PAIRS: [string, string, number, string][] = [
  ["--primary-text-color", "--card-background-color", 4.5, "body text"],
  ["--primary-text-color", "--primary-background-color", 4.5, "body text on page"],
  ["--primary-text-color", "--secondary-background-color", 4.5, "text on panels"],
  ["--secondary-text-color", "--card-background-color", 4.5, "secondary text"],
  ["--secondary-text-color", "--primary-background-color", 4.5, "secondary text on page"],
  ["--secondary-text-color", "--secondary-background-color", 4.5, "secondary text on panels"],
  ["--primary-text", "--card-background-color", 4.5, "primary-coloured text"],
  ["--primary-text", "--primary-tint", 4.5, "selected text on tint"],
  ["--on-primary", "--primary-strong", 4.5, "filled button label"],
  ["--card-background-color", "--error-text", 4.5, "danger button label"],
  ["--success-text", "--success-tint", 4.5, "ok chip"],
  ["--info-text", "--info-tint", 4.5, "info chip"],
  ["--warning-text", "--warning-tint", 4.5, "warning chip"],
  ["--error-text", "--error-tint", 4.5, "error chip"],
  ["--muted-text", "--muted-tint", 4.5, "neutral chip"],
  ["--heat-text", "--heat-tint", 4.5, "heating chip"],
  ["--cool-text", "--cool-tint", 4.5, "cooling chip"],
  ["--heat-text", "--card-background-color", 4.5, "heating text"],
  ["--cool-text", "--card-background-color", 4.5, "cooling text"],
  ["--success-text", "--card-background-color", 4.5, "ok text"],
  ["--warning-text", "--card-background-color", 4.5, "warning text"],
  ["--error-text", "--card-background-color", 4.5, "error text"],
  ["--primary-ui", "--card-background-color", 3, "toggle / focus ring / selection on cards (UI)"],
  ["--primary-ui", "--primary-background-color", 3, "focus ring on the page (UI)"],
  ["--primary-ui", "--secondary-background-color", 3, "focus ring on panels and segmented controls (UI)"],
  ["--primary-ui", "--muted-tint", 3, "focus ring on the stale notice (UI)"],
  ["--primary-ui", "--error-tint", 3, "focus ring on error notices (UI)"],
  ["--primary-ui", "--warning-tint", 3, "focus ring on warning notices (UI)"],
  ["--input-border", "--card-background-color", 3, "input borders (UI)"],
  ["--chart-reading", "--card-background-color", 3, "chart line (graphics)"],
  ["--chart-fine", "--card-background-color", 3, "chart line (graphics)"],
  ["--chart-setpoint", "--card-background-color", 3, "chart line (graphics)"],
  ["--chart-target", "--card-background-color", 3, "chart line (graphics)"],
  ["--chart-outdoor", "--card-background-color", 3, "chart line (graphics)"],
  ["--chart-now", "--card-background-color", 3, "now line (graphics)"],
];

const light = block(":root");
const dark = { ...light, ...block(':root[data-theme="dark"]') };
let failed = 0;
for (const [name, theme] of [["light", light], ["dark", dark]] as const) {
  const card = parse(theme["--card-background-color"] ?? "#ffffff").rgb;
  const resolve = (v: string): RGB => {
    const raw = theme[v];
    if (!raw) throw new Error(`${name}: ${v} undefined`);
    return over(parse(raw), card);
  };
  for (const [fg, bg, min, note] of PAIRS) {
    const r = ratio(resolve(fg), resolve(bg));
    const ok = r >= min;
    if (!ok) failed++;
    console.log(
      `${ok ? "ok  " : "FAIL"} ${name.padEnd(5)} ${r.toFixed(2).padStart(5)} >= ${min}  ${fg} on ${bg}  (${note})`,
    );
  }
}
if (failed) {
  console.error(`${failed} contrast pair(s) below WCAG AA`);
  Deno.exit(1);
}
console.log("all contrast pairs meet WCAG AA");
