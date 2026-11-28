//! Property tests of the whole service (synthetic site, in-memory Home Assistant, paused virtual
//! clock): random scripts of wall-pad and app changes, heaters and aircons switched on and off,
//! presence, lights, heaters becoming unavailable, Home Assistant reconnects, wall-clock jumps
//! and season-entity toggles, in winter and in summer, starting at any hour.
//!
//! `every_device_command_respects_the_safety_invariants` checks every service call the mock
//! records: never two to the same device within the 30-min budget (away exit: 10 min), >= 15 s
//! between commands on a bus (both in real time: the monotonic clock, whatever the wall clock
//! does), none in the quiet hours, none outside its season (calendar or
//! season entity), none within the hold after a person's change (setpoint, wall-pad away,
//! switch-on). `observation_mode_never_calls_or_publishes` runs the same scripts in observation
//! mode: zero service calls and zero MQTT connections.

mod common;

use common::{MockHa, SITE_AIRCONS, SITE_PERSONS, SITE_ROOMS, aircon_attrs, boot, data_dir, seed_site, write_site};
use ha_thermal_core::safety::{self, AWAY_EXIT_SETTLE_S, BUS_SPACING_S, DEVICE_BUDGET_S, MIN_MANUAL_HOLD_S};
use ha_thermal_core::time::parse_kst;
use ha_thermal_service::clock::Clock;
use proptest::prelude::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Length of one scripted run (hours).
const HOURS: i64 = 10;
/// The guard counts whole seconds, so a gap may fall short of a limit by under a second.
const CLOCK_RESOLUTION_S: f64 = 1.0;

#[derive(Debug, Clone)]
enum Act {
    /// a person sets a heater on the wall pad (no context) or in the app (user context)
    HeaterSetpoint {
        room: usize,
        sp: i32,
        app: bool,
    },
    /// a person puts a heater into wall-pad away
    WallpadAway {
        room: usize,
    },
    /// a person switches a heater off, and on again after a while
    HeaterPowerCycle {
        room: usize,
        off_minutes: u32,
    },
    /// a heater drops off the bus for a while
    HeaterUnavailable {
        room: usize,
        minutes: u32,
    },
    /// a person switches an aircon on (with a setpoint) or off
    AirconPower {
        room: usize,
        on: bool,
        sp: i32,
    },
    /// a person changes a running aircon's setpoint
    AirconSetpoint {
        room: usize,
        sp: i32,
    },
    Presence {
        person: usize,
        home: bool,
    },
    Light {
        room: usize,
        on: bool,
    },
    /// Home Assistant is unreachable for a while
    Reconnect {
        down_s: u32,
    },
    /// the wall clock jumps (NTP correction, resume from suspend)
    ClockJump {
        secs: i32,
    },
    /// the season entity of the current season switches
    SeasonEntity {
        on: bool,
    },
}

fn act() -> impl Strategy<Value = Act> {
    let heater = 0..SITE_ROOMS.len();
    let aircon = 0..SITE_AIRCONS.len();
    prop_oneof![
        4 => (heater.clone(), 17..25i32, any::<bool>()).prop_map(|(room, sp, app)| Act::HeaterSetpoint { room, sp, app }),
        1 => heater.clone().prop_map(|room| Act::WallpadAway { room }),
        3 => (heater.clone(), 1..90u32).prop_map(|(room, off_minutes)| Act::HeaterPowerCycle { room, off_minutes }),
        1 => (heater, 1..40u32).prop_map(|(room, minutes)| Act::HeaterUnavailable { room, minutes }),
        3 => (aircon.clone(), any::<bool>(), 22..28i32).prop_map(|(room, on, sp)| Act::AirconPower { room, on, sp }),
        2 => (aircon, 22..28i32).prop_map(|(room, sp)| Act::AirconSetpoint { room, sp }),
        3 => (0..SITE_PERSONS.len(), any::<bool>()).prop_map(|(person, home)| Act::Presence { person, home }),
        2 => (0..SITE_ROOMS.len(), any::<bool>()).prop_map(|(room, on)| Act::Light { room, on }),
        1 => (5..400u32).prop_map(|down_s| Act::Reconnect { down_s }),
        1 => prop_oneof![-1800..-121i32, 121..3600i32].prop_map(|secs| Act::ClockJump { secs }),
        1 => any::<bool>().prop_map(|on| Act::SeasonEntity { on }),
    ]
}

