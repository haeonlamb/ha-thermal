//! The one and only path to devices.
//!
//! Items are processed strictly one at a time. Before each send the item is dropped if the
//! device changed since the policy decided (setpoint or mode differ from the decision's), and
//! the guard (`core::guard`) is re-evaluated against the live state: season lock, kill switch,
//! safety stop, per-room switch, per-device budget, bus spacing and away settle (waits), quiet
//! hours, 1 C steps, dwell, lazy rule, the policy's hold as it is at that moment, away, mutual
//! exclusion. The send is recorded in the command ledger and persisted *before* the call (pacing
//! survives a crash-restart); if that write fails the command is not sent. After
//! a send the new state must appear within `VERIFY_S` (no retry); two failures in a row trip the
//! safety stop. In observation mode (dry run) nothing is sent: the decision is logged with the
//! same pacing.

use crate::app::{ControlMsg, Shared, lock};
use crate::store::{Baseline, Expect, SentCmd};
use ha_thermal_core::guard::{self, Command, GuardCtx, LiveDevice, Verdict};
use ha_thermal_core::policy::Delivery;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Consecutive unverified commands that latch the safety stop.
pub const VERIFY_FAILURES_TRIP: usize = 2;
/// Time to confirm a command by state (seconds); no retry afterwards.
pub const VERIFY_S: f64 = 20.0;
/// File of the command ledger (runtime state folder).
pub const LEDGER_FILE: &str = "ledger.json";
/// The wall-pad (heater) bus.
pub const HEATER_BUS: &str = "wallpad";
/// The aircon bus.
pub const AIRCON_BUS: &str = "aircon";
/// Reject reason of a command whose ledger entry could not be persisted.
pub const LEDGER_UNWRITABLE: &str = "ledger_unwritable";
const HOUR_S: i64 = 3600;

/// The device state a command was decided on; the item is dropped if the live state differs
/// when its turn comes (a person changed the device in the meantime).
#[derive(Debug, Clone, PartialEq)]
pub struct Expected {
    /// Setpoint (°C).
    pub sp: Option<f64>,
    /// HVAC mode (heaters: "heat").
    pub mode: String,
}

/// A command waiting for the bus.
#[derive(Debug, Clone)]
pub struct Item {
    /// Room index.
    pub room: usize,
    /// the device the rules are checked against (heater / aircon climate entity)
    pub entity: String,
    /// entity actually called when it differs (e.g. a wind-free switch for `AirconPreset`)
    pub target_entity: Option<String>,
    /// The command.
    pub cmd: Command,
    /// Reason shown in the log.
    pub reason: String,
    /// The aircon was switched on by a person (assist may only touch those).
    pub aircon_on_by_person: bool,
    /// the other device of the room is active (aircon running / heater calling for heat)
    pub other_active: bool,
    /// The device state the decision was based on.
    pub expected: Expected,
    /// Heater set-temperature: since when the target has been stable (guard dwell rule).
    pub target_since: Option<i64>,
    /// heating intent this item came from (fed back to the policy)
    pub heating: Option<ha_thermal_core::policy::Intent>,
    /// Cooling intent this item came from (fed back to the policy).
    pub cooling: Option<ha_thermal_core::cooling::CoolIntent>,
}

/// What became of a queue item.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Sent and confirmed by the device state.
    Applied,
    /// Observation mode: it would have been sent now.
    Observed,
    /// Sent, but the new state did not appear within [`VERIFY_S`].
    Unverified,
    /// The service call failed (the state is still verified; reported if it did not appear).
    CallFailed(String),
    /// The guard refused it (machine-readable reason).
    Rejected(String),
    /// The device changed since the decision; dropped.
    Stale,
}

impl Outcome {
    /// It reached the bus (or would have, in observation mode).
    pub fn reached_bus(&self) -> bool {
        matches!(self, Outcome::Applied | Outcome::Observed | Outcome::Unverified | Outcome::CallFailed(_))
    }

