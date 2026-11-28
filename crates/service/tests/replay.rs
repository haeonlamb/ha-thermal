//! Integration tests: the real service (WebSocket client, controller, command queue) against a
//! mock Home Assistant over an in-memory pipe, on a virtual clock driven by a paused tokio
//! runtime (deterministic, no wall-clock waiting).
//!
//! * `replay_emits_exactly_the_policy_commands`: a 26-hour replay of a generic household. The
//!   commands the service sends must be exactly the ones the same policy pipeline (store ->
//!   observe -> policy -> guard) produces offline on the same states, and every pacing rule holds.
//! * `guards_hold_under_adversarial_events`: wall-pad away, a manual change, the kill switch, the
//!   season entity, an unavailable heater and a heater that ignores commands - no command may
//!   violate a rule, and two unverified commands latch the safety stop.

mod common;

use common::{Call, MockHa, heater_attrs};
use ha_thermal_core::guard::{self, Command, GuardCfg, GuardCtx, LiveDevice, Verdict};
use ha_thermal_core::policy::heating::{HeatingParams, HeatingPolicy, PolicyLayout};
use ha_thermal_core::policy::{Delivery, IntentKind, Origin};
use ha_thermal_core::presence::PresenceTracker;
use ha_thermal_core::safety;
use ha_thermal_core::season::Mode;
use ha_thermal_core::time::parse_kst;
use ha_thermal_service::app::{ControlMsg, read};
use ha_thermal_service::boot::{RunOpts, Web, start, watched};
use ha_thermal_service::clock::Clock;
use ha_thermal_service::observe::{self, ActivityTrack};
use ha_thermal_service::store::Store;
use serde_json::{Value, json};
use std::path::PathBuf;

const ROOMS: [&str; 3] = ["living", "bedroom", "kids_room"];
const PERSONS: [&str; 3] = ["parent_a", "parent_b", "kid"];

const CONFIG: &str = r#"
site:
  weather_entity: weather.home
  persons:
    - { id: parent_a, name: 부모A, sources: { gps_tracker: device_tracker.parent_a_phone } }
    - { id: parent_b, name: 부모B, sources: { gps_tracker: device_tracker.parent_b_phone } }
    - { id: kid, name: 아이, sources: { gps_tracker: device_tracker.kid_phone } }
  rooms:
    - { id: living, name: 거실, heater: climate.living_heater, occupants: [parent_a, parent_b, kid], shared: true, activity: [light.living_light] }
    - { id: bedroom, name: 침실, heater: climate.bedroom_heater, occupants: [parent_a, parent_b], sleeper: parent_a, activity: [light.bedroom_light] }
    - { id: kids_room, name: 아이방, heater: climate.kids_room_heater, occupants: [kid], sleeper: kid, activity: [light.kids_room_light] }
service:
  season: { heating_entity: binary_sensor.heating_season }
  refit: { enabled: false }
"#;

#[derive(Clone, Debug)]
enum Act {
    Set {
        entity: String,
        state: String,
        attrs: Value,
        parent: bool,
        user: bool,
    },
    Reading {
        entity: String,
        cur: f64,
    },
    HumanSp {
        entity: String,
        sp: f64,
    },
    WallpadAway {
        entity: String,
    },
    /// the companion app re-reports an unchanged location (keeps presence trusted)
    Touch {
        entity: String,
    },
    KillSwitch(bool),
    NoEcho(String),
}

#[derive(Clone, Debug)]
struct Ev {
    ts: f64,
    act: Act,
}

fn at(day: i32, hm: &str) -> f64 {
    let d = if day == 0 { "2026-12-01" } else { "2026-12-02" };
    parse_kst(&format!("{d} {hm}:30")).unwrap() as f64
}

fn set(ts: f64, entity: &str, state: &str, attrs: Value) -> Ev {
    Ev { ts, act: Act::Set { entity: entity.into(), state: state.into(), attrs, parent: false, user: false } }
}

fn start_ts() -> f64 {
    parse_kst("2026-12-01 18:00").unwrap() as f64
}