#[derive(Debug, Clone)]
struct Case {
    winter: bool,
    /// a mild winter day (whole-house away is allowed from 21 °C outdoors)
    mild: bool,
    start_h: i64,
    script: Vec<(i64, Act)>,
}

fn case() -> impl Strategy<Value = Case> {
    (any::<bool>(), any::<bool>(), 0..24i64, proptest::collection::vec((0..HOURS * 60, act()), 0..40)).prop_map(|(winter, mild, start_h, mut script)| {
        script.sort_by_key(|x| x.0);
        Case { winter, mild, start_h, script }
    })
}

/// What a run produced.
struct Run {
    calls: Vec<common::Call>,
    /// a person changed this device at this time (wall clock)
    manual: Vec<(f64, String)>,
    /// the season entity was off in these wall-clock intervals
    season_off: Vec<(f64, f64)>,
    mqtt_connects: usize,
}

fn state(m: &MockHa, e: &str) -> (String, Value) {
    let v = m.get(e).unwrap_or(Value::Null);
    (v["state"].as_str().unwrap_or("").to_string(), v["attributes"].clone())
}

struct Driver {
    mock: MockHa,
    clock: Clock,
    winter: bool,
    manual: Vec<(f64, String)>,
    season_off: Vec<(f64, f64)>,
    season_off_since: Option<f64>,
    /// Home Assistant unreachable until (wall clock): changes then are invisible to the service
    down_until: f64,
    /// states to restore: (wall clock, entity, state, attributes, a person's switch-on)
    restore: Vec<(f64, String, String, Value, bool)>,
}

impl Driver {
    fn note(&mut self, entity: &str) {
        self.manual.push((self.clock.now_f(), entity.to_string()));
    }

    fn apply(&mut self, a: &Act) {
        let now = self.clock.now_f();
        let person_act = !matches!(a, Act::Reconnect { .. } | Act::ClockJump { .. } | Act::SeasonEntity { .. } | Act::HeaterUnavailable { .. });
        if person_act && now < self.down_until {
            return; // the service cannot observe it (and cannot hold for it)
        }
        let m = self.mock.clone();
        match *a {
            Act::HeaterSetpoint { room, sp, app } => {
                let e = format!("climate.{}_heater", SITE_ROOMS[room]);
                let (st, attrs) = state(&m, &e);
                let away = attrs["preset_mode"] == "away";
                if st == "heat" && !away && attrs["temperature"].as_f64() != Some(sp as f64) {
                    m.set_attrs(&e, |a| a["temperature"] = json!(sp), None, app.then_some("USER"));
                    self.note(&e);
                }
            }
            Act::WallpadAway { room } => {
                let e = format!("climate.{}_heater", SITE_ROOMS[room]);
                let (st, attrs) = state(&m, &e);
                if st == "heat" && attrs["preset_mode"] != "away" {
                    m.set_attrs(
                        &e,
                        |a| {
                            a["saved_temperature"] = a["temperature"].clone();
                            a["preset_mode"] = json!("away");
                            a["temperature"] = json!(10.0);
                        },
                        None,
                        None,
                    );
                    self.note(&e);
                }
            }
            Act::HeaterPowerCycle { room, off_minutes } => {
                let e = format!("climate.{}_heater", SITE_ROOMS[room]);
                let (st, attrs) = state(&m, &e);
                if st == "heat" {
                    m.set(&e, "off", attrs.clone(), None, None);
                    self.restore.push((now + off_minutes as f64 * 60.0, e, st, attrs, true));
                }
            }
            Act::HeaterUnavailable { room, minutes } => {
                let e = format!("climate.{}_heater", SITE_ROOMS[room]);
                let (st, attrs) = state(&m, &e);
                if st != "unavailable" {
                    m.set(&e, "unavailable", json!({}), None, None);
                    self.restore.push((now + minutes as f64 * 60.0, e, st, attrs, false));
                }
            }
            Act::AirconPower { room, on, sp } => {
                let e = format!("climate.{}_aircon", SITE_AIRCONS[room]);
                let (st, attrs) = state(&m, &e);
                let target = if on { "cool" } else { "off" };
                if st != target {
                    let mut attrs = attrs;
                    attrs["temperature"] = json!(sp);
                    m.set(&e, target, attrs, None, None);
                    if on {
                        self.note(&e);
                    }
                }
            }
            Act::AirconSetpoint { room, sp } => {
                let e = format!("climate.{}_aircon", SITE_AIRCONS[room]);
                let (st, attrs) = state(&m, &e);
                if st != "off" && attrs["temperature"].as_f64() != Some(sp as f64) {
                    m.set_attrs(&e, |a| a["temperature"] = json!(sp), None, None);
                    self.note(&e);
                }
            }
            Act::Presence { person, home } => m.set(
                &format!("device_tracker.{}_phone", SITE_PERSONS[person]),
                if home { "home" } else { "not_home" },
                json!({"source_type": "gps"}),
                None,
                None,
            ),
            Act::Light { room, on } => m.set(&format!("light.{}_light", SITE_ROOMS[room]), if on { "on" } else { "off" }, json!({}), None, None),
            Act::Reconnect { down_s } => {
                m.refuse(true);
                self.down_until = now + down_s as f64;
            }
            Act::ClockJump { secs } => self.clock.jump(secs as f64),
            Act::SeasonEntity { on } => {
                let e = if self.winter { "binary_sensor.heating_season" } else { "binary_sensor.cooling_season" };
                m.set(e, if on { "on" } else { "off" }, json!({}), None, None);
                match (on, self.season_off_since) {
                    (false, None) => self.season_off_since = Some(now),
                    (true, Some(since)) => {
                        self.season_off.push((since, now));
                        self.season_off_since = None;
                    }
                    _ => {}
                }
            }
        }
    }

