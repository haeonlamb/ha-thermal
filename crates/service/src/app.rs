//! State shared between the tasks (controller, queue, MQTT, web, refit).

use crate::clock::Clock;
use crate::ha::HaClient;
use crate::persist::Load;
use crate::settings::{ServiceCfg, Settings};
use crate::store::Store;
use crate::timeline::Timeline;
use ha_thermal_core::config::Config;
use ha_thermal_core::guard::CoolPermission;
use ha_thermal_core::season::Mode;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::{mpsc, oneshot};

/// The controller counts as alive if it completed a step within this many seconds (`/healthz`).
pub const HEALTHY_WITHIN_S: f64 = 180.0;
/// File of the latched safety stop (runtime state folder).
pub const SAFETY_FILE: &str = "safety.json";
/// Runtime state folder of observation mode (dry run), inside the data folder: observation
/// never writes the production runtime state.
pub const OBSERVE_DIR: &str = "observe";
/// Reason of the latch an unreadable [`SAFETY_FILE`] starts with (fail closed).
pub const SAFETY_FILE_UNREADABLE: &str = "안전 정지 상태 파일을 읽지 못해 정지했어요 — 확인 후 해제";
/// Attempts to write the safety latch before the failure is reported on the latch.
pub const SAFETY_WRITE_ATTEMPTS: usize = 3;

/// One line of the decision log (UI, `/data/log.jsonl`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogEntry {
    /// Time (unix seconds).
    pub ts: i64,
    /// Kind: decision, command, verify, guard, manual, learn, presence, season, refit, system.
    pub kind: String,
    /// Room id, if room specific.
    pub room: Option<String>,
    /// Human-readable Korean text.
    pub text: String,
    /// Success flag for commands and system events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
}

/// A latched safety stop (no command until reset in the UI).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SafetyStop {
    /// When it tripped (unix seconds).
    pub since: i64,
    /// The latch could not be written to disk (it holds in memory; retried every step).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persist_error: Option<String>,
    /// Why it tripped.
    pub reason: String,
}

/// JSON snapshots served by the web API, refreshed by the controller.
#[derive(Default)]
pub struct Snapshots {
    /// `api/state`.
    pub state: Value,
    /// `api/learning`.
    pub learning: Value,
    /// `api/model`.
    pub model: Value,
    /// `api/settings`.
    pub settings: Value,
    /// per room: {"t","reading","setpoint","target"} for the next hours
    pub forecast: Vec<Value>,
}

/// Reply channel of a control message: the new state JSON or an error text.
pub type Reply = oneshot::Sender<Result<Value, String>>;

/// Messages to the controller task (UI, MQTT, queue, background jobs).
pub enum ControlMsg {
    /// Switch the whole controller on or off.
    KillSwitch(bool, Option<Reply>),
    /// Switch heating control of one room on or off.
    RoomHeating(String, bool, Option<Reply>),
    /// Set the cooling mode of one room.
    RoomCooling(String, CoolPermission, Option<Reply>),
    /// Apply a (partial) settings JSON; replies with the validated settings or an error.
    Settings(Value, Reply),
    /// Clear a latched safety stop.
    SafetyReset(Reply),
    /// Start a refit now.
    Refit(Reply),
    /// Restore a model/parameter version by id.
    Rollback(String, Reply),
    /// command queue result
    Executed(crate::queue::Executed),
    /// Result of a refit job.
    RefitDone(Box<crate::refit::Outcome>),
    /// Result of the first-start seeding job.
    Seeded(Box<crate::seed::SeedData>),
    /// MQTT (re)connected: republish everything
    Republish,
    /// persist everything and stop (SIGTERM from the Supervisor)
    Shutdown(Reply),
}

/// Read-lock that survives a poisoned lock (a panicked writer must not take the service down).
pub fn read<T>(l: &RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    l.read().unwrap_or_else(|e| e.into_inner())
}

/// Write-lock, poison tolerant.
pub fn write<T>(l: &RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    l.write().unwrap_or_else(|e| e.into_inner())
}

/// Mutex lock, poison tolerant.
pub fn lock<T>(l: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    l.lock().unwrap_or_else(|e| e.into_inner())
}

