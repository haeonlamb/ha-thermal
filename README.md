# ha-thermal

Smart floor heating (온돌) and aircon cooling for Home Assistant, built on a data-driven
thermal model and validated in closed-loop simulation. The policy the simulator validates is the
same code the add-on runs in production, so the two stay in parity by construction.

[한국어 안내는 아래에 있습니다](#한국어)

## What it does

- **Heating**: a per-room target from occupancy, a learned sleep window (early, deep, pre-wake)
  and a bounded preference nudge. It moves the wall-pad setpoint in 1 °C steps, at most once per
  30 minutes per room, and only when the change would actually matter (the "lazy rule").
- **Cooling**, off / assist / auto per room. Assist, the default, only adjusts an aircon that a
  person switched on: a warmer sleep curve, dry mode when humid, a return before waking. It never
  switches a unit on or off. Auto may switch units on and off, using the tariff-aware rules from
  the summer study.
- **Observe mode first** (option `dry_run`, on for a new install): the add-on computes and logs
  its recommendations and compares them with an existing automation, but never touches a device.
- **Unobtrusive**:
  - manual changes are respected and put the room on hold;
  - a person-set away mode on the wall pad is never overridden;
  - no notifications;
  - when signals are uncertain, it does nothing.
- **Safe on fragile buses**: every device command goes through one queue that re-checks the rules
  right before sending:
  - season lock (heating and cooling are mutually exclusive);
  - kill switch and per-room switches;
  - per-device budget and ≥ 15 s between commands on the bus;
  - quiet hours (01:30–05:00) and the lazy rule;
  - 1 °C steps, manual hold and wall-pad away.

  After each command it verifies the new state within 20 s, without retrying. Two failed
  verifications, or several heaters going offline at once, latch a safety stop.
- **Self-maintaining**: once a month it fetches the recorder history over the WebSocket API,
  re-fits each room model and keeps the new one only if hold-out error improves. It then
  re-optimises the controller within the comfort bands. Every version can be rolled back.
- **Ingress UI** (Korean, light/dark, mobile-first):
  - overview, with tonight's plan;
  - 48 h + 12 h timeline;
  - learned sleep and arrival times;
  - model and validation;
  - settings, including the simulated cost and comfort trade-off per cooling mode;
  - decision log.

## Architecture

```mermaid
flowchart LR
  subgraph HA[Home Assistant Core]
    WS[(WebSocket API)]
    MQ[(Mosquitto)]
  end
  subgraph Service[ha-thermal-service add-on]
    C[ha client\nreconnect + backoff] --> S[state store\ncontext origin]
    S --> O[observe\npresence trust, activity]
    O --> P[core policy\nheating + cooling]
    P --> Q[command queue\nguard, pacing, verify]
    Q -->|call_service| C
    P --> X[snapshots]
    X --> M[MQTT discovery]
    X --> W[ingress web UI\naxum + embedded assets]
    R[monthly refit\nfit + optimise] --> P
  end
  WS <--> C
  M --> MQ
  subgraph Sim[ha-thermal-sim + CLI]
    PL[fitted plant] --> SIM[closed-loop simulator]
    SIM --> P2[the same core policy]
  end
```

```
crates/core     model, Kalman fit, policy (heating, learners), cooling, presence, season, guard
crates/sim      simulator, household scenarios, optimiser, cooling study; drives core::policy
crates/cli      `ha-thermal` analysis CLI (recorder snapshot, read-only)
crates/service  `ha-thermal-service` add-on runtime (tokio, WebSocket, MQTT, axum)
web/            ingress UI (Vite + Preact + uPlot, built with deno, embedded in the binary)
addon/          Home Assistant local add-on manifest
```

See [ARCHITECTURE.md](ARCHITECTURE.md) for the data flow, the timing model and the invariants,
and [docs/api.md](docs/api.md) for the UI API.

## Parity between simulation and production

- The simulator drives `ha_thermal_core::policy::heating::HeatingPolicy` through
  `ha_thermal_sim::adapter::CoreHeating`, which builds the same `Observation` the service builds
  from live states.
- Configured with the original study's semantics, the generic policy reproduces the original
  simulation results bit for bit: three parameter sets, four nominal scenarios and Monte-Carlo
  runs (`crates/sim/tests/parity_private.rs`, which needs private data).
- An integration test (`crates/service/tests/replay.rs`) replays a household day through the real
  service against a mock Home Assistant WebSocket server on a virtual clock. It checks two things:
  - the emitted commands equal the offline pipeline's commands;
  - no rule is ever violated: quiet hours, spacing, budget, season, kill switch, wall-pad away,
    manual hold, an unavailable heater and the safety stop.

## Quick start

Rust 1.99 is pinned in `rust-toolchain.toml` (rustup installs it on first use).

```sh
# web UI (needs deno 2.9)
(cd web && deno install --frozen && deno task build)
# everything
cargo build --release --workspace
cargo test --release --workspace

# analysis on a recorder snapshot (read-only)
./target/release/ha-thermal --config my-home.yaml --db snapshot.db extract
./target/release/ha-thermal --config my-home.yaml fit
./target/release/ha-thermal --config my-home.yaml optimize
./target/release/ha-thermal --config my-home.yaml simulate --mc 30
./target/release/ha-thermal --config my-home.yaml cooling --mc 30

# the service against a development Home Assistant, in observe mode (no device commands)
./target/release/ha-thermal-service --config my-home.yaml --data ./data --dry-run --no-mqtt \
  --ha-url ws://homeassistant.local:8123/api/websocket --ha-token-file ~/.ha_token --port 8099
```

[examples/config.example.yaml](examples/config.example.yaml) documents the configuration with
generic names: rooms and their entities, people and their presence sources, the household
description for the simulator, the cooling and tariff inputs, and the `service:` options.

## Privacy

- The service never reads coordinates. Location attributes of `person`, `device_tracker` and
  `zone` entities are dropped on ingest; presence uses zone states, Wi-Fi SSIDs and router
  trackers only.
- The UI shows each person only as home, away or 확인 중 (no usable signal, or trust below the
  policy's threshold). Trust scores, signal sources, timing, locations and battery levels stay
  inside the service.
- This repository contains no household data. Snapshots, reports, fitted models and tuned
  parameters live outside it (see `.gitignore`).

## Deployment

See [DEPLOY.md](DEPLOY.md). The image is built by GitHub Actions on a native arm64 runner, never
on the Home Assistant host: a `vX.Y.Z` tag publishes `ghcr.io/haeonlamb/ha-thermal:X.Y.Z` and
`:latest` (a released version is never overwritten), a push to `main` publishes `:sha-<commit>`
and `:edge`.

## License

MIT

---

## 한국어

**ha-thermal**은 집의 실측 데이터로 만든 열모델을 바탕으로, Home Assistant에서 온돌 난방과 에어컨
냉방을 가족의 생활에 맞춰 조용히 조절하는 애드온입니다. 시뮬레이터에서 검증한 정책 코드와 실제로
도는 코드가 같아서, 시뮬레이션 결과가 곧 실제 동작입니다.

- **난방**:
  - 방마다 재실, 학습한 수면 시간(초반·깊은 수면·기상 준비), 선호를 반영해 목표 온도를 정합니다.
  - 월패드 설정은 1 °C씩, 방당 30분에 한 번까지만 바꿉니다.
  - 바꿔도 효과가 없을 때는(방이 이미 따뜻할 때) 그대로 둡니다.
- **냉방**: 방마다 끔, 보조, 자동 중에서 고릅니다.
  - 보조(기본값)는 사람이 켠 에어컨만 조절합니다. 수면 중에는 조금 따뜻하게 두고, 습하면 제습으로
    바꾸고, 기상 전에 원래 설정으로 되돌립니다. 에어컨을 켜거나 끄지는 않습니다.
  - 자동은 여름 데이터 시뮬레이션에서 찾은 규칙에 따라 켜고 끌 수 있습니다.
- **관찰 모드로 시작합니다**: 새로 설치하면 추천만 계산하고 기록하며, 기존 자동화와 비교합니다.
  보일러·에어컨은 건드리지 않습니다.
- **생활을 방해하지 않습니다**:
  - 사람이 직접 바꾼 설정은 존중하고 그 방을 잠시 그대로 둡니다.
  - 월패드에서 직접 켠 외출 모드는 건드리지 않습니다.
  - 알림을 보내지 않습니다.
  - 신호가 불확실하면 아무것도 하지 않습니다.
- **버스를 보호합니다**: 모든 명령은 하나의 큐를 거치고, 보내기 직전에 규칙을 다시 확인합니다.
  - 시즌 잠금(난방과 냉방은 동시에 하지 않음), 킬스위치, 방별 스위치
  - 방별 예산과 버스 간격 15초 이상
  - 야간 조용시간(01:30–05:00), 1 °C 단계, 수동 유지, 외출 모드

  명령 뒤에는 20초 안에 상태를 확인하고, 다시 보내지 않습니다. 확인 실패가 두 번 이어지거나 보일러
  여러 대가 동시에 응답하지 않으면 안전 정지가 걸립니다.
- **매달 스스로 다시 학습합니다**: 기록으로 열모델을 다시 맞추고, 검증 오차가 줄어들 때만 새 값을
  씁니다. 언제든 이전 버전으로 되돌릴 수 있습니다.
- **관리자 패널 「스마트 난방」**에서 볼 수 있는 것:
  - 개요(오늘 밤 계획)
  - 기록(48시간 실측과 12시간 예측)
  - 학습(수면·귀가 시각)
  - 모델과 검증
  - 설정(냉방 모드별 예상 요금과 쾌적 차이)
  - 결정 로그

배포 방법은 [DEPLOY.md](DEPLOY.md)에 있습니다.
