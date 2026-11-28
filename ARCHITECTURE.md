# Architecture

## Principles

1. **One policy, two drivers.** `ha_thermal_core::policy` and `ha_thermal_core::cooling` are pure,
   deterministic state machines: `step(&Observation) -> (targets, intents)`. The simulator and the
   service both build an `Observation` and call the same `step`. I/O lives only at the edges.
2. **One path to the devices.** Every device command is an intent that goes into the service's
   command queue, which re-checks every rule (`core::guard::check`) against live state before
   sending. The simulator evaluates the same guard and asserts that it never rejects an intent.
3. **Do nothing when unsure.** Unknown presence, an unavailable heater, a failed verification or a
   lost connection all lead to *no command*, never to a guess.
4. **People win.** Changes by people (wall pad, HA app, HomeKit) and by other automations put the
   room on hold; switching a heater or aircon on counts as such a change. A person-set wall-pad
   away is never touched, and nothing is fought.
5. **Safety invariants are constants.** Quiet hours (01:30–05:00 KST), the per-device budget
   (30 min, heaters and aircons), bus spacing (15 s), the target dwell (≥ 25 min), whole-house
   away only from 21 °C outdoors, the away-exit settle time (10 min) and the season lock live in
   `core::safety` / `core::guard`. No parameter file, refit, optimiser or setting can change them:
   `HeatingParams::enforce_safety` raises the legacy-replica parameters to the floors on every
   production path, and the guard enforces them again before each send.
   One deliberate exception: the away exit (AwayOff) is exempt from the 30-min per-device
   budget, so a returning family gets its rooms back at once (arrival comfort). It still waits
   the 10-min settle time after the away entry of that heater and obeys every other rule.
6. **Fail closed.** Unreadable safety state starts latched; an unreadable command ledger makes
   every device wait its budget; a command whose ledger entry cannot be written is not sent; a
   latch that cannot be written holds in memory, is flagged in the API and retried every step.

## Crates

| Crate | Responsibility | I/O |
|---|---|---|
| `core` | thermal model + Kalman likelihood + fitting; heating policy and learners; cooling policy, comfort, tariff; presence trust; season lock; safety constants; command guard; history abstraction + 1-min extraction | none (pure) except reading optional files in `comfort` / `weather` |
| `sim` | closed-loop simulator, household scenarios (recorded / synthetic / Monte-Carlo), optimiser, cooling study | none |
| `cli` | `ha-thermal`: analysis on a recorder snapshot (SQLite, read-only), reports | files |
| `service` | `ha-thermal-service`: WebSocket client, store, controller, queue, MQTT, web, refit, persistence, task supervision | network, `/data` |

## Service data flow

```
HA WebSocket ─► ha.rs (reconnect, request/response by id, events)
                 │ state_changed / automation_triggered / script_started / homeassistant_started
                 ▼
             store.rs  entity states (location attributes dropped) + context bookkeeping
                 │     origin of a change: ours (context id / device echo) · automation · human
                 ▼
     controller (single task, owns all mutable policy state)
       ├─ clock        wall-clock jump -> no control for one period
       ├─ observe.rs   presence trust (SSID > GPS zone > router; below MIN_TRUST = unknown),
       │               activity (human vs automation), heater/aircon state -> Observation
       ├─ season lock  (calendar window ∩ optional HA entity, overlap by 24-h outdoor mean;
       │               the previous season is kept until a day of samples exists)
       ├─ anomaly      heater unavailable -> pause; >=2 unavailable -> latched safety stop
       │               (not within 5 min of a (re)connect or HA start; latch persisted)
       ├─ core policy  heating.step / cooling.step -> targets + intents; current holds -> Shared
       ├─ forecast.rs  clone of the live policy run 12 h ahead on each room's fitted model
       └─ snapshots    -> web API JSON, MQTT states, timeline (5-min, 72 h)
                 │ intents (with the device state they were decided on)
                 ▼
             queue.rs (single task, owns the bus)
               device changed since the decision -> dropped (heaters and aircons)
               guard::check with the hold as it is now -> Wait (bus spacing, away-exit settle)
                 | Reject (logged) | Allow
               ledger.json written (write-ahead; not written -> not sent) -> call_service
                 -> verify within 20 s (no retry)
               2 consecutive failures -> safety stop
                 │ executed (applied / unverified / rejected(reason) / stale)
                 └──────────► controller (policy feedback: not applied -> 60-min hold)

mqtt.rs   event loop polled in its own task; try_publish; outbox coalesced by topic;
          discovery + every state republished after a (re)connect
web.rs    ingress API (IP-guarded) + GET /healthz (200 iff a controller step completed < 3 min ago);
          a port that cannot be bound is retried with back-off (the controller keeps running)
boot.rs   every long-running task supervised: one ending or panicking -> exit non-zero
          (release builds abort on panic); the Supervisor restarts the add-on
```