/// State shared by all tasks.
pub struct Shared {
    /// The service clock (real, or virtual in tests).
    pub clock: Clock,
    /// Site configuration.
    pub cfg: Arc<Config>,
    /// Service configuration.
    pub svc: Arc<ServiceCfg>,
    /// Persistent data folder (`/data` in the add-on).
    pub data_dir: PathBuf,
    /// Live entity states.
    pub store: RwLock<Store>,
    /// Home Assistant WebSocket client.
    pub ha: Arc<HaClient>,
    /// Web API snapshots.
    pub snap: RwLock<Snapshots>,
    /// Recent decision log (bounded).
    pub log: Mutex<VecDeque<LogEntry>>,
    /// 5-minute history for the charts.
    pub timeline: RwLock<Timeline>,
    /// Sender to the controller task.
    pub ctl: mpsc::Sender<ControlMsg>,
    /// MQTT connection state (UI).
    pub mqtt_connected: AtomicBool,
    /// live gates the queue re-checks before sending
    pub kill_switch: AtomicBool,
    /// Resolved season (re-checked by the queue).
    pub mode: RwLock<Mode>,
    /// Owner settings (re-checked by the queue).
    pub settings: RwLock<Settings>,
    /// Latched safety stop, if any (persisted in [`SAFETY_FILE`]).
    pub safety: RwLock<Option<SafetyStop>>,
    /// Commands sent recently (queue budget, bus spacing, hourly limit; persisted by the queue).
    pub ledger: Mutex<crate::queue::CommandLedger>,
    /// The policies' hold end per device entity (unix seconds), published by the controller
    /// after every step; the queue checks it when an item's turn comes.
    pub holds: RwLock<std::collections::HashMap<String, i64>>,
    /// Monotonic clock seconds (f64 bits) of the last completed controller step (`/healthz`).
    pub heartbeat: AtomicU64,
    /// Observation mode (dry run): decide and log, never call services, never publish.
    pub dry_run: bool,
}

impl Shared {
    /// Shared state for a service run; restores the persisted safety latch and command ledger
    /// from the runtime state folder.
    pub fn new(
        clock: Clock,
        cfg: Arc<Config>,
        svc: Arc<ServiceCfg>,
        data_dir: PathBuf,
        watched: std::collections::HashSet<String>,
        ctl: mpsc::Sender<ControlMsg>,
    ) -> Shared {
        let n_rooms = cfg.rooms.len();
        let dry_run = svc.dry_run;
        let sh = Shared {
            ha: HaClient::new(clock.clone()),
            heartbeat: AtomicU64::new(clock.mono_s().to_bits()),
            clock,
            cfg,
            svc,
            data_dir,
            store: RwLock::new(Store::new(watched)),
            snap: RwLock::new(Default::default()),
            log: Mutex::new(Default::default()),
            timeline: RwLock::new(Timeline::new(n_rooms)),
            ctl,
            mqtt_connected: AtomicBool::new(false),
            kill_switch: AtomicBool::new(false),
            mode: RwLock::new(Default::default()),
            settings: RwLock::new(Default::default()),
            safety: RwLock::new(None),
            ledger: Mutex::new(Default::default()),
            holds: RwLock::new(Default::default()),
            dry_run,
        };
        let now = sh.clock.now();
        sh.load_safety(now);
        sh.load_ledger(now);
        let tl: Option<Timeline> = crate::persist::load_state(&sh.data_dir.join("timeline.json"), now).ok();
        if let Some(tl) = tl.filter(|t| t.rooms.len() == n_rooms) {
            *write(&sh.timeline) = tl;
        }
        sh
    }

    /// Restore the latch. An unreadable file fails closed: the service starts latched (and
    /// writes that latch, so a restart stays latched until the owner resets it).
    fn load_safety(&self, now: i64) {
        let stop = match crate::persist::load_state::<SafetyStop>(&self.state_path(SAFETY_FILE), now) {
            Load::Loaded(s) => Some(s),
            Load::Missing => None,
            Load::Unreadable => {
                let mut s = SafetyStop { since: now, reason: SAFETY_FILE_UNREADABLE.into(), persist_error: None };
                s.persist_error = self.save_safety(&s).err();
                Some(s)
            }
        };
        *write(&self.safety) = stop;
    }