    /// The new state is in place (observation mode: assumed).
    pub fn applied(&self) -> bool {
        matches!(self, Outcome::Applied | Outcome::Observed)
    }

    /// What the policy learns from it.
    pub fn delivery(&self) -> Delivery {
        match self {
            Outcome::Applied | Outcome::Observed => Delivery::Applied,
            Outcome::Unverified | Outcome::CallFailed(_) => Delivery::Unverified,
            Outcome::Rejected(why) => Delivery::Rejected(why.clone()),
            Outcome::Stale => Delivery::Rejected("stale".into()),
        }
    }
}

/// Outcome of one item.
#[derive(Debug, Clone)]
pub struct Executed {
    /// The item.
    pub item: Item,
    /// What happened.
    pub outcome: Outcome,
    /// When it was processed (unix seconds).
    pub ts: i64,
}

/// Commands sent recently: the guard's per-device budget, bus spacing and hourly circuit
/// breaker. Persisted before every send so they hold across restarts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CommandLedger {
    /// Last command per device entity (unix seconds).
    pub last_device: HashMap<String, i64>,
    /// Last command per bus (unix seconds).
    pub last_bus: HashMap<String, i64>,
    /// Send times of the last two hours (unix seconds).
    pub recent: Vec<i64>,
}

impl CommandLedger {
    /// Record a send.
    pub fn record(&mut self, device: &str, bus: &str, now: i64) {
        self.last_device.insert(device.to_string(), now);
        self.last_bus.insert(bus.to_string(), now);
        self.recent.push(now);
        self.recent.retain(|t| *t > now - 2 * HOUR_S);
    }

    /// Commands sent in the hour before `now`.
    pub fn in_last_hour(&self, now: i64) -> usize {
        self.recent.iter().filter(|t| **t > now - HOUR_S).count()
    }

    /// A ledger in which every device and bus was commanded at `now` (fail closed: each device
    /// waits its full budget).
    pub fn all_sent_at(devices: &[String], now: i64) -> CommandLedger {
        let mut l = CommandLedger::default();
        for d in devices {
            l.last_device.insert(d.clone(), now);
        }
        for bus in [HEATER_BUS, AIRCON_BUS] {
            l.last_bus.insert(bus.into(), now);
        }
        l
    }

    /// Clamp times later than `now` to `now` (after the clock went back, devices wait their
    /// budget from now instead of until real time catches up).
    pub fn clamp_future(&mut self, now: i64) {
        for t in self.last_device.values_mut().chain(self.last_bus.values_mut()).chain(self.recent.iter_mut()) {
            *t = (*t).min(now);
        }
    }
}

/// Which bus a command uses (bus spacing is per bus).
pub fn bus_of(cmd: &Command) -> &'static str {
    if cmd.is_heater() { HEATER_BUS } else { AIRCON_BUS }
}

/// Live state of a device for the guard.
pub fn live_of(shared: &Shared, entity: &str) -> LiveDevice {
    let st = crate::app::read(&shared.store);
    match st.get(entity) {
        Some(e) => LiveDevice {
            available: e.available() && shared.ha.is_connected(),
            mode: e.state.clone(),
            preset: e.str_attr("preset_mode").map(|s| s.to_string()),
            sp: e.num("temperature"),
            reading: e.num("current_temperature"),
        },
        None => LiveDevice::default(),
    }
}

/// Whether the live device differs from the state the decision was based on.
pub fn is_stale(expected: &Expected, live: &LiveDevice) -> bool {
    let same_sp = match (expected.sp, live.sp) {
        (Some(a), Some(b)) => (a - b).abs() < 0.01,
        (None, None) => true,
        _ => false,
    };
    live.available && (live.mode != expected.mode || !same_sp)
}

