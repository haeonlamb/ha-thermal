//! The controller task: owns the policies, turns events and ticks into observations, sends
//! intents to the queue, publishes snapshots. Step logic: `ctl_step.rs`; JSON: `ctl_json.rs`.
//!
//! Observation mode (dry run) never writes production state: its runtime state lives in
//! `<data>/observe/`, its parameter overlay (other automations' changes do not hold rooms) stays
//! in memory, the legacy YAML helpers are imported into memory at every start, and the kill
//! switch and its migration flag are written with their production values. The first live start
//! imports the YAML helpers and the kill switch, persists them and marks them migrated.

use crate::app::{ControlMsg, Shared};
use crate::ha::HaEvent;
use crate::observe::ActivityTrack;
use crate::settings::Settings;
use crate::store::Ent;
use ha_thermal_core::cooling::{CoolingParams, CoolingPolicy, CoolingState};
use ha_thermal_core::policy::Origin;
use ha_thermal_core::policy::heating::{HeatingParams, HeatingPolicy, PolicyLayout, PolicyState, RoomTarget};
use ha_thermal_core::policy::learn::{ArrivalCfg, ArrivalRecord};
use ha_thermal_core::presence::PresenceTracker;
use ha_thermal_core::season::Mode;
use ha_thermal_sim::scenarios::StoredModels;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;

/// A state change triggers an extra evaluation this many seconds later (bursts coalesce).
pub const DIRTY_DEBOUNCE_S: f64 = 2.0;
/// Legacy last-command times older than this are not imported (s).
pub const YAML_LAST_CMD_MAX_AGE_S: i64 = 86_400;
/// File of the controller's runtime state (runtime state folder).
pub const STATE_FILE: &str = "state.json";
/// A failed or crashed first-start seeding is retried after this long (s).
pub const SEED_RETRY_S: i64 = 86_400;
/// Longest wait of the main loop (s): a backward clock jump re-anchors the minute tick within this.
const MAX_WAIT_S: f64 = 61.0;

/// An accepted model/parameter version (files under `/data/models` and `/data/params`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Version {
    /// Version id (KST time stamp).
    pub id: String,
    /// When it was accepted (unix seconds).
    pub ts: i64,
    /// What changed.
    pub note: String,
}

/// Controller state saved to `state.json` in the runtime state folder.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Persisted {
    /// Heating policy runtime state.
    pub heating: Option<PolicyState>,
    /// Cooling policy runtime state.
    pub cooling: Option<CoolingState>,
    /// Debounced presence per person.
    pub trackers: Vec<PresenceTracker>,
    /// Arrival learner per person.
    pub arrivals: Vec<ArrivalRecord>,
    /// The learners were seeded from the recorder history.
    pub seeded: bool,
    /// Last start of the first-start seeding (unix seconds; a crash during it is not retried at once).
    pub seed_attempt: Option<i64>,
    /// Last refit start (unix seconds).
    pub refit_last: Option<i64>,
    /// Summaries of the recent refits.
    pub refit_history: Vec<Value>,
    /// Accepted versions (rollback targets).
    pub versions: Vec<Version>,
    /// Version in use.
    pub current_version: Option<String>,
    /// Last resolved season.
    pub mode: Mode,
    /// Outdoor temperature samples (unix seconds, °C) of the last 26 h (season overlap rule).
    pub outdoor: Vec<(i64, f64)>,
    /// Last applied change (unix seconds, text) for `sensor.smart_heating_last_change`.
    pub last_change: Option<(i64, String)>,
    /// The legacy YAML helpers were imported (live mode only).
    pub yaml_migrated: bool,
    /// Migration: per-device last command times of versions before the command ledger; read
    /// once into an empty ledger, never written.
    #[serde(rename = "last_sent", skip_serializing)]
    pub legacy_last_sent: HashMap<String, i64>,
}