    /// Restore the command ledger, with entries later than now clamped to now. An unreadable
    /// ledger fails closed: every device counts as commanded just now.
    fn load_ledger(&self, now: i64) {
        let mut ledger = match crate::persist::load_state::<crate::queue::CommandLedger>(&self.state_path(crate::queue::LEDGER_FILE), now) {
            Load::Loaded(l) => l,
            Load::Missing => Default::default(),
            Load::Unreadable => {
                tracing::error!("command ledger unreadable: every device waits its full budget");
                crate::queue::CommandLedger::all_sent_at(&self.devices(), now)
            }
        };
        ledger.clamp_future(now);
        *lock(&self.ledger) = ledger;
    }

    /// Every device entity (heaters and aircons) of the site.
    pub fn devices(&self) -> Vec<String> {
        self.cfg.rooms.iter().flat_map(|r| std::iter::once(r.heater.clone()).chain(r.aircon.clone())).collect()
    }

    /// Path of a runtime state file: the data folder, or its [`OBSERVE_DIR`] in observation mode.
    pub fn state_path(&self, file: &str) -> PathBuf {
        if self.dry_run { self.data_dir.join(OBSERVE_DIR).join(file) } else { self.data_dir.join(file) }
    }

    /// Record a completed controller step.
    pub fn beat(&self) {
        self.heartbeat.store(self.clock.mono_s().to_bits(), Ordering::SeqCst);
    }

    /// Whether the controller completed a step within [`HEALTHY_WITHIN_S`].
    pub fn healthy(&self) -> bool {
        self.clock.mono_s() - f64::from_bits(self.heartbeat.load(Ordering::SeqCst)) <= HEALTHY_WITHIN_S
    }

    /// Current time (unix seconds, fractional).
    pub fn now(&self) -> f64 {
        self.clock.now_f()
    }

    /// Append to the decision log (memory, file and tracing).
    pub fn push_log(&self, kind: &str, room: Option<&str>, text: String, ok: Option<bool>) {
        let e = LogEntry { ts: self.clock.now(), kind: kind.into(), room: room.map(|s| s.to_string()), text, ok };
        tracing::info!(target: "decision", "[{}]{} {}", e.kind, e.room.as_deref().map(|r| format!(" {r}")).unwrap_or_default(), e.text);
        let _ = crate::persist::append_jsonl(&self.data_dir.join("log.jsonl"), &e, 8 << 20);
        let mut l = crate::app::lock(&self.log);
        l.push_back(e);
        while l.len() > 3000 {
            l.pop_front();
        }
    }

    /// Display name of room index `r`.
    pub fn room_name(&self, r: usize) -> String {
        self.cfg.rooms.get(r).map(|x| x.name_ko.clone()).unwrap_or_default()
    }

    /// Id of room index `r`.
    pub fn room_id(&self, r: usize) -> String {
        self.cfg.rooms.get(r).map(|x| x.id.clone()).unwrap_or_default()
    }

    /// The current safety stop, if latched.
    pub fn safety_stop(&self) -> Option<SafetyStop> {
        crate::app::read(&self.safety).clone()
    }

    /// Latch the safety stop (first reason wins) and persist it right away: it survives a
    /// restart and is cleared only by [`Shared::reset_safety`]. If it cannot be written, the
    /// latch holds in memory with `persist_error` set (shown in the UI) and the controller
    /// retries the write every step ([`Shared::retry_safety_persist`]).
    pub fn trip(&self, reason: String) {
        let mut s = crate::app::write(&self.safety);
        if s.is_some() {
            return;
        }
        let mut stop = SafetyStop { since: self.clock.now(), reason: reason.clone(), persist_error: None };
        stop.persist_error = self.save_safety(&stop).err();
        let unsaved = stop.persist_error.clone();
        *s = Some(stop);
        drop(s);
        self.push_log("system", None, format!("안전 정지: {reason} (명령 중단, 확인 후 해제 필요)"), Some(false));
        if let Some(e) = unsaved {
            self.push_log("system", None, format!("안전 정지 상태를 저장하지 못함 - 계속 재시도 ({e})"), Some(false));
        }
    }