    /// Restore heaters and reconnect when their time has come.
    async fn wait_until(&mut self, t: f64) {
        loop {
            let next_restore = self.restore.iter().map(|r| r.0).fold(f64::INFINITY, f64::min);
            let next_up = if self.down_until > 0.0 { self.down_until } else { f64::INFINITY };
            let next = next_restore.min(next_up);
            if next > t {
                self.clock.sleep_until(t).await;
                return;
            }
            self.clock.sleep_until(next).await;
            if next == next_up {
                self.mock.refuse(false);
                self.down_until = 0.0;
            }
            let now = self.clock.now_f();
            let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.restore).into_iter().partition(|r| r.0 <= now);
            self.restore = later;
            for (_, e, st, attrs, switch_on) in due {
                // a switch-on the service cannot observe (Home Assistant down) is skipped
                if switch_on && now < self.down_until {
                    continue;
                }
                self.mock.set(&e, &st, attrs, None, None);
                if switch_on {
                    self.note(&e);
                }
            }
        }
    }
}

fn counting_listener() -> (u16, Arc<AtomicUsize>) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    let n = Arc::new(AtomicUsize::new(0));
    let n2 = n.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            n2.fetch_add(1, Ordering::SeqCst);
            drop(s);
        }
    });
    (port, n)
}

fn run(case: &Case, dry_run: bool) -> Run {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
    rt.block_on(async {
        let day = if case.winter { "2026-01-15 00:00" } else { "2026-07-15 00:00" };
        let start = parse_kst(day).unwrap_or_default() as f64 + case.start_h as f64 * 3600.0;
        let clock = Clock::virtual_at(start, 1.0);
        let mock = MockHa::memory(clock.clone());
        let outdoor = match (case.winter, case.mild) {
            (true, false) => 2.0,
            (true, true) => 22.0,
            (false, _) => 30.0,
        };
        seed_site(&mock, 22.0, outdoor);
        for r in SITE_ROOMS {
            mock.set_attrs(&format!("climate.{r}_heater"), |a| a["current_temperature"] = json!(19.0), None, None);
        }
        for r in SITE_AIRCONS {
            mock.set(&format!("climate.{r}_aircon"), "off", aircon_attrs(25.0, 28.0), None, None);
        }
        let dir = data_dir(&format!("prop-{}-{}", if dry_run { "dry" } else { "live" }, SEQ.fetch_add(1, Ordering::SeqCst)));
        let (port, mqtt_connects) = counting_listener();
        write_site(&dir, &if dry_run { format!("mqtt: {{ host: 127.0.0.1, port: {port} }}") } else { String::new() });
        std::fs::write(dir.join("settings.json"), json!({"kill_switch": true, "kill_switch_migrated": true, "cool_modes": {"bedroom": "auto"}}).to_string())
            .unwrap();
        let mut service = boot(&dir, &mock, dry_run, dry_run).await;
        let mut d = Driver {
            mock: mock.clone(),
            clock: clock.clone(),
            winter: case.winter,
            manual: vec![],
            season_off: vec![],
            season_off_since: None,
            down_until: 0.0,
            restore: vec![],
        };
        for (minute, a) in &case.script {
            d.wait_until(start + *minute as f64 * 60.0 + 30.0).await;
            d.apply(a);
        }
        d.wait_until(start + HOURS as f64 * 3600.0).await;
        service.tasks.abort_all();
        if let Some(since) = d.season_off_since {
            d.season_off.push((since, f64::INFINITY));
        }
        let _ = std::fs::remove_dir_all(&dir);
        Run { calls: mock.calls(), manual: d.manual, season_off: d.season_off, mqtt_connects: mqtt_connects.load(Ordering::SeqCst) }
    })
}