/// The controller task state (owns both policies).
pub struct Controller {
    pub(crate) sh: Arc<Shared>,
    pub(crate) heating: HeatingPolicy,
    pub(crate) cooling: CoolingPolicy,
    /// heating parameters as persisted (`params/current.json`): safety floors and the owner's
    /// comfort targets applied, no observation-mode overlay
    pub(crate) params: HeatingParams,
    pub(crate) p: Persisted,
    pub(crate) settings: Settings,
    /// production (kill switch, kill switch migrated) - what observation mode writes back
    pub(crate) live_switch: (bool, bool),
    pub(crate) arrival_cfg: ArrivalCfg,
    pub(crate) tracks: Vec<ActivityTrack>,
    pub(crate) origins: Vec<Option<Origin>>,
    pub(crate) cool_origins: Vec<Option<Origin>>,
    pub(crate) aircon_by_person: Vec<bool>,
    pub(crate) aircon_on_since: Vec<Option<i64>>,
    pub(crate) models: Option<StoredModels>,
    pub(crate) fit_summary: Value,
    pub(crate) cooling_study: Value,
    pub(crate) last_targets: Vec<RoomTarget>,
    pub(crate) last_target_val: Vec<Option<f64>>,
    pub(crate) cool_targets: Vec<ha_thermal_core::cooling::CoolTarget>,
    pub(crate) queue_tx: mpsc::Sender<crate::queue::Item>,
    pub(crate) mqtt_tx: Option<mpsc::Sender<crate::mqtt::Out>>,
    pub(crate) last_persist: i64,
    pub(crate) last_forecast: i64,
    pub(crate) plans: Vec<crate::forecast::RoomPlan>,
    pub(crate) unavailable_since: Vec<Option<i64>>,
    pub(crate) pause_until: i64,
    /// last (re)connect or Home Assistant start (unix seconds): start of the safety-trip grace
    pub(crate) connected_at: i64,
    /// no control until then (unix seconds) after a wall-clock jump
    pub(crate) control_pause_until: i64,
    pub(crate) outdoor_hist: VecDeque<(i64, f64)>,
    pub(crate) connected_once: bool,
    pub(crate) refit_running: bool,
    pub(crate) compare: Vec<crate::ctl_json::Agreement>,
    pub(crate) dirty: bool,
    /// never read: the MQTT outbox republishes on its own. Only `ctl_json.rs` still assigns it;
    /// remove both once that assignment is gone.
    pub(crate) stopping: bool,
    /// cooling site configuration (tariff, comfort offsets, wind-free switches, validated policy)
    pub(crate) cool_site: ha_thermal_core::cooling::site::CoolingSiteCfg,
}

/// Path of a file in the data folder.
pub fn data(sh: &Shared, f: &str) -> PathBuf {
    sh.data_dir.join(f)
}

fn resolve(base: Option<&Path>, f: &str) -> PathBuf {
    let p = PathBuf::from(f);
    if p.is_absolute() { p } else { base.map(|b| b.join(&p)).unwrap_or(p) }
}

/// Write a data file; failures are logged (the service keeps running on its in-memory state).
pub(crate) fn save(path: &Path, v: &impl Serialize) {
    if let Err(e) = crate::persist::write_json(path, v) {
        tracing::error!("persist: {e}");
    }
}

/// A data file, or else an import file from the config folder (copied into the data folder).
fn load_or_import<T: Serialize + serde::de::DeserializeOwned>(sh: &Shared, file: &str, import: Option<PathBuf>) -> Option<T> {
    let dest = data(sh, file);
    if let Some(v) = crate::persist::load_state(&dest, sh.clock.now()).ok() {
        return Some(v);
    }
    let v: T = import.and_then(|p| crate::persist::read_json(&p))?;
    save(&dest, &v);
    Some(v)
}

