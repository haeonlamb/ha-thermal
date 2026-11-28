//! Regression tests of the service's safety behaviour (synthetic site, in-memory Home Assistant,
//! paused virtual clock):
//!
//! * observation mode (dry run) calls no service, never connects to MQTT and writes no
//!   production state; the first live start imports the legacy helpers and kill switch;
//! * the safety latch survives a restart; heaters missing while Home Assistant (re)starts do not
//!   trip it within the grace period;
//! * the command ledger keeps the per-device budget across a crash-restart;
//! * a wall-clock jump pauses control for one controller period;
//! * a wall pad that reports our away entry in two context-less updates still leaves away on
//!   arrival.

mod common;

use common::{MockHa, arm, boot, data_dir, seed_site, write_site};
use ha_thermal_core::safety::DEVICE_BUDGET_S;
use ha_thermal_core::time::parse_kst;
use ha_thermal_service::clock::Clock;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn at(s: &str) -> f64 {
    parse_kst(s).unwrap_or_default() as f64
}

/// An imported preference score, allowing for one daily decay step of the policy.
fn imported(v: &Value, score: f64) -> bool {
    v.as_f64().is_some_and(|x| x <= score && score - x <= 0.25)
}

fn read_json(p: &std::path::Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(p).unwrap_or_default()).unwrap_or(Value::Null)
}

/// A TCP listener that only counts connection attempts (stands in for an MQTT broker).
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

/// Regression: the dry-run parameter overlay was written to params/current.json, and the YAML
/// helper import and the kill-switch migration were persisted (and marked done) during dry run.
#[tokio::test(start_paused = true)]
async fn observation_mode_never_writes_production_state() {
    let clock = Clock::virtual_at(at("2026-12-01 18:00"), 1.0);
    let mock = MockHa::memory(clock.clone());
    seed_site(&mock, 22.0, 2.0);
    mock.set("input_number.bedroom_heating_pref_score", "4", json!({}), None, None);
    mock.set("input_boolean.smart_heating_enabled", "on", json!({}), None, None);
    let (port, mqtt_connects) = counting_listener();
    let dir = data_dir("observe");
    write_site(
        &dir,
        &format!("migrate_yaml_helpers: true\nmigrate_kill_switch_from: input_boolean.smart_heating_enabled\nmqtt: {{ host: 127.0.0.1, port: {port} }}"),
    );
    let mut run = boot(&dir, &mock, true, true).await;
    clock.sleep(2.0 * 3600.0).await;
    run.tasks.abort_all();
    assert!(mock.calls().is_empty(), "observation mode called services: {:?}", mock.calls());
    assert_eq!(mqtt_connects.load(Ordering::SeqCst), 0, "observation mode connected to MQTT");
    let params = read_json(&dir.join("params/current.json"));
    assert_eq!(params["automation_changes_hold"], true, "the observation overlay stays in memory");
    assert!(!dir.join("state.json").exists(), "no production runtime state");
    let settings = read_json(&dir.join("settings.json"));
    assert!(settings.is_null() || (settings["kill_switch"] == false && settings["kill_switch_migrated"] == false), "{settings}");
    let observed = read_json(&dir.join("observe/state.json"));
    assert!(imported(&observed["heating"]["rooms"][1]["pref_score"], 4.0), "the helpers were imported into the observation: {observed}");
    assert_eq!(observed["yaml_migrated"], false);
    // the first live start imports the then-current helpers and the kill switch, and persists them
    mock.set("input_number.bedroom_heating_pref_score", "5", json!({}), None, None);
    let mut run = boot(&dir, &mock, false, false).await;
    clock.sleep(600.0).await;
    run.tasks.abort_all();
    let state = read_json(&dir.join("state.json"));
    assert_eq!(state["yaml_migrated"], true);
    assert!(imported(&state["heating"]["rooms"][1]["pref_score"], 5.0), "the then-current value: {}", state["heating"]["rooms"][1]);
    let settings = read_json(&dir.join("settings.json"));
    assert_eq!((settings["kill_switch"].clone(), settings["kill_switch_migrated"].clone()), (json!(true), json!(true)));
    let _ = std::fs::remove_dir_all(dir);
}