    /// Write the latch, retrying a few times.
    fn save_safety(&self, stop: &SafetyStop) -> Result<(), String> {
        let saved = SafetyStop { persist_error: None, ..stop.clone() };
        let mut last = String::new();
        for attempt in 1..=SAFETY_WRITE_ATTEMPTS {
            match crate::persist::write_json(&self.state_path(SAFETY_FILE), &saved) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    tracing::error!("persist safety stop (attempt {attempt}/{SAFETY_WRITE_ATTEMPTS}): {e}");
                    last = e.to_string();
                }
            }
        }
        Err(last)
    }

    /// Retry writing a latch that could not be persisted (called every controller step).
    pub fn retry_safety_persist(&self) {
        let mut s = crate::app::write(&self.safety);
        if let Some(stop) = s.as_mut().filter(|s| s.persist_error.is_some()) {
            stop.persist_error = self.save_safety(stop).err();
            if stop.persist_error.is_none() {
                tracing::info!("safety stop persisted");
            }
        }
    }

    /// Clear a latched safety stop (the owner's explicit reset in the UI).
    pub fn reset_safety(&self) {
        *crate::app::write(&self.safety) = None;
        match std::fs::remove_file(self.state_path(SAFETY_FILE)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => tracing::error!("remove safety stop file: {e}"),
            _ => {}
        }
    }

    /// Whether the kill switch is on.
    pub fn kill_switch_on(&self) -> bool {
        self.kill_switch.load(Ordering::SeqCst)
    }

    /// Restore the last log entries from /data/log.jsonl (UI continuity after a restart).
    pub fn load_log(&self) {
        let Ok(s) = std::fs::read_to_string(self.data_dir.join("log.jsonl")) else { return };
        let mut l = crate::app::lock(&self.log);
        for line in s.lines().rev().take(3000).collect::<Vec<_>>().into_iter().rev() {
            if let Ok(e) = serde_json::from_str::<LogEntry>(line) {
                l.push_back(e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::LEDGER_FILE;

    fn shared(data: PathBuf) -> Shared {
        let cfg = Config::from_yaml_str(
            "weather_entity: weather.home\npersons: [{ id: a, name: A }]\nrooms: [{ id: r, name: R, heater: climate.r_heater, occupants: [a] }]",
        )
        .unwrap();
        let (ctl, _rx) = mpsc::channel(8);
        Shared::new(Clock::virtual_at(1_800_000_000.0, 1.0), Arc::new(cfg), Arc::new(ServiceCfg::default()), data, Default::default(), ctl)
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("hat-app-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_file(&d);
        d
    }

    /// Regression: an unreadable safety.json started unlatched (fail open).
    #[test]
    fn an_unreadable_latch_file_starts_latched() {
        let d = dir("latch");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(SAFETY_FILE), "{ broken").unwrap();
        let sh = shared(d.clone());
        let stop = sh.safety_stop().expect("latched");
        assert_eq!(stop.reason, SAFETY_FILE_UNREADABLE);
        assert!(std::fs::read_dir(&d).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("safety.json.bad-")), "kept aside");
        assert!(shared(d.clone()).safety_stop().is_some(), "and still latched after the next restart");
        let _ = std::fs::remove_dir_all(d);
    }

    /// Regression: a latch that could not be written was only logged.
    #[test]
    fn a_latch_that_cannot_be_written_is_flagged_and_retried() {
        let d = dir("unwritable");
        std::fs::write(&d, "not a folder").unwrap();
        let sh = shared(d.clone());
        sh.trip("test".into());
        assert!(sh.safety_stop().and_then(|s| s.persist_error).is_some(), "the UI sees that the latch is not on disk");
        std::fs::remove_file(&d).unwrap();
        sh.retry_safety_persist();
        assert_eq!(sh.safety_stop().map(|s| s.persist_error), Some(None));
        assert!(d.join(SAFETY_FILE).exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn the_ledger_fails_closed_and_never_lies_in_the_future() {
        let d = dir("ledger");
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(LEDGER_FILE), "[").unwrap();
        let sh = shared(d.clone());
        assert_eq!(lock(&sh.ledger).last_device.get("climate.r_heater"), Some(&1_800_000_000), "unreadable: every device waits its budget");
        let future = serde_json::json!({"last_device": {"climate.r_heater": 1_900_000_000i64}, "recent": [1_900_000_000i64]});
        std::fs::write(d.join(LEDGER_FILE), future.to_string()).unwrap();
        let sh = shared(d.clone());
        assert_eq!(lock(&sh.ledger).last_device.get("climate.r_heater"), Some(&1_800_000_000), "clamped to now");
        let _ = std::fs::remove_dir_all(d);
    }
}