/// Heating parameters: `params/current.json`, else the configured import, else generic; with
/// every room filled in and the safety floors enforced.
fn heating_params(sh: &Shared, config_dir: Option<&Path>, layout: &PolicyLayout) -> HeatingParams {
    let cfg = &sh.cfg;
    let imported = sh.svc.params_file.as_ref().map(|f| resolve(config_dir, f));
    let mut p = load_or_import::<HeatingParams>(sh, "params/current.json", imported)
        .unwrap_or_else(|| HeatingParams::generic(&cfg.rooms.iter().map(|r| (r.id.clone(), r.sleeper.is_some())).collect::<Vec<_>>()));
    if sh.svc.production_options {
        p = p.with_production_options();
    }
    p.fill_missing_rooms(layout);
    p.enforce_safety();
    p
}

/// The owner settings: `settings.json`, else defaults (observation mode starts with the kill
/// switch on so that it decides; that value is never written, see `settings_for_disk`).
fn initial_settings(sh: &Shared, cool_site: &ha_thermal_core::cooling::site::CoolingSiteCfg) -> Settings {
    crate::persist::load_state(&data(sh, "settings.json"), sh.clock.now()).ok().unwrap_or_else(|| {
        let p = &cool_site.policy;
        Settings {
            kill_switch: sh.dry_run,
            cooling: crate::settings::CoolingOptions {
                sleep_offset_early: p.sleep_early_offset,
                sleep_offset_deep: p.sleep_deep_offset,
                precool: p.precool,
                off_after_empty_min: p.off_after_empty_min,
            },
            ..Default::default()
        }
    })
}

impl Controller {
    /// Load parameters, models, settings and persisted state; imports the initial files on first start.
    pub fn new(
        sh: Arc<Shared>,
        config_dir: Option<&Path>,
        queue_tx: mpsc::Sender<crate::queue::Item>,
        mqtt_tx: Option<mpsc::Sender<crate::mqtt::Out>>,
    ) -> Controller {
        let cfg = sh.cfg.clone();
        let svc = sh.svc.clone();
        let nr = cfg.rooms.len();
        let layout = PolicyLayout::from_config(&cfg);
        let mut params = heating_params(&sh, config_dir, &layout);
        let models: Option<StoredModels> = load_or_import(&sh, "models/current.json", svc.models_file.as_ref().map(|f| resolve(config_dir, f)));
        let cooling_study: Value = load_or_import(&sh, "cooling.json", svc.cooling_file.as_ref().map(|f| resolve(config_dir, f))).unwrap_or(Value::Null);
        let fit_summary: Value = load_or_import(&sh, "models/fit_summary.json", config_dir.map(|d| d.join("fit_summary.json"))).unwrap_or(Value::Null);
        let cool_site = ha_thermal_core::cooling::site::CoolingSiteCfg::from_value(&cfg.cooling).unwrap_or_else(|e| {
            tracing::warn!("site.cooling is invalid ({e:#}); using defaults");
            Default::default()
        });
        let on_disk: Option<Settings> = crate::persist::read_json(&data(&sh, "settings.json"));
        let live_switch = on_disk.map_or((false, false), |s| (s.kill_switch, s.kill_switch_migrated));
        let mut settings = initial_settings(&sh, &cool_site);
        let comfort = ha_thermal_core::comfort::load_profile(&cfg);
        let bands: Vec<_> = comfort.iter().map(|c| (c.room.clone(), c.band, c.sleep_band)).collect();
        settings.fill_defaults(&params, &bands);
        settings.apply(&mut params);
        save(&data(&sh, "params/current.json"), &params);
        let mut p: Persisted = crate::persist::load_state(&sh.state_path(STATE_FILE), sh.clock.now()).ok().unwrap_or_default();
        let mut heating = HeatingPolicy::new(params.clone(), layout);
        if let Some(st) = p.heating.take().filter(|st| st.rooms.len() == nr) {
            heating.st = st;
        }
        let mut cooling = CoolingPolicy::new(cooling_params(&cool_site.policy, &settings), nr);
        if let Some(cs) = p.cooling.take().filter(|cs| cs.rooms.len() == nr) {
            cooling.st = cs;
        }
        p.trackers.resize(cfg.persons.len(), PresenceTracker::default());
        p.arrivals.resize(cfg.persons.len(), ArrivalRecord::default());
        {
            let mut ledger = crate::app::lock(&sh.ledger);
            if ledger.last_device.is_empty() {
                ledger.last_device = std::mem::take(&mut p.legacy_last_sent);
            }
        }
        sh.kill_switch.store(settings.kill_switch, std::sync::atomic::Ordering::SeqCst);
        *crate::app::write(&sh.settings) = settings.clone();
        *crate::app::write(&sh.mode) = p.mode;
        let outdoor_hist = p.outdoor.iter().copied().collect();
        let mut c = Controller {
            sh,
            heating,
            cooling,
            params,
            p,
            settings,
            live_switch,
            arrival_cfg: ArrivalCfg::default(),
            tracks: vec![ActivityTrack::default(); nr],
            origins: vec![None; nr],
            cool_origins: vec![None; nr],
            aircon_by_person: vec![false; nr],
            aircon_on_since: vec![None; nr],
            models,
            fit_summary,
            cooling_study,
            last_targets: vec![],
            last_target_val: vec![None; nr],
            cool_targets: vec![],
            queue_tx,
            mqtt_tx,
            last_persist: 0,
            last_forecast: 0,
            plans: vec![],
            unavailable_since: vec![None; nr],
            pause_until: 0,
            connected_at: 0,
            control_pause_until: 0,
            outdoor_hist,
            connected_once: false,
            refit_running: false,
            compare: vec![crate::ctl_json::Agreement::default(); nr],
            dirty: true,
            stopping: false,
            cool_site,
        };
        c.apply_params();
        c
    }