/// Regression: the safety latch lived in memory only.
#[tokio::test(start_paused = true)]
async fn the_safety_latch_survives_a_restart() {
    let clock = Clock::virtual_at(at("2026-12-01 18:00"), 1.0);
    let mock = MockHa::memory(clock.clone());
    seed_site(&mock, 22.0, 2.0);
    let dir = data_dir("latch");
    write_site(&dir, "");
    arm(&dir);
    let mut run = boot(&dir, &mock, false, false).await;
    clock.sleep(600.0).await;
    for r in ["living", "bedroom"] {
        mock.set(&format!("climate.{r}_heater"), "unavailable", json!({}), None, None);
    }
    clock.sleep(120.0).await;
    assert!(run.shared.safety_stop().is_some(), "two heaters gone: tripped");
    run.tasks.abort_all();
    for r in ["living", "bedroom"] {
        mock.set(&format!("climate.{r}_heater"), "heat", common::heater_attrs(22.0, 20.0), None, None);
    }
    let calls_before = mock.calls().len();
    let mut run = boot(&dir, &mock, false, false).await;
    assert!(run.shared.safety_stop().is_some(), "still latched after the restart");
    clock.sleep(3.0 * 3600.0).await;
    assert_eq!(mock.calls().len(), calls_before, "no command while latched");
    run.tasks.abort_all();
    let _ = std::fs::remove_dir_all(dir);
}

/// Regression: right after a reconnect Home Assistant is still restoring states; heaters that
/// are briefly missing must not trip the latch within the grace period (but do afterwards).
#[tokio::test(start_paused = true)]
async fn missing_heaters_during_a_home_assistant_restart_do_not_trip() {
    let clock = Clock::virtual_at(at("2026-12-01 18:00"), 1.0);
    let mock = MockHa::memory(clock.clone());
    seed_site(&mock, 22.0, 2.0);
    let dir = data_dir("grace");
    write_site(&dir, "");
    arm(&dir);
    let mut run = boot(&dir, &mock, false, false).await;
    clock.sleep(600.0).await;
    // Home Assistant restarts: down for a minute, then up with the heaters not restored yet
    mock.refuse(true);
    for r in common::SITE_ROOMS {
        mock.set(&format!("climate.{r}_heater"), "unavailable", json!({}), None, None);
    }
    clock.sleep(60.0).await;
    mock.refuse(false);
    clock.sleep(150.0).await;
    for r in common::SITE_ROOMS {
        mock.set(&format!("climate.{r}_heater"), "heat", common::heater_attrs(22.0, 20.0), None, None);
    }
    clock.sleep(600.0).await;
    assert!(run.shared.safety_stop().is_none(), "tripped during the reconnect grace");
    assert!(run.shared.ha.sessions.load(Ordering::SeqCst) >= 2, "reconnected");
    // well after the grace the same fault trips
    for r in ["living", "bedroom"] {
        mock.set(&format!("climate.{r}_heater"), "unavailable", json!({}), None, None);
    }
    clock.sleep(120.0).await;
    assert!(run.shared.safety_stop().is_some());
    run.tasks.abort_all();
    let _ = std::fs::remove_dir_all(dir);
}