/// What the command changes on the called entity (for echo recognition).
pub fn expectation(cmd: &Command, via_switch: bool) -> Expect {
    match cmd {
        Command::HeaterSetTemp { value } | Command::AirconSetTemp { value } => Expect::Setpoint(*value as f64),
        Command::HeaterAwayOn => Expect::AwayOn,
        Command::HeaterAwayOff => Expect::AwayOff,
        Command::AirconHvacMode { mode } => Expect::HvacMode(mode.clone()),
        Command::AirconPreset { preset } if via_switch => Expect::Switch(preset != "none"),
        Command::AirconPreset { preset } => Expect::Preset(preset.clone()),
        Command::AirconFanMode { fan } => Expect::FanMode(fan.clone()),
    }
}

fn applied(shared: &Shared, it: &Item) -> bool {
    let entity = it.target_entity.as_deref().unwrap_or(&it.entity);
    let st = crate::app::read(&shared.store);
    let Some(e) = st.get(entity) else { return false };
    let sp = e.num("temperature");
    match &it.cmd {
        Command::HeaterSetTemp { value } | Command::AirconSetTemp { value } => sp.is_some_and(|v| (v - *value as f64).abs() < 0.01),
        Command::HeaterAwayOn => e.str_attr("preset_mode") == Some("away") || sp.is_some_and(|v| v <= 10.0),
        Command::HeaterAwayOff => e.str_attr("preset_mode") != Some("away") && sp.is_some_and(|v| v > 10.0),
        Command::AirconHvacMode { mode } => e.state == *mode,
        Command::AirconPreset { preset } if it.target_entity.is_some() => (e.state == "on") == (preset != "none"),
        Command::AirconPreset { preset } => e.str_attr("preset_mode") == Some(preset.as_str()),
        Command::AirconFanMode { fan } => e.str_attr("fan_mode") == Some(fan.as_str()),
    }
}

/// (domain, service, data) of a command on a climate entity.
pub fn service_of(cmd: &Command) -> (&'static str, &'static str, serde_json::Value) {
    match cmd {
        Command::HeaterSetTemp { value } | Command::AirconSetTemp { value } => ("climate", "set_temperature", json!({"temperature": value})),
        Command::HeaterAwayOn => ("climate", "set_preset_mode", json!({"preset_mode": "away"})),
        Command::HeaterAwayOff => ("climate", "set_preset_mode", json!({"preset_mode": "none"})),
        Command::AirconHvacMode { mode } => ("climate", "set_hvac_mode", json!({"hvac_mode": mode})),
        Command::AirconPreset { preset } => ("climate", "set_preset_mode", json!({"preset_mode": preset})),
        Command::AirconFanMode { fan } => ("climate", "set_fan_mode", json!({"fan_mode": fan})),
    }
}

/// The command queue (owns the bus pacing).
pub struct Queue {
    shared: Arc<Shared>,
    failures: usize,
}

impl Queue {
    /// A queue bound to the shared state.
    pub fn new(shared: Arc<Shared>) -> Self {
        Queue { shared, failures: 0 }
    }

    fn ctx(&self, it: &Item, now: i64) -> GuardCtx {
        let sh = &self.shared;
        let s = crate::app::read(&sh.settings);
        let room = sh.cfg.rooms.get(it.room).map(|r| r.id.as_str()).unwrap_or_default();
        let ledger = lock(&sh.ledger);
        GuardCtx {
            now,
            season: *crate::app::read(&sh.mode),
            kill_switch_on: sh.kill_switch_on(),
            safety_stop: sh.safety_stop().is_some(),
            room_enabled: s.heating_on(room),
            cool_permission: s.cool_mode(room),
            last_device_cmd: ledger.last_device.get(&it.entity).copied(),
            last_bus_cmd: ledger.last_bus.get(bus_of(&it.cmd)).copied(),
            cmds_last_hour: ledger.in_last_hour(now),
            // the hold as it is now (a person may have changed the room while the item waited)
            hold_until: crate::app::read(&sh.holds).get(&it.entity).copied().filter(|h| *h > now),
            other_device_active: it.other_active,
            aircon_on_by_person: it.aircon_on_by_person,
            target_since: it.target_since,
        }
    }