    /// The heating parameters the policy runs with: the persisted ones, plus in observation
    /// mode the overlay that keeps the legacy controller's (automation) changes from holding
    /// rooms. The overlay is never written.
    fn runtime_params(&self) -> HeatingParams {
        let mut p = self.params.clone();
        if self.sh.dry_run {
            p.automation_changes_hold = false;
        }
        p
    }

    /// Hand the current parameters to the heating policy (which re-enforces the safety floors).
    pub(crate) fn apply_params(&mut self) {
        let p = self.runtime_params();
        self.heating.set_params(p);
    }

    /// Adopt new heating parameters (refit, rollback): the owner's comfort targets are applied,
    /// the set is persisted as `params/current.json` (and as `extra` when given) and applied.
    pub(crate) fn adopt_params(&mut self, mut p: HeatingParams, extra: Option<PathBuf>) {
        p.fill_missing_rooms(&self.heating.layout);
        p.enforce_safety();
        self.settings.apply(&mut p);
        if let Some(path) = extra {
            save(&path, &p);
        }
        save(&data(&self.sh, "params/current.json"), &p);
        self.params = p;
        self.apply_params();
    }

    /// Save the controller state atomically (runtime state folder).
    pub fn persist(&mut self) {
        self.p.heating = Some(self.heating.st.clone());
        self.p.cooling = Some(self.cooling.st.clone());
        self.p.outdoor = self.outdoor_hist.iter().copied().collect();
        save(&self.sh.state_path(STATE_FILE), &self.p);
        self.p.heating = None;
        self.p.cooling = None;
        self.last_persist = self.sh.clock.now();
    }

    /// The settings as written to disk: in observation mode the kill switch and its migration
    /// flag keep their production values.
    fn settings_for_disk(&self) -> Settings {
        let mut s = self.settings.clone();
        if self.sh.dry_run {
            (s.kill_switch, s.kill_switch_migrated) = self.live_switch;
        }
        s
    }

    /// Save the settings and apply them to the policies and the live gates.
    pub fn save_settings(&mut self) {
        save(&data(&self.sh, "settings.json"), &self.settings_for_disk());
        *crate::app::write(&self.sh.settings) = self.settings.clone();
        self.sh.kill_switch.store(self.settings.kill_switch, std::sync::atomic::Ordering::SeqCst);
        self.cooling.p = cooling_params(&self.cool_site.policy, &self.settings);
        self.settings.apply(&mut self.params);
        save(&data(&self.sh, "params/current.json"), &self.params);
        self.apply_params();
        self.dirty = true;
    }