/// Regression: bus spacing and the hourly history lived in the queue's memory; after a crash
/// right after a command the per-device budget is still enforced from the persisted ledger.
#[tokio::test(start_paused = true)]
async fn the_device_budget_survives_a_crash_restart() {
    let clock = Clock::virtual_at(at("2026-12-01 18:00"), 1.0);
    let mock = MockHa::memory(clock.clone());
    seed_site(&mock, 22.0, 22.0);
    let dir = data_dir("ledger");
    write_site(&dir, "");
    arm(&dir);
    let mut run = boot(&dir, &mock, false, false).await;
    while mock.calls().len() < 3 && clock.now_f() < at("2026-12-01 20:00") {
        clock.sleep(30.0).await;
    }
    assert_eq!(mock.calls().len(), 3, "each heater stepped toward 20 °C");
    // crash before the controller persisted anything: only the write-ahead ledger survives
    run.tasks.abort_all();
    let _ = std::fs::remove_file(dir.join("state.json"));
    let mut run = boot(&dir, &mock, false, false).await;
    // the house empties: the fresh policy wants away right away (mild outside)
    for p in common::SITE_PERSONS {
        mock.set(&format!("device_tracker.{p}_phone"), "not_home", json!({"source_type": "gps"}), None, None);
    }
    clock.sleep(3600.0).await;
    run.tasks.abort_all();
    let calls = mock.calls();
    for (i, c) in calls.iter().enumerate() {
        if let Some(prev) = calls[..i].iter().rev().find(|p| p.entity == c.entity) {
            assert!(c.ts - prev.ts >= DEVICE_BUDGET_S as f64, "{} commanded {:.0} s after the previous command", c.entity, c.ts - prev.ts);
        }
    }
    assert!(calls.len() > 3, "away was entered once the budget allowed it");
    let _ = std::fs::remove_dir_all(dir);
}

/// Regression: the clock was captured once at start; a wall-clock jump now pauses control for a
/// controller period.
#[tokio::test(start_paused = true)]
async fn a_wall_clock_jump_pauses_control_for_one_period() {
    let clock = Clock::virtual_at(at("2026-12-01 18:00"), 1.0);
    let mock = MockHa::memory(clock.clone());
    seed_site(&mock, 22.0, 2.0);
    let dir = data_dir("jump");
    write_site(&dir, "");
    arm(&dir);
    let mut run = boot(&dir, &mock, false, false).await;
    clock.sleep_until(at("2026-12-01 18:24")).await;
    clock.jump(300.0);
    let jumped_at = clock.now_f();
    clock.sleep(3600.0).await;
    run.tasks.abort_all();
    let first = mock.calls().first().map(|c| c.ts).unwrap_or(f64::INFINITY);
    assert!(first >= jumped_at + 600.0 - 60.0, "a command {:.0} s after the jump", first - jumped_at);
    assert!(first.is_finite(), "control resumed after the pause");
    let log = ha_thermal_service::app::lock(&run.shared.log).clone();
    assert!(log.iter().any(|e| e.text.contains("시계가")), "the jump is logged");
    let _ = std::fs::remove_dir_all(dir);
}

/// Regression: a wall pad reported our away entry as preset first and setpoint 10 a few seconds
/// later, without our context; the first update consumed the echo record, the second was taken
/// for a person (6-h manual-away hold) and on arrival the away exit was refused for good.
#[tokio::test(start_paused = true)]
async fn a_two_step_away_echo_still_leaves_away_on_arrival() {
    let clock = Clock::virtual_at(at("2026-12-01 10:00"), 1.0);
    let mock = MockHa::memory(clock.clone());
    mock.st.lock().unwrap().split_away_echo = true;
    seed_site(&mock, 20.0, 22.0);
    let dir = data_dir("two-step-away");
    write_site(&dir, "");
    arm(&dir);
    let mut run = boot(&dir, &mock, false, false).await;
    clock.sleep(300.0).await;
    for p in common::SITE_PERSONS {
        mock.set(&format!("device_tracker.{p}_phone"), "not_home", json!({"source_type": "gps"}), None, None);
    }
    clock.sleep(2400.0).await;
    let entered = mock.calls().iter().filter(|c| c.data["preset_mode"] == "away").count();
    assert_eq!(entered, common::SITE_ROOMS.len(), "every room entered away: {:?}", mock.calls());
    mock.set("device_tracker.a_phone", "home", json!({"source_type": "gps"}), None, None);
    clock.sleep(1800.0).await;
    run.tasks.abort_all();
    for r in common::SITE_ROOMS {
        let st = mock.get(&format!("climate.{r}_heater")).unwrap_or(Value::Null);
        assert_eq!(st["attributes"]["preset_mode"], "none", "{r} left away on arrival: {:?}", mock.calls());
    }
    let _ = std::fs::remove_dir_all(dir);
}