fn initial(m: &MockHa) {
    for (r, sp) in [("living", 20.0), ("bedroom", 20.0), ("kids_room", 22.0)] {
        m.set(&format!("climate.{r}_heater"), "heat", heater_attrs(sp, 20.0), None, None);
        m.set(&format!("light.{r}_light"), "off", json!({}), None, None);
    }
    for p in PERSONS {
        m.set(&format!("device_tracker.{p}_phone"), "home", json!({"source_type": "gps"}), None, None);
    }
    m.set("weather.home", "cloudy", json!({"temperature": 2.0, "wind_speed": 10.0, "wind_speed_unit": "km/h", "humidity": 60}), None, None);
    m.set("binary_sensor.heating_season", "on", json!({}), None, None);
}

/// A day of a generic household (all events at hh:mm:30 so they never race the minute tick).
fn household() -> Vec<Ev> {
    let mut v = vec![
        set(at(0, "18:00"), "light.living_light", "on", json!({})),
        set(at(0, "19:00"), "light.kids_room_light", "on", json!({})),
        set(at(0, "21:30"), "light.bedroom_light", "on", json!({})),
        set(at(0, "21:50"), "light.kids_room_light", "off", json!({})),
        set(at(0, "22:30"), "light.living_light", "off", json!({})),
        set(at(0, "23:10"), "light.bedroom_light", "off", json!({})),
        set(at(1, "06:40"), "light.bedroom_light", "on", json!({})),
        // wake-light automation: must not count as human activity
        Ev { ts: at(1, "06:58"), act: Act::Set { entity: "light.kids_room_light".into(), state: "on".into(), attrs: json!({}), parent: true, user: false } },
        set(at(1, "07:30"), "light.bedroom_light", "off", json!({})),
        set(at(1, "07:40"), "light.kids_room_light", "off", json!({})),
        set(at(1, "08:00"), "device_tracker.kid_phone", "not_home", json!({})),
        set(at(1, "08:30"), "device_tracker.parent_a_phone", "not_home", json!({})),
        set(at(1, "08:30"), "device_tracker.parent_b_phone", "not_home", json!({})),
        set(at(1, "16:30"), "device_tracker.kid_phone", "home", json!({})),
        set(at(1, "19:00"), "device_tracker.parent_a_phone", "home", json!({})),
        set(at(1, "19:00"), "device_tracker.parent_b_phone", "home", json!({})),
    ];
    // thermostat readings cycle 19..21 every 30 min, outdoor drifts
    let t0 = start_ts();
    for k in 0..52 {
        let ts = t0 + 30.0 + k as f64 * 1800.0;
        for (r, room) in ROOMS.iter().enumerate() {
            v.push(Ev { ts, act: Act::Reading { entity: format!("climate.{room}_heater"), cur: 19.0 + ((k + r) % 3) as f64 } });
        }
        if k % 4 == 0 {
            for p in PERSONS {
                v.push(Ev { ts, act: Act::Touch { entity: format!("device_tracker.{p}_phone") } });
            }
        }
        if k % 2 == 0 {
            v.push(set(
                ts,
                "weather.home",
                "cloudy",
                json!({"temperature": 2.0 + (k % 5) as f64 * 0.5, "wind_speed": 10.0, "wind_speed_unit": "km/h", "humidity": 60}),
            ));
        }
    }
    v
}

fn apply(m: &MockHa, e: &Ev) {
    match &e.act {
        Act::Set { entity, state, attrs, parent, user } => m.set(entity, state, attrs.clone(), parent.then_some("PARENT"), user.then_some("USER")),
        Act::Reading { entity, cur } => m.set_attrs(entity, |a| a["current_temperature"] = json!(cur), None, None),
        Act::HumanSp { entity, sp } => m.set_attrs(entity, |a| a["temperature"] = json!(sp), None, None),
        Act::WallpadAway { entity } => m.set_attrs(
            entity,
            |a| {
                a["preset_mode"] = json!("away");
                a["temperature"] = json!(10.0);
            },
            None,
            None,
        ),
        Act::Touch { entity } => m.set_attrs(entity, |_| {}, None, None),
        Act::KillSwitch(_) => {}
        Act::NoEcho(ent) => {
            m.st.lock().unwrap().no_echo.insert(ent.clone());
        }
    }
}