    fn on_ha(&mut self, ev: HaEvent) {
        let now = self.sh.now();
        match ev {
            HaEvent::Connected(states) => {
                crate::app::write(&self.sh.store).load_snapshot(&states);
                self.connected_at = now.floor() as i64;
                if !self.connected_once {
                    self.connected_once = true;
                    self.migrate_kill_switch();
                    self.migrate_yaml_helpers();
                    self.maybe_seed();
                }
                self.sh.push_log("system", None, "Home Assistant 연결됨".into(), Some(true));
                self.dirty = true;
            }
            HaEvent::Disconnected => {
                self.dirty = true;
            }
            HaEvent::Other(et, ctx) => match et.as_str() {
                "automation_triggered" | "script_started" => crate::app::write(&self.sh.store).note_automation(&ctx, now),
                "homeassistant_started" => {
                    self.connected_at = now.floor() as i64;
                    self.dirty = true;
                }
                _ => {}
            },
            HaEvent::StateChanged(data) => {
                let r = crate::app::write(&self.sh.store).apply_event(&data);
                if let Some((id, old, new)) = r {
                    self.on_state(&id, old.as_ref(), new.as_ref(), now);
                    self.dirty = true;
                }
            }
        }
    }

    fn on_state(&mut self, id: &str, old: Option<&Ent>, new: Option<&Ent>, now: f64) {
        let cfg = self.sh.cfg.clone();
        for (r, rc) in cfg.rooms.iter().enumerate() {
            if rc.heater == id {
                self.on_heater(r, id, old, new, now);
            }
            if rc.aircon.as_deref() == Some(id) {
                self.on_aircon(r, id, old, new, now);
            }
            if let Some(n) = new
                && rc.activity.iter().any(|a| a.entity == id && a.wake)
                && n.state == "on"
                && old.is_none_or(|o| o.state != "on")
                && !crate::app::read(&self.sh.store).is_automation(&n.ctx)
                && let Some(t) = self.tracks.get_mut(r)
            {
                t.last_wake_on = Some(n.last_changed as i64);
            }
        }
    }

    /// A heater changed setpoint, away preset or power: remember who did it.
    fn on_heater(&mut self, r: usize, id: &str, old: Option<&Ent>, new: Option<&Ent>, now: f64) {
        let (Some(o), Some(n)) = (old, new) else { return };
        let changed = o.num("temperature") != n.num("temperature") || o.str_attr("preset_mode") != n.str_attr("preset_mode") || o.state != n.state;
        if changed && o.available() && n.available() {
            let org = crate::app::write(&self.sh.store).classify(id, n, now);
            if let Some(slot) = self.origins.get_mut(r) {
                *slot = Some(merge(*slot, org));
            }
        }
    }

    /// An aircon changed: who switched it on, and who changed setpoint or mode.
    fn on_aircon(&mut self, r: usize, id: &str, old: Option<&Ent>, new: Option<&Ent>, now: f64) {
        let Some(n) = new else { return };
        let relevant = old.is_none_or(|o| {
            o.state != n.state
                || o.num("temperature") != n.num("temperature")
                || o.str_attr("preset_mode") != n.str_attr("preset_mode")
                || o.str_attr("fan_mode") != n.str_attr("fan_mode")
        });
        if !relevant {
            return;
        }
        let org = crate::app::write(&self.sh.store).classify(id, n, now);
        let was_on = old.is_some_and(|o| o.available() && o.state != "off");
        let is_on = n.available() && n.state != "off";
        if let (Some(by_person), Some(since)) = (self.aircon_by_person.get_mut(r), self.aircon_on_since.get_mut(r)) {
            if is_on && !was_on {
                *by_person = org == Origin::Human;
                *since = Some(n.last_changed as i64);
            } else if !is_on {
                *by_person = false;
                *since = None;
            }
        }
        if old.is_some_and(|o| o.num("temperature") != n.num("temperature") || o.state != n.state)
            && let Some(slot) = self.cool_origins.get_mut(r)
        {
            *slot = Some(merge(*slot, org));
        }
    }