    /// Wait until the guard allows the item (Ok) or refuses it / it went stale (Err).
    async fn admit(&self, it: &Item) -> Result<(), Outcome> {
        let sh = &self.shared;
        loop {
            let now = sh.clock.now();
            let live = live_of(sh, &it.entity);
            if is_stale(&it.expected, &live) {
                return Err(Outcome::Stale);
            }
            match guard::check(&sh.svc.guard, &it.cmd, &live, &self.ctx(it, now)) {
                Verdict::Allow => return Ok(()),
                Verdict::Wait { seconds } => sh.clock.sleep(seconds as f64 + 0.05).await,
                Verdict::Reject { why } => return Err(Outcome::Rejected(why)),
            }
        }
    }

    /// Record the send in the ledger and persist it before the call (write-ahead). If it cannot
    /// be persisted, nothing is recorded and the command must not be sent (a crash-restart could
    /// otherwise repeat it within the budget).
    fn record_send(&self, it: &Item, now: i64) -> Result<(), crate::persist::PersistError> {
        let sh = &self.shared;
        let mut ledger = lock(&sh.ledger);
        let mut next = ledger.clone();
        next.record(&it.entity, bus_of(&it.cmd), now);
        crate::persist::write_json(&sh.state_path(LEDGER_FILE), &next)?;
        *ledger = next;
        Ok(())
    }

    /// Process one item to completion (stale check, guard, wait, send, verify).
    pub async fn process(&mut self, it: Item) -> Executed {
        let sh = self.shared.clone();
        let name = sh.room_name(it.room);
        let room_id = sh.room_id(it.room);
        let label = it.cmd.label();
        if let Err(outcome) = self.admit(&it).await {
            let text = match &outcome {
                Outcome::Stale => format!("{name} {label} 취소: 결정 이후 설정이 바뀜 ({})", it.reason),
                Outcome::Rejected(why) => format!("{name} {label} 보류: {why} ({})", it.reason),
                other => format!("{name} {label}: {other:?}"),
            };
            sh.push_log("guard", Some(&room_id), text, Some(false));
            return Executed { item: it, outcome, ts: sh.clock.now() };
        }
        let now = sh.clock.now();
        if let Err(e) = self.record_send(&it, now) {
            tracing::error!("command ledger not written, command dropped: {e}");
            sh.push_log("guard", Some(&room_id), format!("{name} {label} 취소: 명령 기록을 저장하지 못함 ({e})"), Some(false));
            return Executed { item: it, outcome: Outcome::Rejected(LEDGER_UNWRITABLE.into()), ts: now };
        }
        if sh.dry_run {
            sh.push_log("command", Some(&room_id), format!("[관찰 모드] {name} {label} 보낼 예정 ({})", it.reason), Some(true));
            return Executed { item: it, outcome: Outcome::Observed, ts: now };
        }
        let outcome = self.send_and_verify(&it).await;
        match &outcome {
            Outcome::Applied => {
                self.failures = 0;
                sh.push_log("command", Some(&room_id), format!("{name} {label} ({})", it.reason), Some(true));
            }
            other => {
                self.failures += 1;
                let note = match other {
                    Outcome::CallFailed(e) => format!("call failed: {e}"),
                    _ => format!("not applied within {VERIFY_S:.0} s"),
                };
                sh.push_log("verify", Some(&room_id), format!("{name} {label} 미반영 - 재시도 없음, 60분 보류 ({note})"), Some(false));
                if self.failures >= VERIFY_FAILURES_TRIP {
                    sh.trip(format!("명령 확인 실패 {}회 연속 ({name})", self.failures));
                }
            }
        }
        Executed { item: it, outcome, ts: now }
    }