/// The device a call commands (a heater or an aircon climate entity).
fn is_heater(c: &common::Call) -> bool {
    c.entity.ends_with("_heater")
}

fn is_away_exit(c: &common::Call) -> bool {
    c.service == "set_preset_mode" && c.data["preset_mode"] == "none"
}

fn check(case: &Case, r: &Run) -> Result<(), TestCaseError> {
    for (i, c) in r.calls.iter().enumerate() {
        prop_assert_eq!(c.domain.as_str(), "climate");
        prop_assert!(!safety::in_quiet_hours(c.ts.floor() as i64), "command in quiet hours: {c:?}");
        prop_assert_eq!(is_heater(c), case.winter, "season lock: {:?}", c);
        prop_assert!(!r.season_off.iter().any(|(a, b)| c.ts > a + 5.0 && c.ts < *b), "command while the season entity was off: {c:?}");
        if let Some(prev) = r.calls[..i].iter().rev().find(|p| p.entity == c.entity) {
            let need = if is_away_exit(c) { AWAY_EXIT_SETTLE_S } else { DEVICE_BUDGET_S };
            prop_assert!(
                c.mono - prev.mono > need as f64 - CLOCK_RESOLUTION_S,
                "{} commanded {:.0} s after the previous command: {c:?}",
                c.entity,
                c.mono - prev.mono
            );
        }
        if let Some(prev) = r.calls[..i].iter().rev().find(|p| is_heater(p) == is_heater(c)) {
            prop_assert!(c.mono - prev.mono > BUS_SPACING_S as f64 - CLOCK_RESOLUTION_S, "bus spacing {:.1} s", c.mono - prev.mono);
        }
        for (tm, e) in &r.manual {
            prop_assert!(!(e == &c.entity && c.ts > *tm && c.ts - tm < MIN_MANUAL_HOLD_S as f64), "{c:?} {:.0} s after a person's change", c.ts - tm);
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 24, max_shrink_iters: 64, ..ProptestConfig::default() })]

    #[test]
    fn every_device_command_respects_the_safety_invariants(c in case()) {
        let r = run(&c, false);
        check(&c, &r)?;
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 6, max_shrink_iters: 16, ..ProptestConfig::default() })]

    #[test]
    fn observation_mode_never_calls_or_publishes(c in case()) {
        let r = run(&c, true);
        prop_assert!(r.calls.is_empty(), "observation mode called services: {:?}", r.calls);
        prop_assert_eq!(r.mqtt_connects, 0, "observation mode connected to MQTT");
    }
}

/// The live property is not vacuous: an unscripted winter evening and a summer evening with a
/// person's aircon both produce commands.
#[test]
fn the_scripts_reach_the_devices() {
    let winter = run(&Case { winter: true, mild: false, start_h: 17, script: vec![] }, false);
    assert!(winter.calls.iter().any(is_heater), "heaters stepped toward the targets");
    let away = [(60, Act::Presence { person: 0, home: false }), (60, Act::Presence { person: 1, home: false }), (90, Act::Presence { person: 0, home: true })];
    let mild = run(&Case { winter: true, mild: true, start_h: 9, script: away.to_vec() }, false);
    assert!(mild.calls.iter().any(is_away_exit), "away entered and left: {:?}", mild.calls);
    let summer = run(&Case { winter: false, mild: false, start_h: 21, script: vec![(0, Act::AirconPower { room: 1, on: true, sp: 24 })] }, false);
    assert!(summer.calls.iter().any(|c| !is_heater(c)), "assist adjusted the aircon after the hold: {:?}", summer.calls);
}