    /// Import the legacy YAML package's per-room helpers. Observation mode imports them into
    /// memory at every start (a faithful comparison) and never persists them; the first live
    /// start imports the then-current values, persists them and marks them migrated.
    fn migrate_yaml_helpers(&mut self) {
        if !self.sh.svc.migrate_yaml_helpers || self.p.yaml_migrated {
            return;
        }
        let n = self.import_yaml_helpers();
        if self.sh.dry_run {
            self.sh.push_log("system", None, format!("관찰 모드: 기존 YAML 패키지 상태를 메모리로만 가져옴 (선호 점수 {n}개 방)"), Some(true));
            return;
        }
        self.p.yaml_migrated = true;
        self.sh.push_log("system", None, format!("기존 YAML 패키지 상태 가져옴 (선호 점수 {n}개 방, 수동 유지, 최근 명령 시각)"), Some(true));
        self.persist();
    }

    /// Copy preference scores, holds and recent command times from the YAML helpers; returns
    /// the number of rooms with a preference score.
    fn import_yaml_helpers(&mut self) -> usize {
        use crate::settings::{YAML_HOLD_UNTIL, YAML_LAST_CMD, YAML_LAST_CMD_VALUE, YAML_PREF_SCORE};
        let now = self.sh.clock.now();
        let cfg = self.sh.cfg.clone();
        let mut n = 0;
        for (rc, st) in cfg.rooms.iter().zip(self.heating.st.rooms.iter_mut()) {
            let get = |pat: &str| crate::app::read(&self.sh.store).get(&pat.replace("{room}", &rc.id)).filter(|e| e.available()).map(|e| e.state.clone());
            if let Some(v) = get(YAML_PREF_SCORE).and_then(|s| s.parse::<f64>().ok()) {
                st.pref_score = v.clamp(-6.0, 6.0);
                n += 1;
            }
            if let Some(t) = get(YAML_HOLD_UNTIL).and_then(|s| ha_thermal_core::time::parse_kst(&s))
                && t > now
            {
                st.hold_until = t;
            }
            if let Some(t) = get(YAML_LAST_CMD).and_then(|s| ha_thermal_core::time::parse_kst(&s))
                && t <= now
                && now - t < YAML_LAST_CMD_MAX_AGE_S
            {
                st.last_cmd_ts = t;
                if let Some(v) = get(YAML_LAST_CMD_VALUE).and_then(|s| s.parse::<f64>().ok()) {
                    st.last_cmd_val = v.round() as i32;
                }
                crate::app::lock(&self.sh.ledger).last_device.insert(rc.heater.clone(), t);
            }
        }
        n
    }

    /// Adopt the legacy kill switch state on the first live start (observation mode keeps its
    /// own switch and leaves the migration for the live start).
    fn migrate_kill_switch(&mut self) {
        if self.sh.dry_run || self.settings.kill_switch_migrated {
            return;
        }
        let Some(e) = self.sh.svc.migrate_kill_switch_from.clone() else { return };
        let v = crate::app::read(&self.sh.store).get(&e).map(|x| x.state.clone());
        if let Some(s) = v.filter(|s| s == "on" || s == "off") {
            self.settings.kill_switch = s == "on";
            self.settings.kill_switch_migrated = true;
            self.sh.push_log("system", None, format!("킬스위치 상태를 {e} 에서 가져옴: {s}"), Some(true));
            self.save_settings();
        }
    }

    /// Start the first-start seeding unless it succeeded, or an attempt started within
    /// [`SEED_RETRY_S`] (a crash during seeding must not become a restart loop).
    fn maybe_seed(&mut self) {
        let now = self.sh.clock.now();
        if self.p.seeded || self.p.seed_attempt.is_some_and(|t| now - t < SEED_RETRY_S) {
            return;
        }
        self.p.seed_attempt = Some(now);
        self.persist();
        self.start_seed();
    }