    async fn send_and_verify(&self, it: &Item) -> Outcome {
        let sh = &self.shared;
        let (domain, service, data) = match (&it.cmd, &it.target_entity) {
            (Command::AirconPreset { preset }, Some(_)) => ("switch", if preset != "none" { "turn_on" } else { "turn_off" }, json!({})),
            _ => service_of(&it.cmd),
        };
        let call_entity = it.target_entity.clone().unwrap_or_else(|| it.entity.clone());
        {
            let mut st = crate::app::write(&sh.store);
            let before = Baseline::of(st.get(&call_entity));
            let expect = expectation(&it.cmd, it.target_entity.is_some());
            st.note_sent(SentCmd::new(call_entity.clone(), sh.now(), expect, before));
        }
        let res = sh.ha.call_service(domain, service, &call_entity, data).await;
        match &res {
            Ok(Some(ctx)) => crate::app::write(&sh.store).note_ours(ctx, sh.now()),
            Ok(None) => {}
            Err(e) => tracing::warn!("call_service failed: {e:#}"),
        }
        // verification: wait for the state, no retry
        let deadline = sh.now() + VERIFY_S;
        while sh.now() < deadline && !applied(sh, it) {
            sh.clock.sleep(1.0).await;
        }
        match (res, applied(sh, it)) {
            (_, true) => Outcome::Applied,
            (Err(e), false) => Outcome::CallFailed(format!("{e:#}")),
            (Ok(_), false) => Outcome::Unverified,
        }
    }
}

