# ha-thermal web UI (ingress panel "스마트 난방")

Preact + TypeScript + uPlot, built with Vite under Deno. No CDNs and no font downloads (Roboto is used only if installed
locally, with Korean system fallbacks). The built bundle in `dist/` is embedded into the service and served under the
Home Assistant ingress prefix, so every URL is relative (`api/state`, `./assets/...`). API contract: `../docs/api.md`.

```sh
deno install            # once (node_modules from package.json + deno.lock, exact versions)
deno task dev           # http://127.0.0.1:5173 - UI against the mock API (mock/*.json)
deno task check         # what CI runs: fmt --check, deno lint, jsx-a11y lint, strict type-check,
                        # WCAG contrast check of the theme tokens, production build
deno task build         # build only -> dist/ (~141 kB JS / 26 kB CSS, ~61 kB gzip)
deno task preview       # serve dist/ with the mock API on :4173
deno run -A scripts/screenshots.ts --base http://127.0.0.1:4173/ --out ./shots --full
                        # headless Chrome via DevTools protocol: 390x844 @2x and 1440x900,
                        # light and dark, all views (works against the real service too)
```

## Structure

| Path                     | Purpose                                                                                                                                           |
| ------------------------ | ------------------------------------------------------------------------------------------------------------------------------------------------- |
| `src/app.tsx`            | shell: header, tab navigation (ARIA tablist, top on desktop, bottom on phones), theme                                                             |
| `src/views/*`            | one file per view (개요, 기록, 학습, 모델, 설정, 로그); `settingsModel.ts` holds settings validation and the plain-language effect of each change |
| `src/components/*`       | primitives (`ui.tsx`), room card, uPlot time chart, SVG plots, skeletons, icons                                                                   |
| `src/styles.css`         | Home Assistant default-theme tokens (light/dark) and all styles                                                                                   |
| `mock/`                  | fixtures in the service's shapes (generic names) + a Vite middleware serving them                                                                 |
| `scripts/contrast.ts`    | checks every text/UI colour pair in `styles.css` against WCAG AA                                                                                  |
| `scripts/screenshots.ts` | screenshot tool                                                                                                                                   |

## Conventions

- TypeScript `strict` + `noUncheckedIndexedAccess`; `deno lint` (recommended, jsx, react) and `eslint-plugin-jsx-a11y`
  (strict) must be clean. eslint is pinned to 9.x because `eslint-plugin-jsx-a11y` 6.x supports eslint up to 9.
- Every interactive element is a native `button`/`input`/`select` with a >= 44 px target, visible focus, and the
  matching ARIA pattern: switches (`role="switch"`), radio groups and the view tabs with roving focus and arrow keys,
  native `<dialog>` (Escape closes, focus trapped).
- Every number is labelled (방 온도 / 설정 / 추천 …) and every automatic decision shows the service's own reason
  (`status_text`, `reason`).
- Theme: follows the system by default; the header toggle is remembered per viewer (localStorage, failures ignored).
  `?theme=dark|light` forces one for a single page view.
- Deep link: `#/timeline?room=<id>`.