The controller and the queue are separate tasks, so a slow device verification never delays the
evaluation of the other rooms. They share only the live gates (kill switch, season, settings,
safety stop, command ledger) through `app::Shared`.

## Timing

- The controller evaluates on every minute tick (`:00.5`) and two seconds after any relevant
  state change. Every periodic action in the policy is guarded per minute or per day, so extra
  evaluations change nothing. The controller period (10 min) runs at most once per period. A
  boundary minute that was never evaluated (a late tick on a busy host) is caught up once; in the
  minute-stepped simulator this never happens, so parity holds.
- All time goes through `clock::Clock`. Production reads the system wall clock on every call
  (NTP corrections and suspends are followed) and compares it with the monotonic clock: a jump
  of more than 2 min is logged and control is skipped for one controller period; after a jump
  back, event times later than now (ledger, policy budgets, dwell, away settle) are clamped to
  now, so devices are not blocked until real time catches up. Tests run on a
  virtual clock driven by a paused tokio runtime with Home Assistant on an in-memory pipe
  (deterministic, no waiting); offline replays use a manual clock.

## Origin of a change (manual-override detection)

Measured on the live system: Home Assistant writes the MQTT climate state of our own command with
the **calling service's context id**. Time-triggered automations have no `parent_id`, so the
service also records the run contexts of `automation_triggered` and `script_started` events.