fn write_config(dir: &std::path::Path, kill_switch: bool) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let p = dir.join("config.yaml");
    std::fs::write(&p, CONFIG).unwrap();
    std::fs::write(dir.join("settings.json"), json!({"kill_switch": kill_switch, "kill_switch_migrated": true}).to_string()).unwrap();
    p
}

fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("hat-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// Run the service against the mock for `hours` with the scripted events.
async fn run_service(name: &str, events: Vec<Ev>, hours: f64) -> (Vec<Call>, std::sync::Arc<ha_thermal_service::app::Shared>, MockHa) {
    run_service_mode(name, events, hours, false).await
}

async fn run_service_mode(name: &str, mut events: Vec<Ev>, hours: f64, dry_run: bool) -> (Vec<Call>, std::sync::Arc<ha_thermal_service::app::Shared>, MockHa) {
    let t0 = start_ts();
    let clock = Clock::virtual_at(t0, 1.0);
    let mock = MockHa::memory(clock.clone());
    initial(&mock);
    let dir = tmpdir(name);
    let cfgp = write_config(&dir, true);
    let run =
        start(RunOpts { config: Some(cfgp), data_dir: dir.clone(), dry_run: Some(dry_run), ha: mock.conn(), web: Web::Off, mqtt: false, clock: clock.clone() })
            .await
            .unwrap();
    events.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    for e in &events {
        clock.sleep_until(e.ts).await;
        if let Act::KillSwitch(on) = e.act {
            let _ = run.shared.ctl.send(ControlMsg::KillSwitch(on, None)).await;
        } else {
            apply(&mock, e);
        }
    }
    clock.sleep_until(t0 + hours * 3600.0).await;
    let calls = mock.calls();
    let mut tasks = run.tasks;
    tasks.abort_all();
    let _ = std::fs::remove_dir_all(dir);
    (calls, run.shared, mock)
}

/// (ts, entity, command) the same pipeline produces offline (no network, no async).
fn offline(events: &[Ev], hours: f64) -> Vec<(f64, String, String)> {
    let dir = tmpdir("offline-cfg");
    let cfgp = write_config(&dir, true);
    let loaded = ha_thermal_service::settings::load(Some(&cfgp), &dir).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let cfg = loaded.site;
    let svc = loaded.svc;
    let t0 = start_ts();
    let clock = Clock::manual(t0);
    let (mock, mut rx) = MockHa::local(clock.clone());
    let mut store = Store::new(watched(&cfg, &svc));
    initial(&mock);
    let drain = |store: &mut Store,
                 origins: &mut Vec<Option<Origin>>,
                 tracks: &mut Vec<ActivityTrack>,
                 rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
                 now: f64| {
        while let Ok(m) = rx.try_recv() {
            let v: Value = serde_json::from_str(&m).unwrap();
            let data = &v["event"]["data"];
            if let Some((id, old, new)) = store.apply_event(data) {
                for (r, rc) in cfg.rooms.iter().enumerate() {
                    if rc.heater == id
                        && let (Some(o), Some(n)) = (&old, &new)
                        && (o.num("temperature") != n.num("temperature") || o.str_attr("preset_mode") != n.str_attr("preset_mode") || o.state != n.state)
                    {
                        let org = store.classify(&id, n, now);
                        origins[r] = Some(ha_thermal_service::controller::merge(origins[r], org));
                    }
                    if rc.activity.iter().any(|a| a.entity == id)
                        && let Some(n) = &new
                        && n.state == "on"
                        && old.as_ref().is_none_or(|o| o.state != "on")
                        && !store.is_automation(&n.ctx)
                    {
                        tracks[r].last_wake_on = Some(n.last_changed as i64);
                    }
                }
            }
        }
    };
    let nr = cfg.rooms.len();
    let mut origins = vec![None; nr];
    let mut tracks = vec![ActivityTrack::default(); nr];
    drain(&mut store, &mut origins, &mut tracks, &mut rx, t0);
    let rooms: Vec<(String, bool)> = cfg.rooms.iter().map(|r| (r.id.clone(), r.sleeper.is_some())).collect();
    let mut pol = HeatingPolicy::new(HeatingParams::generic(&rooms).with_production_options(), PolicyLayout::from_config(&cfg));
    let mut trackers = vec![PresenceTracker::default(); cfg.persons.len()];
    let mut evs: Vec<Ev> = events.to_vec();
    evs.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    let mut echoes: Vec<(f64, Call, String)> = Vec::new();
    let mut out = Vec::new();
    let mut tick = (t0 / 60.0).floor() * 60.0 + 60.0 + 0.5;
    let end = t0 + hours * 3600.0;
    let mut ei = 0;
    let gcfg = GuardCfg::default();
    let mut last_sent: std::collections::HashMap<String, i64> = Default::default();
    let mut last_bus: Option<i64> = None;
    loop {
        let te = evs.get(ei).map(|e| e.ts).unwrap_or(f64::INFINITY);
        let tc = echoes.iter().map(|e| e.0).fold(f64::INFINITY, f64::min);
        let t = te.min(tc).min(tick);
        if t > end {
            break;
        }
        clock.set(t);
        if t == te {
            apply(&mock, &evs[ei]);
            ei += 1;
            drain(&mut store, &mut origins, &mut tracks, &mut rx, t);
            continue;
        }
        if t == tc {
            let i = echoes.iter().position(|e| e.0 == tc).unwrap();
            let (_, call, ctx) = echoes.remove(i);
            mock.apply_now(&call, &ctx);
            drain(&mut store, &mut origins, &mut tracks, &mut rx, t);
            continue;
        }
        // minute tick: the controller step
        tick += 60.0;
        let persons = observe::persons(&svc.presence, &cfg, &store, t, &mut trackers);
        let obs = observe::heating_observation(&cfg, &store, t, &persons, &tracks, &origins, &vec![true; nr], true, true);
        origins.iter_mut().for_each(|o| *o = None);
        let (_, intents) = pol.step(&obs);
        let mut send_t = t;
        for it in intents {
            let rc = &cfg.rooms[it.room];
            let cmd = match it.kind {
                IntentKind::SetTemp(v) => Command::HeaterSetTemp { value: v },
                IntentKind::AwayOn => Command::HeaterAwayOn,
                IntentKind::AwayOff => Command::HeaterAwayOff,
            };
            let e = store.get(&rc.heater).unwrap();
            let live = LiveDevice {
                available: true,
                mode: e.state.clone(),
                preset: e.str_attr("preset_mode").map(|s| s.to_string()),
                sp: e.num("temperature"),
                reading: e.num("current_temperature"),
            };
            if let Some(b) = last_bus {
                send_t = send_t.max(b as f64 + safety::BUS_SPACING_S as f64 + 0.05);
            }
            let ctx = GuardCtx {
                now: send_t as i64,
                season: Mode::Heating,
                kill_switch_on: true,
                room_enabled: true,
                last_device_cmd: last_sent.get(&rc.heater).copied(),
                target_since: it.target_since,
                ..Default::default()
            };
            if let Verdict::Allow | Verdict::Wait { .. } = guard::check(&gcfg, &cmd, &live, &ctx) {
                let (svc_name, data) = match &cmd {
                    Command::HeaterSetTemp { value } => ("set_temperature", json!({"temperature": value})),
                    Command::HeaterAwayOn => ("set_preset_mode", json!({"preset_mode": "away"})),
                    _ => ("set_preset_mode", json!({"preset_mode": "none"})),
                };
                let c = mock.new_ctx();
                store.note_ours(&c, send_t);
                last_sent.insert(rc.heater.clone(), send_t as i64);
                last_bus = Some(send_t as i64);
                out.push((send_t, rc.heater.clone(), cmd.label()));
                let call = Call { ts: send_t, mono: send_t - t0, domain: "climate".into(), service: svc_name.into(), entity: rc.heater.clone(), data };
                echoes.push((send_t + 2.0, call, c));
                pol.feedback(t as i64, &[(it.clone(), Delivery::Applied)]);
            }
        }
    }
    out
}

fn label(c: &Call) -> String {
    match c.service.as_str() {
        "set_temperature" => format!("heater set {}", c.data["temperature"]),
        "set_preset_mode" if c.data["preset_mode"] == "away" => "heater away on".into(),
        "set_preset_mode" => "heater away off".into(),
        s => s.to_string(),
    }
}

/// The guard counts whole seconds, so a gap may fall short of a limit by under a second.
const CLOCK_RESOLUTION_S: f64 = 1.0;

/// Rules every emitted command must satisfy.
fn check_invariants(calls: &[Call]) {
    let mut last_any: Option<f64> = None;
    let mut last_room: std::collections::HashMap<String, f64> = Default::default();
    for c in calls {
        assert_eq!(c.domain, "climate", "only climate services");
        assert!(c.entity.ends_with("_heater"), "no aircon commands in the heating season: {}", c.entity);
        assert!(!safety::in_quiet_hours(c.ts as i64), "command in quiet hours: {c:?}");
        if let Some(t) = last_any {
            assert!(c.ts - t > safety::BUS_SPACING_S as f64 - CLOCK_RESOLUTION_S, "bus spacing {:.1} s < 15 s", c.ts - t);
        }
        if let Some(t) = last_room.get(&c.entity) {
            let away_exit = c.service == "set_preset_mode" && c.data["preset_mode"] == "none";
            let gap = if away_exit { safety::AWAY_EXIT_SETTLE_S } else { safety::DEVICE_BUDGET_S };
            assert!(c.ts - t > gap as f64 - CLOCK_RESOLUTION_S, "two commands to {} within {:.0} s", c.entity, c.ts - t);
        }
        last_any = Some(c.ts);
        last_room.insert(c.entity.clone(), c.ts);
    }
}

#[tokio::test(start_paused = true)]
async fn replay_emits_exactly_the_policy_commands() {
    let hours = 26.0;
    let events = household();
    let expected = offline(&events, hours);
    let (calls, _sh, _m) = run_service("replay", events, hours).await;
    check_invariants(&calls);
    assert_eq!(_sh.ha.sessions.load(std::sync::atomic::Ordering::SeqCst), 1, "the WebSocket session must stay up (keep-alive pings answered)");
    let got: Vec<(f64, String, String)> = calls.iter().map(|c| (c.ts, c.entity.clone(), label(c))).collect();
    eprintln!("service commands:");
    for g in &got {
        eprintln!("  {} {} {}", ha_thermal_core::time::fmt_kst(g.0 as i64), g.1, g.2);
    }
    eprintln!("offline commands:");
    for e in &expected {
        eprintln!("  {} {} {}", ha_thermal_core::time::fmt_kst(e.0 as i64), e.1, e.2);
    }
    assert!(!expected.is_empty(), "the scenario must produce commands");
    assert_eq!(got.len(), expected.len(), "same number of commands\n service {got:?}\n offline {expected:?}");
    for (g, e) in got.iter().zip(&expected) {
        assert_eq!((&g.1, &g.2), (&e.1, &e.2), "same command sequence");
        assert!((g.0 - e.0).abs() <= 90.0, "timing {} vs {}", ha_thermal_core::time::fmt_kst(g.0 as i64), ha_thermal_core::time::fmt_kst(e.0 as i64));
    }
}

#[tokio::test(start_paused = true)]
async fn guards_hold_under_adversarial_events() {
    let hours = 24.5;
    let mut ev = household();
    // 19:00 a person puts the kids room into wall-pad away (device-side change, no context)
    ev.push(Ev { ts: at(0, "19:05"), act: Act::WallpadAway { entity: "climate.kids_room_heater".into() } });
    // 20:00 manual raise in the bedroom (wall pad)
    ev.push(Ev { ts: at(0, "20:00"), act: Act::HumanSp { entity: "climate.bedroom_heater".into(), sp: 22.0 } });
    // kill switch off 22:00-23:30
    ev.push(Ev { ts: at(0, "22:00"), act: Act::KillSwitch(false) });
    ev.push(Ev { ts: at(0, "23:30"), act: Act::KillSwitch(true) });
    // season entity off 07:00-09:00
    ev.push(set(at(1, "07:00"), "binary_sensor.heating_season", "off", json!({})));
    ev.push(set(at(1, "09:00"), "binary_sensor.heating_season", "on", json!({})));
    // living heater unavailable 12:00-12:20
    ev.push(set(at(1, "12:00"), "climate.living_heater", "unavailable", json!({})));
    ev.push(Ev {
        ts: at(1, "12:20"),
        act: Act::Set { entity: "climate.living_heater".into(), state: "heat".into(), attrs: heater_attrs(20.0, 20.0), parent: false, user: false },
    });
    // 14:30 manual raise to 23 in the bedroom, and from then on the bedroom heater ignores commands
    ev.push(Ev { ts: at(1, "14:30"), act: Act::HumanSp { entity: "climate.bedroom_heater".into(), sp: 23.0 } });
    ev.push(Ev { ts: at(1, "14:31"), act: Act::NoEcho("climate.bedroom_heater".into()) });
    let (calls, sh, _m) = run_service("guards", ev, hours).await;
    for c in &calls {
        eprintln!("  {} {} {}", ha_thermal_core::time::fmt_kst(c.ts as i64), c.entity, label(c));
    }
    check_invariants(&calls);
    let in_win = |c: &Call, a: f64, b: f64| c.ts >= a && c.ts < b;
    // wall-pad away is respected: nothing is sent to the kids room afterwards
    assert!(!calls.iter().any(|c| c.entity == "climate.kids_room_heater" && c.ts > at(0, "19:05")), "command to a room in person-set away");
    // manual hold: no bedroom command for 2 h after the manual change
    assert!(!calls.iter().any(|c| c.entity == "climate.bedroom_heater" && in_win(c, at(0, "20:00"), at(0, "22:00"))), "manual hold violated");
    // kill switch
    assert!(!calls.iter().any(|c| in_win(c, at(0, "22:00") + 5.0, at(0, "23:30"))), "command while the kill switch was off");
    // season lock (entity narrows the window)
    assert!(!calls.iter().any(|c| in_win(c, at(1, "07:00") + 5.0, at(1, "09:00"))), "command outside the heating season");
    // an unavailable heater pauses heating until 30 min after it recovers
    assert!(!calls.iter().any(|c| in_win(c, at(1, "12:00") + 5.0, at(1, "12:50"))), "command during the unavailable-heater pause");
    // the bedroom was commanded after its 2-h hold, twice unverified -> safety stop, then silence
    let bed_after: Vec<&Call> = calls.iter().filter(|c| c.entity == "climate.bedroom_heater" && c.ts > at(1, "14:30")).collect();
    assert_eq!(bed_after.len(), 2, "one command, a 60-min hold, one more command: {bed_after:?}");
    assert!(bed_after[1].ts - bed_after[0].ts >= 3600.0, "60-min hold after a failed verification");
    let trip = read(&sh.safety).clone().expect("safety stop latched after two failed verifications");
    assert!(!calls.iter().any(|c| c.ts > trip.since as f64 + 1.0), "command after the safety stop");
    // human-made changes were never "fought": the bedroom was only stepped down by 1 C at a time
    for w in bed_after.windows(1) {
        assert!(w[0].data["temperature"].as_f64().unwrap() == 22.0, "1 C step from the manual 23");
    }
}

#[tokio::test(start_paused = true)]
async fn dry_run_decides_but_never_calls_services() {
    let (calls, sh, _m) = run_service_mode("dryrun", household(), 8.0, true).await;
    assert!(calls.is_empty(), "dry-run called services: {calls:?}");
    let log = ha_thermal_service::app::lock(&sh.log).clone();
    let would: Vec<_> = log.iter().filter(|e| e.kind == "command" && e.text.contains("관찰 모드")).collect();
    assert!(!would.is_empty(), "dry-run must still log the commands it would send");
    for w in &would {
        eprintln!("  {} {}", ha_thermal_core::time::fmt_kst(w.ts), w.text);
    }
}