    /// Main loop: Home Assistant events, control messages, minute ticks and debounced re-evaluation.
    pub async fn run(mut self, mut ha_rx: mpsc::Receiver<HaEvent>, mut ctl_rx: mpsc::Receiver<ControlMsg>) {
        let clock = self.sh.clock.clone();
        let mut next_tick = minute_tick_after(clock.now_f());
        loop {
            let until_tick = next_tick - clock.now_f();
            let wait = if self.dirty { DIRTY_DEBOUNCE_S.min(until_tick) } else { until_tick };
            tokio::select! {
                ev = ha_rx.recv() => match ev {
                    Some(ev) => self.on_ha(ev),
                    None => break,
                },
                m = ctl_rx.recv() => match m {
                    Some(m) => {
                        self.on_msg(m);
                        if self.stopping {
                            break;
                        }
                    }
                    None => break,
                },
                _ = clock.sleep(wait.clamp(0.0, MAX_WAIT_S)) => {
                    let now = clock.now_f();
                    if now >= next_tick || next_tick - now > MAX_WAIT_S {
                        next_tick = minute_tick_after(now);
                    }
                    self.dirty = false;
                    self.step();
                }
            }
        }
        tracing::error!("controller loop stopped");
    }

    /// Answer a control message with the current state JSON (or the error).
    pub fn reply(&self, tx: Option<crate::app::Reply>, r: Result<Value, String>) {
        if let Some(tx) = tx {
            let _ = tx.send(r.map(|_| crate::app::read(&self.sh.snap).state.clone()));
        }
    }
}

/// The evaluation tick after `now`: half a second past the next full minute.
fn minute_tick_after(now: f64) -> f64 {
    (now / 60.0).floor() * 60.0 + 60.5
}

/// Combine two origins of changes within one step (human beats automation beats ours).
pub fn merge(a: Option<Origin>, b: Origin) -> Origin {
    let rank = |o: Origin| match o {
        Origin::Human => 3,
        Origin::Automation => 2,
        Origin::Unknown => 1,
        Origin::Ours => 0,
    };
    match a {
        Some(x) if rank(x) >= rank(b) => x,
        _ => b,
    }
}

/// The validated cooling parameters with the owner's settings applied.
pub fn cooling_params(base: &CoolingParams, s: &Settings) -> CoolingParams {
    CoolingParams {
        sleep_early_offset: s.cooling.sleep_offset_early,
        sleep_deep_offset: s.cooling.sleep_offset_deep,
        precool: s.cooling.precool,
        off_after_empty_min: s.cooling.off_after_empty_min,
        ..base.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: nested state types without container defaults made a state.json written by
    /// an older version unreadable (and the whole state was lost).
    #[test]
    fn state_files_with_missing_fields_still_load() {
        let old = serde_json::json!({
            "heating": {"rooms": [{"hold_until": 5, "sleep": {}}], "house_empty": true},
            "cooling": {"rooms": [{"person_sp": 25.0}]},
            "trackers": [{"state": "home"}],
            "arrivals": [{}],
            "last_sent": {"climate.a": 7},
        });
        let p: Persisted = serde_json::from_value(old).unwrap();
        let heating = p.heating.unwrap();
        assert_eq!(heating.rooms[0].hold_until, 5);
        assert!(heating.house_empty);
        assert_eq!(p.cooling.unwrap().rooms[0].person_sp, Some(25.0));
        assert_eq!(p.legacy_last_sent.get("climate.a"), Some(&7), "pre-ledger budgets migrate");
        assert!(!serde_json::to_string(&Persisted::default()).unwrap().contains("last_sent"), "never written back");
    }

    #[test]
    fn minute_ticks_follow_the_clock() {
        assert_eq!(minute_tick_after(120.0), 180.5);
        assert_eq!(minute_tick_after(179.9), 180.5);
    }
}
