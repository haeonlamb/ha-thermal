# Ingress HTTP API (service ⇄ web UI)

All paths are **relative** (the UI is served under the Home Assistant ingress prefix
`/api/hassio_ingress/<token>/`), e.g. `fetch("api/state")`. JSON only. Times are unix seconds
(UTC); the UI formats them in KST. Temperatures in °C. Missing values are `null`.

The service only accepts requests from the Supervisor ingress proxy (172.30.32.2) unless
`service.http.allow_any` is set (development). Ingress already requires a Home Assistant admin
(`panel_admin: true`).

Every response carries the HTTP `Date` header; the UI compares server timestamps (`now`) with
the server clock estimated from it, so a client whose clock is off does not misjudge freshness.

## GET `/healthz` — Supervisor watchdog

`200 ok` while the controller loop completes steps, `503` when it has stalled. Outside the IP
guard (the watchdog calls the add-on's own address); it reveals nothing but liveness.

## GET `api/state` — overview (polled every 10 s)

```jsonc
{
  "version": "0.2.0",
  "dry_run": true,              // observe mode (관찰 모드): recommendations are computed and logged, no device commands
  "now": 1795871234,
  "mode": "heating",            // heating | cooling | neutral (season lock)
  "kill_switch": true,          // switch.smart_heating_enabled
  "safety_stop": null,          // or { "since": ts, "reason": "heater unavailable: 침실" }
  "connection": { "ha": true, "mqtt": true },
  "outdoor": { "t": 9.3, "wind_kmh": 13.3, "rh": 90 },
  // home | away | unknown. "unknown" = no usable signal, or trust below the policy's threshold
  // (service.presence.house_trust). Trust, signal source and timing are never exposed.
  "persons": [ { "id": "parent_a", "name": "부모A", "state": "home" } ],
  "rooms": [ {
    "id": "living", "name": "거실",
    "heating_enabled": true,          // per-room heating switch (off | on)
    "cool_mode": "assist",            // off | assist | auto (only meaningful with an aircon)
    "reading": 23,                    // heater thermostat (1 °C)
    "fine": 23.4,                     // 0.1 °C room sensor, null if none
    "humidity": 45,
    "setpoint": 20,                   // heater setpoint (10 = away)
    "target": 19,                     // controller target (null = uncertain)
    "heater": { "available": true, "mode": "heat", "preset": "none" },
    "aircon": { "available": true, "mode": "off", "setpoint": 28, "current": 24.1, "target": null } ,  // or null
    "occupancy": "asleep",            // unknown | away | absent | asleep | active | idle
    "stage": "early",                 // awake | early | deep | prewake
    "status": "applied",              // see status table
    "status_text": "적용됨",
    "reason": "잠든 직후라 19°, 바깥 9°라 보정 없음",   // one plain sentence (see below)
    "hold_until": null,
    "bed_est": "23:45", "wake_est": "06:30",   // learned (null if not a sleeping room)
    "next_change": { "ts": 1795880000, "to": 20, "why": "기상 준비" },   // or null
    "plan": [ { "ts": 1795880000, "target": 20, "setpoint": 20, "label": "기상 준비" } ],  // next 12 h, change points only
    "compare": {                      // observe mode with service.compare_entity only, else null
      "yaml_target": 19,              // the legacy YAML sensor's value
      "ours": 19,                     // this service's target; null while the room is in away
      "away": false,                  // wall-pad or whole-house away: not compared
      "samples": 312,                 // minutes compared since the service started
      "agree_pct": 95                 // share of those minutes within ±0.5 °C; null before the first
    }
  } ],
  "last_change": { "ts": 1795870000, "text": "11-28 00:10 침실 20→19 수면" },
  "queue": { "pending": 0, "sent_last_hour": 1, "last_bus_ts": 1795870000 },
  "refit": { "last": 1795000000, "next": 1797000000, "running": false }
}
```

Status values (`status` → Korean `status_text`): `applied` 적용됨 · `commanded` 방금 조정 ·
`room_warm` 방이 따뜻해 그대로 · `manual_hold` 직접 바꾼 설정 유지 · `away` 외출 모드 ·
`waiting` 곧 조정 · `quiet_hours` 밤 조용한 시간 · `mild_outside` 바깥이 따뜻함 ·
`uncertain` 재실 확인 중 · `unavailable` 장치 응답 없음 · `aircon_on` 에어컨 가동 중 ·
`disabled` 꺼짐.

Occupancy words in the UI: `active` 활동 중 · `idle` 조용함 · `absent` 방 비어 있음 · `asleep` 자는
중 · `away` 집 비움 · `unknown` 재실 확인 중.

`reason` reads as one sentence: the situation and its base temperature, then the outdoor
adjustment, then the preference adjustment, then the final target when those moved it, e.g.
"방을 쓰는 중이라 20°, 바깥이 −8°로 추워서 +1°, 평소 직접 올리는 편이라 +1° → 추천 22°".

`compare` counts at most one comparison per minute per room (the snapshot is refreshed on every
step and on events, so counting per refresh would weight busy minutes), and skips minutes in
away mode, where both controllers simply hold the away preset. The UI shows
"기존 자동화 추천 N° · 일치율 P% (최근 n시간)", or "기존 자동화도 외출 유지" in away.

## GET `api/timeline?room=<id>&hours=48&ahead=12`

```jsonc
{
  "room": "living", "from": ts, "to": ts, "now": ts, "step_s": 300,
  "t": [ts, ...],                 // history grid (5-min)
  "reading": [23, ...], "fine": [23.4, ...], "setpoint": [20, ...], "target": [19, ...], "outdoor": [9.1, ...],
  "bands": [ { "from": ts, "to": ts, "kind": "sleep" } ],   // sleep | away | hold | quiet | absent
  "commands": [ { "ts": ts, "label": "20→21", "ok": true, "dry_run": false } ],
  "forecast": { "t": [ts, ...], "reading": [..], "setpoint": [..], "target": [..] }   // next `ahead` h (model + policy)
}
```

## GET `api/learning`

```jsonc
{
  "sleep": [ {
    "room": "bedroom", "name": "침실", "person": "부모A",
    "onset": { "weekday": { "est": "23:45", "n": 5, "learned": true, "values": [23.5, 23.8] },
               "weekend": { "est": "00:10", "n": 2, "learned": false, "values": [24.1, 24.3] } },
    "wake":  { "weekday": { ... }, "weekend": { ... } },
    "events": [ { "ts": ts, "kind": "onset", "value": 23.6 } ]      // onset | wake | retract
  } ],
  "arrival": [ { "person": "parent_a", "name": "부모A",
                 "weekday": { "median": 21.5, "p20": 20.8, "p80": 21.8, "n": 7, "values": [..] },
                 "weekend": null } ]
}
```
Values are decimal hours (onset > 24 = after midnight). Presence is not part of this endpoint:
the Learning view summarises it for the household from `api/state.persons`.

## GET `api/model`

```jsonc
{
  "heating": {
    "rule": "on:y<sp off:y>=sp",   // fitted wall-pad rule; the UI words it ("온도계가 설정보다 낮으면 켜지고 …")
    "last_refit": ts, "next_refit": ts, "running": false,
    "rooms": [ {
      "room": "living", "name": "거실", "kind": "2R2C+풍속+일사",
      "params": { "k_fa": 0.263, "h": 8.47, "k_o": 0.187 },
      "derived": { "tau_fast_h": 0.55, "tau_slow_h": 9.0, "heatup_c_per_h": 0.82, "equilibrium_0c": 21.2 },
      "validation": { "rmse_1h": 0.43, "rmse_6h": 0.83, "persistence_1h": 0.41, "persistence_6h": 1.25, "fold": "last 30% held out" },
      "history": [ { "ts": ts, "accepted": true, "rmse_old": 0.51, "rmse_new": 0.47, "note": "" } ]
    } ],
    "policy": { "summary": "…", "params_version": "2026-11-28T02:00", "versions": [ { "id": "…", "ts": ts, "note": "…", "current": true } ] },
    "simulation": { "history_events": 0, "cold_snap_events": 8, "mc_p95_per_week": 4.39, "cmds_per_day": 7.9 }
  },
  "cooling": { /* produced by the cooling module, see below */ }
}
```

`cooling` (from the cooling analysis, may be `null` before the first run):
```jsonc
{
  "fitted": ts,
  "rooms": [ { "room": "living", "name": "거실",
               "pulldown_c_per_h": 1.2, "gain": { "ua_out": 0.05, "solar": 0.3, "r2": 0.6 },
               "kwh_per_c_hour": 0.16, "validation": { "rmse_c": 0.4, "r2": 0.7, "n": 800 } } ],
  "energy_model": { "r2": 0.88, "holdout_r2": 0.85, "note": "…" },
  "tariff": { "name": "KEPCO 주택용 저압", "month_kwh_baseline": 350 },
  "pareto": { "house": [ { "label": "assist", "cost_month": 41000, "discomfort": 2.1, "noticeable": 0 } ],
              "rooms": { "living": [ ... ] }, "knee": { "label": "assist+dry", "cost_month": 38000 } },
  "summary": { "jul": { "kwh_saved": 30, "won_saved": 9000, "ci": [5000, 13000] }, "aug": { ... } }
}
```

## GET `api/settings` / POST `api/settings`

```jsonc
{
  "safe_bounds": { "heating": [16, 25], "cooling": [22, 30] },
  "heating": { "rooms": [ { "room": "living", "name": "거실", "enabled": true,
                            "awake": 20, "idle": 20, "deep": 20,
                            "band": [19, 22], "sleep_band": null } ] },
  "cooling": {
    "rooms": [ { "room": "living", "name": "거실", "mode": "assist",
                 "tradeoff": { "off":    { "dcost_month": 0,     "comfort": 3.2, "noticeable": 0,
                                           "variant": "끔 (가족이 쓰는 그대로)", "detail": "" },
                               "assist": { "dcost_month": -4000, "comfort": 1.1, "noticeable": 0,
                                           "variant": "보조: 잘 때 1° 높게, 일어나기 전 되돌림",
                                           "detail": "잘 때 1° 높게, 일어나기 전 되돌림" },
                               "auto":   { "dcost_month": 2500,  "comfort": 0.4, "noticeable": 1, … } } } ],
    "sleep_offset_early": 1, "sleep_offset_deep": 2, "precool": false, "off_after_empty_min": 30
  },
  "tariff": { /* editable tariff parameters */ }
}
```
Trade-off fields: `dcost_month` is the change of the July–August mean monthly bill against
`off` (the family's own use), `comfort` a simulated discomfort index per day (lower is better;
the UI shows it relative to `off`, e.g. "7% 줄어듦"), `noticeable` the simulated events per month
the family would notice. `detail` is the variant without its mode prefix (older studies only
send `variant`).

POST takes the same shape (partial objects allowed) and returns the validated result or
`400 {"error": "…"}` (e.g. a target outside its band, a band outside the safe bounds).

## Actions (POST, JSON body, return the new `api/state`)

| Path | Body | Effect |
|---|---|---|
| `api/kill_switch` | `{ "on": bool }` | same as `switch.smart_heating_enabled` |
| `api/room/<id>/heating` | `{ "on": bool }` | per-room heating switch |
| `api/room/<id>/cooling` | `{ "mode": "off"\|"assist"\|"auto" }` | per-room cooling mode |
| `api/safety_reset` | `{}` | clear a latched safety stop |
| `api/refit` | `{}` | start a refit now (no-op if running) |
| `api/rollback` | `{ "id": "<version id>" }` | restore earlier model/params |

## GET `api/log?limit=300&kind=<kind>&room=<id>`

```jsonc
[ { "ts": ts, "kind": "command", "room": "bedroom", "text": "침실 20→19 (수면 초반)", "ok": true } ]
```
Kinds: `decision` (target changed), `command` (sent, or `[관찰 모드] … 보낼 예정` in observe
mode), `verify`, `guard` (rejected by a rule), `manual` (human/automation change → hold), `learn`
(sleep and arrival times), `season`, `refit`, `system`. Presence changes are not logged per person.