| Evidence | Origin | Effect |
|---|---|---|
| context id is one of our call_service contexts | ours | nothing |
| (part of) the echo of a command we sent to that entity within 120 s: only the targeted attributes move, from their value before the command to the commanded one and never back, all others unchanged; a device may report it in several updates (wall pad: preset, then setpoint 10); the command is forgotten once its end state is complete | ours (device echo) | nothing |
| `parent_id` set, or a known automation/script run context | automation | hold, no preference update (observation mode: ignored) |
| `user_id` set | human (HA UI / app) | hold + preference score |
| no context information (wall pad, physical switch, HomeKit) | human | hold + preference score |
| a heater or aircon switched on by anyone but us | human / automation | hold (heater: manual hold at the person's setpoint; aircon: `cooling_power_on_hold_min`, then assist may resume) |

The same classification decides whether light/PC/TV activity counts as human activity for the
sleep learner (wake lights switched on by an automation do not).

## Observation mode (dry run)

The service decides and logs exactly as in live mode but calls no service and starts no MQTT
task. It never writes production state: its runtime files live in `/data/observe/`, its overlay
(other automations' changes do not hold rooms, so the legacy controller can be compared) stays in
memory, the legacy YAML helpers are imported into memory at every start, and the kill switch and
its migration flag are saved with their production values. The first live start imports the
then-current YAML helpers and the legacy kill switch, persists them and marks them migrated.

## Learners

- **Sleep** (per sleeping room): an onset is recorded when the room's human activity has ended,
  the room has been quiet for ≥ 30 min, the shared room for ≥ 20 min, and the sleeper is home and
  trusted. The onset is retracted if activity resumes for ≥ 20 min. The wake time is the first
  wake-signal activity between 04:00 and 13:00, ≥ 2 h after the onset. The estimate is a quantile
  of the last 7 values of the same night type (Fri/Sat nights are weekend nights), keeping only
  values within ±1.5 h of the median; it is blended with a prior and clamped.
- **Arrival** (per person): returns after an absence of ≥ 2 h, rolling 14 per weekday/weekend.
- **Seeding**: on first start the same learners are replayed over the last 10 days of recorder
  history.

## Persistence (`/data`, atomic JSON writes)

Every write goes to a uniquely named temp file in the same folder, is fsynced and renamed. A
runtime file that does not parse is renamed to `<file>.bad-<ts>` (logged as an error) and the
service continues with defaults; it is never overwritten silently. State types default missing
fields, so files of older versions load.

| File | Content |
|---|---|
| `state.json` | policy state (holds, budgets, learners, preference), presence trackers, arrival learners, outdoor history, versions, refit log |
| `ledger.json` | last command per device and per bus, send times of the last 2 h (written before every send; unreadable -> every device waits its budget; times after now are clamped on load) |
| `safety.json` | the latched safety stop (until reset in the UI; unreadable -> starts latched) |
| `settings.json` | kill switch, per-room heating switch and cooling mode, comfort targets, cooling options, tariff |
| `params/current.json`, `params/params-<ts>.json` | heating parameters with the safety floors (+ every accepted version) |
| `models/current.json`, `models/models-<ts>.json`, `models/fit_summary.json` | fitted room models |
| `cooling.json` | cooling study (fits, Pareto frontier, per-room trade-offs, tariff defaults) |
| `timeline.json`, `log.jsonl` | UI history (rotated) |
| `observe/` | `state.json`, `ledger.json`, `safety.json` of observation mode |

## Guarantees and the public tests that check them

All tests below run in `cargo test --workspace` on synthetic data.

| Guarantee | Test |
|---|---|
| Whatever the guard allows respects the season lock, switches, safety stop, hold, quiet hours, per-device budget (away exit: 10-min settle), bus spacing, target dwell and 1 °C steps; assist never powers an aircon on | `core/tests/invariants.rs` `the_guard_never_allows_an_unsafe_command` (random commands, states, contexts) |
| Each guard rule (season, kill switch, budget, spacing, quiet hours, 1 °C, dwell, lazy, hold, away, bounds, mutual exclusion, away settle, 30-min aircon budget) | `core/src/guard.rs` tests |
| Policies + guard: no command within the hold after a person's change (setpoint, switch-on), in the quiet hours, outside the season, within the budget or the bus spacing | `core/tests/invariants.rs` `policies_never_act_within_a_manual_hold_or_quiet_hours` |
| The whole service under random wall-pad/app changes, power cycles, presence, unavailable heaters, reconnects, clock jumps and season toggles: the same invariants on every service call | `service/tests/invariants.rs` `every_device_command_respects_the_safety_invariants` |
| Observation mode makes zero service calls and zero MQTT connections | `service/tests/invariants.rs` `observation_mode_never_calls_or_publishes` |
| Observation mode writes no production state; the first live start imports the YAML helpers and the kill switch | `service/tests/safety.rs` `observation_mode_never_writes_production_state` |
| A switch-on by a person is a manual change (heater: hold at the person's setpoint; aircon: hold, then assist resumes) | `core/src/policy/heating.rs` `switch_on_by_a_person_is_a_manual_change`, `core/src/cooling/mod.rs` `switch_on_by_a_person_holds_then_assist_resumes` |
| Own-echo recognition: only the targeted attributes, toward the commanded value, possibly in several updates; a person's change after our command, or a reversal, is human | `service/src/store.rs` tests, `service/tests/safety.rs` `a_two_step_away_echo_still_leaves_away_on_arrival` |
| The hold is checked when a queued command's turn comes, not when it was queued | `service/src/queue.rs` `the_hold_is_read_when_the_items_turn_comes` |
| Fail closed: unreadable latch starts latched; unwritable latch is flagged and retried; no send without a persisted ledger entry; unreadable or future ledger entries | `service/src/app.rs` tests, `service/src/queue.rs` `no_command_is_sent_without_a_persisted_ledger_entry`, `ledger_times_after_now_are_clamped` |
| A refused away exit is retried; a room a person took over is not | `core/src/policy/heating.rs` `a_refused_away_exit_is_retried_but_a_room_a_person_took_over_is_not` |
| A queued command is dropped if the device changed since the decision (heater and aircon) | `service/src/queue.rs` `a_changed_device_makes_the_item_stale` |
| Service commands = offline pipeline commands; spacing, budget, quiet hours | `service/tests/replay.rs` `replay_emits_exactly_the_policy_commands` |
| Wall-pad away, manual hold, kill switch, season entity, unavailable heater, safety stop after two unverified commands | `service/tests/replay.rs` `guards_hold_under_adversarial_events` |
| The safety latch survives a restart; missing heaters during a Home Assistant (re)start do not trip it | `service/tests/safety.rs` `the_safety_latch_survives_a_restart`, `missing_heaters_during_a_home_assistant_restart_do_not_trip` |
| The per-device budget survives a crash-restart (write-ahead ledger) | `service/tests/safety.rs` `the_device_budget_survives_a_crash_restart` |
| A wall-clock jump pauses control for one period; a jump back does not block devices until real time catches up | `service/tests/safety.rs` `a_wall_clock_jump_pauses_control_for_one_period`, `service/src/clock.rs` tests, `a_backward_clock_jump_does_not_block_until_real_time_catches_up` (heating and cooling) |
| The MQTT task never blocks while the broker is down; its outbox stays bounded and is republished after a reconnect | `service/src/mqtt.rs` tests |
| A task that ends or panics is reported (the process then exits non-zero); `/healthz` reports a stalled controller and is reachable outside the ingress guard; a busy web port is retried | `service/src/boot.rs`, `service/src/web.rs` tests |
| Safety parameters are not tunable: `set_params` enforces the floors and fills missing rooms; the optimiser's search space excludes them | `core/src/policy/heating.rs` `set_params_fills_missing_rooms_and_enforces_the_safety_floors`, `sim/src/optimize.rs` `safety_parameters_are_outside_the_search_space` |
| Away exit ≥ 10 min after the entry; a refused entry is retried after the budget | `core/src/policy/heating.rs` tests |
| Atomic writes with unique temp files; unreadable state is moved aside; older state files load | `service/src/persist.rs` tests, `service/src/controller.rs` `state_files_with_missing_fields_still_load` |
| Season windows, overlap hysteresis, entity can only narrow; the season is kept until a day of outdoor samples exists | `core/src/season.rs` tests, `service/src/ctl_step.rs` `the_season_needs_a_day_of_outdoor_samples` |
| Presence priority, trust, stale signals are unknown, departure debounce | `core/src/presence.rs` tests |
| AUTO cooling never switches a unit off while presence is unknown | `core/src/cooling/mod.rs` `auto_never_switches_off_while_presence_is_unknown` |
| Sleep learner (onset, retract, wake, outliers, night types), arrival learner | `core/src/policy/learn.rs` tests |
| The plan uses each room's own fitted model | `service/src/forecast.rs` `room_models_are_matched_by_id` |
| The refit re-runs the cooling study only after a month with cooling data | `service/src/refit.rs` tests |
| Location attributes are dropped | `service/src/store.rs` `location_attributes_are_dropped` |
| Tariff reproduces published bills | `core/src/cooling/tariff.rs` tests |

Checks on the private household data (ignored by default; `HA_THERMAL_PRIVATE=<dir> cargo test
-- --ignored`): the refactored policy reproduces the original study bit for bit
(`sim/tests/parity_private.rs`), the production configuration has no noticeable events on the
recorded period and the guard rejects none of its intents (same file), the real summer study
(`sim/tests/cooling_private.rs`) and the refit pipeline on the recorder snapshot
(`service/tests/refit_private.rs`).