/// Queue task: process items strictly one at a time and report results to the controller.
pub async fn run(shared: Arc<Shared>, mut rx: mpsc::Receiver<Item>) {
    let mut q = Queue::new(shared.clone());
    while let Some(it) = rx.recv().await {
        let ex = q.process(it).await;
        if shared.ctl.send(ControlMsg::Executed(ex)).await.is_err() {
            tracing::error!("controller gone; command queue stops");
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::Clock;
    use ha_thermal_core::season::Mode;
    use std::sync::atomic::Ordering;

    const HEATER: &str = "climate.r_heater";

    /// A one-heater site, connected, armed, heating season, 19:00.
    fn shared(data: std::path::PathBuf) -> (Arc<Shared>, mpsc::Receiver<ControlMsg>) {
        let cfg = ha_thermal_core::config::Config::from_yaml_str(&format!(
            "weather_entity: weather.home\npersons: [{{ id: a, name: A }}]\nrooms: [{{ id: r, name: R, heater: {HEATER}, occupants: [a] }}]"
        ))
        .unwrap();
        let (ctl, rx) = mpsc::channel(8);
        let start = ha_thermal_core::time::parse_kst("2026-12-01 19:00").unwrap_or_default() as f64;
        let svc = Arc::new(crate::settings::ServiceCfg::default());
        let sh = Shared::new(Clock::virtual_at(start, 1.0), Arc::new(cfg), svc, data, [HEATER.to_string()].into_iter().collect(), ctl);
        sh.ha.connected.store(true, Ordering::SeqCst);
        sh.kill_switch.store(true, Ordering::SeqCst);
        *crate::app::write(&sh.mode) = Mode::Heating;
        let state = json!({"entity_id": HEATER, "state": "heat", "attributes": {"temperature": 20, "preset_mode": "none", "current_temperature": 19},
                           "last_changed": "2026-12-01T10:00:00+00:00", "context": {"id": "x"}});
        crate::app::write(&sh.store).load_snapshot(&[state]);
        (Arc::new(sh), rx)
    }

    fn away_on() -> Item {
        Item {
            room: 0,
            entity: HEATER.into(),
            target_entity: None,
            cmd: Command::HeaterAwayOn,
            reason: "test".into(),
            aircon_on_by_person: false,
            other_active: false,
            expected: Expected { sp: Some(20.0), mode: "heat".into() },
            target_since: None,
            heating: None,
            cooling: None,
        }
    }

    fn dir(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("hat-queue-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_file(&d);
        d
    }

    /// Regression: the hold was copied into the item when it was queued; a person's change while
    /// the item waited (e.g. leaving and re-entering away during the settle wait) was missed.
    #[tokio::test(start_paused = true)]
    async fn the_hold_is_read_when_the_items_turn_comes() {
        let (sh, _rx) = shared(dir("hold"));
        let item = away_on();
        crate::app::write(&sh.holds).insert(HEATER.into(), sh.clock.now() + 3600);
        let ex = Queue::new(sh.clone()).process(item).await;
        assert_eq!(ex.outcome, Outcome::Rejected("manual_hold".into()));
    }

    /// Regression: a ledger that could not be written was only logged, and the command was sent.
    #[tokio::test(start_paused = true)]
    async fn no_command_is_sent_without_a_persisted_ledger_entry() {
        let data = dir("ledger");
        let (sh, _rx) = shared(data.clone());
        // the ledger cannot be replaced (a folder sits where the file goes)
        std::fs::create_dir_all(data.join(LEDGER_FILE).join("x")).unwrap();
        let ex = Queue::new(sh.clone()).process(away_on()).await;
        assert_eq!(ex.outcome, Outcome::Rejected(LEDGER_UNWRITABLE.into()));
        assert!(crate::app::lock(&sh.ledger).last_device.is_empty(), "nothing recorded for a command not sent");
        assert!(crate::app::read(&sh.store).sent.is_empty(), "no call was made");
        let _ = std::fs::remove_dir_all(data);
    }

    #[test]
    fn ledger_times_after_now_are_clamped() {
        let mut l = CommandLedger::default();
        l.record(HEATER, HEATER_BUS, 5000);
        l.clamp_future(1000);
        assert_eq!((l.last_device.get(HEATER), l.last_bus.get(HEATER_BUS), l.recent.as_slice()), (Some(&1000), Some(&1000), &[1000][..]));
        let closed = CommandLedger::all_sent_at(&[HEATER.to_string()], 7);
        assert_eq!((closed.last_device.get(HEATER), closed.last_bus.get(AIRCON_BUS)), (Some(&7), Some(&7)));
    }

    fn live(mode: &str, sp: Option<f64>) -> LiveDevice {
        LiveDevice { available: true, mode: mode.into(), sp, ..Default::default() }
    }

    /// Regression: queued aircon commands were sent even after a person changed the unit while
    /// the item waited (the stale check covered heaters only).
    #[test]
    fn a_changed_device_makes_the_item_stale() {
        let exp = Expected { sp: Some(25.0), mode: "cool".into() };
        assert!(!is_stale(&exp, &live("cool", Some(25.0))));
        assert!(is_stale(&exp, &live("cool", Some(23.0))), "a person changed the setpoint");
        assert!(is_stale(&exp, &live("dry", Some(25.0))), "a person changed the mode");
        assert!(is_stale(&exp, &live("off", Some(25.0))), "a person switched it off");
        assert!(!is_stale(&exp, &LiveDevice::default()), "unavailable is the guard's call");
    }

    #[test]
    fn the_ledger_keeps_two_hours() {
        let mut l = CommandLedger::default();
        l.record("climate.a", "wallpad", 0);
        l.record("climate.b", "wallpad", 4000);
        l.record("climate.a", "wallpad", 8000);
        assert_eq!(l.recent, vec![4000, 8000]);
        assert_eq!(l.in_last_hour(8000), 1);
        assert_eq!(l.last_device.get("climate.a"), Some(&8000));
        let back: CommandLedger = serde_json::from_value(serde_json::to_value(&l).unwrap()).unwrap();
        assert_eq!(back.last_bus.get("wallpad"), Some(&8000));
    }
}
