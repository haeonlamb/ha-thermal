//! Floor-heating controller (one policy for simulation and production).
//!
//! Rules (each one was evaluated in closed-loop simulation, see the README):
//! * per room a target from occupancy (unknown / away / absent / asleep / active / idle), sleep
//!   stage (early / deep / prewake), outdoor compensation and a bounded preference nudge;
//! * one 1 C step toward the target per controller period, only if the target has been stable
//!   for `target_dwell_min`, >= 30 min since the last command to the room, no manual hold, not in
//!   quiet hours, no raise when it is mild outside, and the lazy rule (reading <= max(sp,new)+m);
//! * manual changes (context: a human or another automation) put the room on hold until the next
//!   day-block boundary (<= `hold_hours`), a person-set wall-pad away for 6 h, and nudge the
//!   preference score; switching a heater on counts as a manual change at the person's setpoint;
//!   nothing is ever fought;
//! * whole-house away (optional, only with trusted presence and mild weather) uses the away preset
//!   on the rooms we changed and restores only those;
//! * sleep times are learned (robust rolling quantiles) or, in the legacy mode used to reproduce
//!   the original simulation study, from the window detections themselves.
//!
//! Option flags marked "legacy" exist so that the original study (`policy_ha.rs`) is reproduced
//! bit-for-bit by this module; the production defaults are documented on `HeatingParams`.
//! Safety-relevant parameters are raised to the floors of [`crate::safety`] by
//! [`HeatingParams::enforce_safety`] on every production path ([`HeatingParams::generic`],
//! [`HeatingParams::with_production_options`], [`HeatingPolicy::set_params`]).

use super::learn::{self, SleepLearnCfg, SleepRecord};
use super::{Delivery, Intent, IntentKind, Observation, Origin, Presence};
use crate::safety;
use crate::stats;
use crate::time;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Per-room controller parameters (targets in °C on the heater-thermostat scale).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HaRoom {
    /// Target while someone is active in the room (°C).
    #[serde(rename = "A")]
    pub awake: f64,
    /// Target while the room is occupied but idle, by day (°C).
    #[serde(rename = "I")]
    pub idle: f64,
    /// Target in deep sleep, and for unused rooms at night (°C).
    #[serde(rename = "D")]
    pub deep: f64,
    /// preheat lead per +1 C (min)
    #[serde(rename = "L")]
    pub lead: f64,
    /// The room is a sleeping room (sleep stages and the learner apply).
    pub sleep: bool,
    /// the sleep window may open this many hours before the bed estimate
    pub early_h: f64,
    /// evening bonus (+C, 18-24 h) while active
    pub eve_bonus: f64,
    /// the evening bonus additionally needs activity right now (e.g. a PC)
    #[serde(default)]
    pub eve_bonus_needs_activity: bool,
    /// fallback bed / wake (decimal hours) when nothing is learned
    pub bed_default: f64,
    /// Fallback wake time (decimal hours) when nothing is learned.
    pub wake_default: f64,
}

/// How "asleep" is decided inside the sleep window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SleepDetect {
    /// in window AND present AND all room activity off >= q_need
    Activity,
    /// in window AND present AND after the bed estimate (clock only)
    Window,
    /// activity, but after bed + `hybrid_after_min` a lit room counts as asleep unless a PC is on
    Hybrid,
}

/// Which sleep-time learner feeds the sleep window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LearnerKind {
    /// legacy: onset = when the window rule first fires; wake = first human activity 2 h later
    #[default]
    Legacy,
    /// robust inactivity-based learner (`learn.rs`)
    Robust,
}

/// Legacy learner settings and the per-room bed/wake priors (also used by the robust learner).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Learning {
    /// Detections kept per day type (legacy learner).
    pub window_nights: usize,
    /// Quantile of past bed detections used as the bed estimate (legacy learner).
    pub bed_q: f64,
    /// Quantile of past wake detections used as the wake estimate (legacy learner).
    pub wake_q: f64,
    /// Weight of the prior per room id (0 = learned only, 1 = prior only).
    pub prior_weight: BTreeMap<String, f64>,
    /// Prior (bed, wake) decimal hours per room id.
    pub prior: BTreeMap<String, (f64, f64)>,
    /// Separate weekday and weekend estimates.
    pub split_daytype: bool,
    /// Detections needed before the learned value is used.
    pub min_samples: usize,
}

/// All parameters of the heating controller (tuned by the optimiser, edited in the UI).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeatingParams {
    /// Per-room parameters by room id.
    pub rooms: BTreeMap<String, HaRoom>,
    /// Maximum hold after a manual change (hours; shortened to the next day-block boundary).
    pub hold_hours: f64,
    /// Outdoor temperature (°C) at or below which active rooms get +1 °C.
    pub comp_out_cold: f64,
    /// compensation wind threshold (applies when outdoor <= 0)
    pub comp_wind_kmh: f64,
    /// Early-sleep target relative to the awake target (°C).
    pub sleep_early_offset: f64,
    /// Pre-wake target relative to the awake target (°C).
    pub prewake_offset: f64,
    /// Extra preheat lead when it is cold outside (minutes).
    pub lead_cold_extra_min: f64,
    /// Outdoor temperature (°C) below which the extra lead applies.
    pub lead_cold_below: f64,
    /// A room counts as active for this long after its last activity (minutes).
    pub active_window_min: f64,
    /// Quiet time needed for activity-based sleep early in the window (minutes).
    pub q_need_early: f64,
    /// Quiet time needed later in the window (minutes).
    pub q_need_late: f64,
    /// Hours after the bed estimate from which `q_need_late` applies.
    pub late_after_h: f64,
    /// Length of the early sleep stage before deep sleep (minutes).
    pub early_stage_min: f64,
    /// Quiet hours start (decimal KST hours): no commands. Production: always
    /// [`safety::QUIET_FROM_H`]; other values exist only in legacy parameter files.
    pub quiet_from: f64,
    /// Quiet hours end (decimal KST hours, exclusive); production: [`safety::QUIET_TO_H`].
    pub quiet_to: f64,
    /// Controller period (minutes); commands only on period boundaries.
    pub period_min: usize,
    /// Everybody must be away this long before the house counts as empty (minutes).
    pub empty_debounce_min: usize,
    /// Lowest target ever produced (°C).
    pub cap_lo: f64,
    /// Highest target ever produced (°C).
    pub cap_hi: f64,
    /// Lazy rule: change only if the reading <= max(old, new) + margin (°C).
    pub lazy_margin: f64,
    /// Sleep detection rule (see [`SleepDetect`]).
    pub sleep_detect: SleepDetect,
    /// Hybrid detection: minutes after the bed estimate from which a lit room counts as asleep.
    pub hybrid_after_min: f64,
    /// Sleep-time learning settings and priors; None = fixed defaults.
    pub learning: Option<Learning>,
    /// Avoid a lowering that would fall into the quiet hours and a re-raise right after them.
    pub fix_quiet_deep: bool,
    /// Keep the awake setpoint for the first minutes of detected sleep (misdetection guard; 0 = off).
    pub onset_hold_min: f64,
    /// Away entry/exit share the per-room 30-minute command budget with the controller.
    #[serde(default)]
    pub share_rate_limit: bool,
    /// Whole-house away only when the outdoor temperature is at least this (°C); None = always
    /// (legacy). Production floor: [`safety::AWAY_MIN_OUTDOOR_C`].
    #[serde(default)]
    pub away_min_outdoor: Option<f64>,
    /// A new target must be stable this long before it is acted on (minutes). Legacy default 0;
    /// production floor: [`safety::MIN_TARGET_DWELL_MIN`].
    #[serde(default)]
    pub target_dwell_min: f64,
    /// The away exit waits at least this long after the away entry (minutes). Legacy default 0;
    /// production floor: [`safety::AWAY_EXIT_SETTLE_MIN`].
    #[serde(default)]
    pub away_exit_settle_min: f64,
    // ---- generalisation / production options (defaults = legacy behaviour) ----
    /// command order (room ids); empty = config order
    #[serde(default)]
    pub order: Vec<String>,
    /// persons whose trust is required for any room to act (legacy single-person trust gate)
    #[serde(default)]
    pub global_trust_persons: Vec<String>,
    /// ignore automation-caused activity for quiet time / activity (production: true)
    #[serde(default)]
    pub ignore_automation_activity: bool,
    /// Which sleep learner is used (see [`LearnerKind`]).
    #[serde(default)]
    pub learner: LearnerKind,
    /// Settings of the robust sleep learner (None = legacy learner only).
    #[serde(default)]
    pub sleep_learn: Option<SleepLearnCfg>,
    /// away entry/exit also respect quiet hours (production: true)
    #[serde(default)]
    pub quiet_hours_apply_to_away: bool,
    /// house_sleep_mode clock (night setback for unused rooms)
    #[serde(default = "d_night")]
    pub night_hours: (f64, f64),
    /// manual-hold block boundaries (decimal hours, the last one > 24)
    #[serde(default = "d_bounds")]
    pub hold_boundaries: Vec<f64>,
    /// windows in which manual changes are not counted as preference (arrival/bedtime bustle)
    #[serde(default = "d_unsettled")]
    pub pref_unsettled: Vec<(f64, f64)>,
    /// manual changes count as preference only if presence was stable this long (min, 0 = off)
    #[serde(default)]
    pub pref_presence_settled_min: f64,
    /// extra hold after a person-set wall-pad away (h)
    #[serde(default = "d_away_hold")]
    pub manual_away_hold_h: f64,
    /// changes by other automations count as manual (hold) - false in dry-run comparisons
    #[serde(default = "d_true")]
    pub automation_changes_hold: bool,
}

fn d_night() -> (f64, f64) {
    (23.0, 7.0)
}
fn d_bounds() -> Vec<f64> {
    vec![6.0, 9.0, 18.0, 23.0, 30.0]
}
fn d_unsettled() -> Vec<(f64, f64)> {
    vec![(8.5, 10.25), (21.25, 22.75)]
}
fn d_away_hold() -> f64 {
    6.0
}
fn d_true() -> bool {
    true
}

/// Backwards-compatible name used by the simulator and optimiser.
pub type HaParams = HeatingParams;

impl HeatingParams {
    /// Generic defaults for a room list (no household tuning): evidence-based targets, 1 C sleep
    /// setback, window sleep detection, robust learner, production safety options.
    pub fn generic(rooms: &[(String, bool)]) -> HeatingParams {
        let m = rooms.iter().map(|(id, sleep)| (id.clone(), HaRoom::generic(*sleep))).collect();
        HeatingParams {
            rooms: m,
            hold_hours: 2.0,
            comp_out_cold: -14.0,
            comp_wind_kmh: 45.0,
            sleep_early_offset: -1.0,
            prewake_offset: -1.0,
            lead_cold_extra_min: 25.0,
            lead_cold_below: 2.0,
            active_window_min: 45.0,
            q_need_early: 10.0,
            q_need_late: 5.0,
            late_after_h: 1.5,
            early_stage_min: 120.0,
            quiet_from: safety::QUIET_FROM_H,
            quiet_to: safety::QUIET_TO_H,
            period_min: 10,
            empty_debounce_min: 15,
            cap_lo: 18.0,
            cap_hi: 23.0,
            lazy_margin: 1.0,
            sleep_detect: SleepDetect::Window,
            hybrid_after_min: 60.0,
            learning: Some(Learning {
                window_nights: 7,
                bed_q: 0.5,
                wake_q: 0.2,
                prior_weight: BTreeMap::new(),
                prior: BTreeMap::new(),
                split_daytype: true,
                min_samples: 3,
            }),
            fix_quiet_deep: true,
            onset_hold_min: 0.0,
            share_rate_limit: true,
            away_min_outdoor: Some(safety::AWAY_MIN_OUTDOOR_C),
            target_dwell_min: safety::MIN_TARGET_DWELL_MIN,
            away_exit_settle_min: safety::AWAY_EXIT_SETTLE_MIN,
            order: vec![],
            global_trust_persons: vec![],
            ignore_automation_activity: true,
            learner: LearnerKind::Robust,
            sleep_learn: Some(SleepLearnCfg::default()),
            quiet_hours_apply_to_away: true,
            night_hours: d_night(),
            hold_boundaries: d_bounds(),
            pref_unsettled: d_unsettled(),
            pref_presence_settled_min: 30.0,
            manual_away_hold_h: 6.0,
            automation_changes_hold: true,
        }
    }

    /// Switch a (tuned, legacy-shaped) parameter set to the production options validated in the
    /// HA package: robust learner, human-only activity, quiet hours for away, settled preference,
    /// and the safety floors ([`HeatingParams::enforce_safety`]).
    pub fn with_production_options(mut self) -> HeatingParams {
        self.ignore_automation_activity = true;
        self.learner = LearnerKind::Robust;
        if self.sleep_learn.is_none() {
            let mut c = SleepLearnCfg::default();
            if let Some(l) = &self.learning {
                c.window = l.window_nights;
                c.onset_q = l.bed_q;
                c.wake_q = l.wake_q;
                c.min_samples = l.min_samples;
            }
            self.sleep_learn = Some(c);
        }
        self.quiet_hours_apply_to_away = true;
        self.pref_presence_settled_min = 30.0;
        self.enforce_safety();
        self
    }

    /// Raise every safety-relevant parameter to its floor in [`crate::safety`]: target dwell,
    /// away only when mild, the away-exit settle time, the fixed quiet hours (also for away), and
    /// away entry/exit sharing the per-room budget. Idempotent.
    pub fn enforce_safety(&mut self) {
        self.target_dwell_min = self.target_dwell_min.max(safety::MIN_TARGET_DWELL_MIN);
        self.away_min_outdoor = Some(self.away_min_outdoor.map_or(safety::AWAY_MIN_OUTDOOR_C, |t| t.max(safety::AWAY_MIN_OUTDOOR_C)));
        self.away_exit_settle_min = self.away_exit_settle_min.max(safety::AWAY_EXIT_SETTLE_MIN);
        self.quiet_from = safety::QUIET_FROM_H;
        self.quiet_to = safety::QUIET_TO_H;
        self.quiet_hours_apply_to_away = true;
        self.share_rate_limit = true;
    }

    /// Add generic parameters for every room of `layout` the set lacks (a refit or rollback
    /// target written before a room was added must not leave a room without parameters).
    pub fn fill_missing_rooms(&mut self, layout: &PolicyLayout) {
        for r in &layout.rooms {
            if !self.rooms.contains_key(&r.id) {
                self.rooms.insert(r.id.clone(), HaRoom::generic(r.sleeper.is_some()));
            }
        }
    }
}

impl HaRoom {
    /// Generic per-room defaults (no household tuning): 20 °C, a 1 °C sleep setback.
    pub fn generic(sleep: bool) -> HaRoom {
        HaRoom { deep: if sleep { 19.0 } else { 20.0 }, sleep, ..GENERIC_ROOM }
    }
}

/// Generic parameters of a room that is not a sleeping room (also the fallback of
/// `HeatingPolicy::room_p` for a room missing from the parameters).
const GENERIC_ROOM: HaRoom = HaRoom {
    awake: 20.0,
    idle: 20.0,
    deep: 20.0,
    lead: 60.0,
    sleep: false,
    early_h: 1.0,
    eve_bonus: 0.0,
    eve_bonus_needs_activity: false,
    bed_default: 23.5,
    wake_default: 7.0,
};

/// Room static info the policy needs (from the site config).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyRoom {
    /// Room id.
    pub id: String,
    /// person indices whose presence makes the room present
    pub occupants: Vec<usize>,
    /// person indices whose presence must be known (else the target is unknown)
    pub trust: Vec<usize>,
    /// How presence is derived for the room.
    pub presence: crate::config::PresenceMode,
    /// The room has a PC activity entity (hybrid sleep detection).
    pub has_pc: bool,
    /// Shared room (its quiet time gates sleep onsets elsewhere).
    pub shared: bool,
    /// Person index of the room's sleeper.
    pub sleeper: Option<usize>,
}

/// Static room/person structure the policy needs, derived from the site config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyLayout {
    /// Rooms in config order.
    pub rooms: Vec<PolicyRoom>,
    /// Person ids in config order.
    pub persons: Vec<String>,
    /// persons taking part in the house-empty decision
    pub house_empty_persons: Vec<usize>,
}

impl PolicyLayout {
    /// Derive the layout from the site configuration.
    pub fn from_config(cfg: &crate::config::Config) -> PolicyLayout {
        let pidx = |p: &String| cfg.person_index(p);
        PolicyLayout {
            rooms: cfg
                .rooms
                .iter()
                .map(|r| PolicyRoom {
                    id: r.id.clone(),
                    occupants: r.occupants.iter().filter_map(pidx).collect(),
                    trust: r.trust().iter().filter_map(pidx).collect(),
                    presence: r.presence,
                    has_pc: r.has_pc(),
                    shared: r.shared,
                    sleeper: r.sleeper.as_ref().and_then(pidx),
                })
                .collect(),
            persons: cfg.persons.iter().map(|p| p.id.clone()).collect(),
            house_empty_persons: cfg.persons.iter().enumerate().filter(|(_, p)| p.counts_for_house_empty).map(|(i, _)| i).collect(),
        }
    }
}

/// Occupancy class of a room (drives the base target).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Occ {
    /// Presence signals uncertain: no target, no command.
    Unknown,
    /// Whole house empty: away preset target.
    Away,
    /// The room's people are away: idle / night target.
    Absent,
    /// The sleeper is asleep (stage early / deep / prewake).
    Asleep,
    /// Someone is using the room.
    Active,
    /// Occupied but no recent activity.
    Idle,
}

impl Occ {
    /// Lower-case name used in the API and MQTT attributes.
    pub fn as_str(&self) -> &'static str {
        match self {
            Occ::Unknown => "unknown",
            Occ::Away => "away",
            Occ::Absent => "absent",
            Occ::Asleep => "asleep",
            Occ::Active => "active",
            Occ::Idle => "idle",
        }
    }
}

/// Why the controller did or did not act on a room (for the UI / MQTT `status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// setpoint equals the target
    Applied,
    /// a command was issued this step
    Commanded,
    /// lazy rule: the room is warmer than both setpoints, changing it would not matter
    RoomWarm,
    /// A manual change is being respected (hold).
    ManualHold,
    /// wall-pad away preset (manual or ours)
    Away,
    /// waiting for the dwell / 30-min budget / next controller period
    Waiting,
    /// Night quiet hours: no commands.
    QuietHours,
    /// raise blocked because it is mild outside or the outdoor temperature is unknown
    MildOutside,
    /// signals uncertain (presence unknown) -> do nothing
    Uncertain,
    /// heater unavailable / off / no reading
    Unavailable,
    /// The room aircon is running (mutual exclusion).
    AirconOn,
    /// kill switch, room switch or season
    Disabled,
}

/// The controller's view of one room after a step.
#[derive(Debug, Clone, Serialize)]
pub struct RoomTarget {
    /// Target (°C); None = uncertain, nothing will be done.
    pub target: Option<f64>,
    /// Occupancy class.
    pub occ: Occ,
    /// Sleep stage: awake / early / deep / prewake.
    pub stage: &'static str,
    /// Base target before compensation and nudge (°C).
    pub base: f64,
    /// Outdoor compensation (°C).
    pub comp: f64,
    /// Preference nudge (°C).
    pub nudge: f64,
    /// Why the controller did or did not act (see [`Status`]).
    pub status: Status,
    /// End of a manual hold (unix seconds), if any.
    pub hold_until: Option<i64>,
    /// Bed estimate (anchored decimal hours), sleeping rooms only.
    pub bed_est: Option<f64>,
    /// Wake estimate (decimal hours), sleeping rooms only.
    pub wake_est: Option<f64>,
    /// Preheat lead before the wake estimate (minutes).
    pub lead_min: f64,
    /// Minutes since the room's activity was last on (999 = never seen).
    pub quiet_min: f64,
    /// The room's people are present (per its presence mode).
    pub present: bool,
}

/// Per-room runtime state (persisted).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RoomState {
    /// Time of the last command decided for the room (unix seconds).
    pub last_cmd_ts: i64,
    /// Setpoint of that command (°C).
    pub last_cmd_val: i32,
    /// Manual-hold end (unix seconds).
    pub hold_until: i64,
    /// Time of the last manual change (unix seconds).
    pub last_manual: i64,
    /// Preference score from manual raises (+1) and lowers (-1), clamped to ±6, decays 0.25/day.
    pub pref_score: f64,
    /// Setpoint seen at the previous step (manual-change detection).
    pub last_seen_sp: Option<i32>,
    /// The heater was seen switched off (its next switch-on is a manual change).
    pub seen_off: bool,
    /// Last time activity was on (unix seconds).
    pub last_act_on: Option<i64>,
    // legacy learner
    /// Legacy learner: (weekend, anchored bed hour) detections.
    pub det_bed: Vec<(bool, f64)>,
    /// Legacy learner: (weekend, wake hour) detections.
    pub det_wake: Vec<(bool, f64)>,
    /// Legacy learner: tonight's onset (anchored hours).
    pub night_onset: Option<f64>,
    /// Legacy learner: when tonight's onset was detected (unix seconds).
    pub night_onset_ts: Option<i64>,
    /// Legacy learner: this morning's wake (decimal hours).
    pub night_wake: Option<f64>,
    /// The room was asleep at the previous step.
    pub was_asleep: bool,
    /// Since when the room is asleep (unix seconds).
    pub asleep_since: Option<i64>,
    // robust learner
    /// Robust learner record.
    #[serde(default)]
    pub sleep: SleepRecord,
    // dwell filter
    /// Current target (dwell filter).
    pub tgt_val: Option<f64>,
    /// Since when the current target holds (unix seconds).
    pub tgt_since: i64,
}

/// Serializable runtime state (persisted by the service across restarts).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PolicyState {
    /// Per-room state in config order.
    pub rooms: Vec<RoomState>,
    /// Since when everybody is away (unix seconds), before the debounce completes.
    pub empty_since: Option<i64>,
    /// The house counts as empty (debounced).
    pub house_empty: bool,
    /// Rooms the controller itself put into away (only these are restored).
    pub away_rooms: Vec<usize>,
    /// Time of the last away entry/exit (unix seconds).
    pub last_away_cmd: i64,
    /// House empty ended at this time (unix seconds); away exit follows after 60 s.
    pub pending_exit: Option<i64>,
    /// An away exit the queue refused is to be retried (while somebody is home).
    pub exit_retry: bool,
    /// Minute (unix minutes) of the last controller run.
    pub last_controller_minute: Option<i64>,
    /// minute of the previous evaluation (detects a skipped controller minute)
    #[serde(default)]
    pub last_step_minute: Option<i64>,
    /// KST day index of the last preference decay.
    pub last_decay_day: Option<i64>,
    /// KST day index of the last legacy-learner night close (13:00).
    pub last_close_day: Option<i64>,
    /// Last time anybody's presence changed (unix seconds).
    pub presence_changed_ts: i64,
    /// Presence at the previous step.
    pub last_presence: Vec<Presence>,
    /// Room-minutes without a target (diagnostics).
    #[serde(default)]
    pub targets_unknown_min: usize,
}

/// A policy log line (drained by the service into the decision log).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogLine {
    /// Time (unix seconds).
    pub ts: i64,
    /// Room index, if room specific.
    pub room: Option<usize>,
    /// Kind: manual / learn / verify / away.
    pub kind: String,
    /// Message (English, translated by the service).
    pub msg: String,
}

/// The heating controller.
#[derive(Clone)]
pub struct HeatingPolicy {
    /// Parameters.
    pub p: HeatingParams,
    /// Static room/person structure.
    pub layout: PolicyLayout,
    /// Runtime state (persisted by the service).
    pub st: PolicyState,
    order: Vec<usize>,
    shared_room: Option<usize>,
    /// Log lines since the last drain.
    pub log: Vec<LogLine>,
    /// cap of the in-memory log (the service drains it)
    pub log_cap: usize,
}

const NEG: i64 = i64::MIN / 4;

fn hour_of(ts: i64) -> f64 {
    time::kst_hour(ts)
}

/// Who made a change, as written in the policy log (translated by the service).
fn who(origin: Origin) -> &'static str {
    match origin {
        Origin::Automation => "automation",
        Origin::Human => "human",
        Origin::Ours | Origin::Unknown => "manual",
    }
}

/// a_now = hm if hm >= 12 else hm + 24 (afternoon-anchored hours 12..36)
fn anchored(h: f64) -> f64 {
    if h >= 12.0 { h } else { h + 24.0 }
}

impl HeatingPolicy {
    /// A fresh controller (no holds, nothing learned yet). Rooms missing from `p` get generic
    /// parameters; the safety floors are not applied here (the legacy-study replica needs the
    /// parameters as given) - production callers use `set_params` or enforce them beforehand.
    pub fn new(mut p: HeatingParams, layout: PolicyLayout) -> Self {
        p.fill_missing_rooms(&layout);
        let nr = layout.rooms.len();
        let st = PolicyState {
            rooms: vec![RoomState { last_cmd_ts: NEG, hold_until: NEG, last_manual: NEG, ..Default::default() }; nr],
            last_away_cmd: NEG,
            ..Default::default()
        };
        let order: Vec<usize> =
            if p.order.is_empty() { (0..nr).collect() } else { p.order.iter().filter_map(|id| layout.rooms.iter().position(|r| &r.id == id)).collect() };
        let shared_room = layout.rooms.iter().position(|r| r.shared);
        HeatingPolicy { p, layout, st, order, shared_room, log: vec![], log_cap: 2000 }
    }

    /// Replace the parameters at runtime (settings change, accepted refit, rollback). Rooms the
    /// set lacks get generic parameters and the safety floors are enforced, so no refit or
    /// rollback target can weaken a safety rule or leave a room without parameters.
    pub fn set_params(&mut self, mut p: HeatingParams) {
        p.fill_missing_rooms(&self.layout);
        p.enforce_safety();
        let nr = self.layout.rooms.len();
        self.order =
            if p.order.is_empty() { (0..nr).collect() } else { p.order.iter().filter_map(|id| self.layout.rooms.iter().position(|r| &r.id == id)).collect() };
        self.p = p;
    }

    fn push_log(&mut self, ts: i64, room: Option<usize>, kind: &str, msg: String) {
        self.log.push(LogLine { ts, room, kind: kind.into(), msg });
        if self.log.len() > self.log_cap {
            let k = self.log.len() - self.log_cap;
            self.log.drain(0..k);
        }
    }

    /// Seed the learners with reconstructed nights: (room index, bed ts, wake ts, weekend night).
    pub fn seed_nights(&mut self, nights: &[(usize, i64, i64, bool)]) {
        let robust: Vec<(usize, f64, f64, bool)> = nights.iter().map(|&(r, b, w, we)| (r, anchored(hour_of(b)), hour_of(w), we)).collect();
        for &(r, b, w, we) in nights {
            let bed_h = anchored(hour_of(b));
            let wake_h = hour_of(w);
            self.st.rooms[r].det_bed.push((we, bed_h));
            self.st.rooms[r].det_wake.push((we, wake_h));
        }
        if let Some(c) = self.p.sleep_learn.clone() {
            for r in 0..self.st.rooms.len() {
                let v: Vec<(f64, f64, bool)> = robust.iter().filter(|x| x.0 == r).map(|x| (x.1, x.2, x.3)).collect();
                if !v.is_empty() {
                    self.st.rooms[r].sleep.seed(&c, &v);
                }
            }
        }
    }

    fn room_p(&self, r: usize) -> &HaRoom {
        self.layout.rooms.get(r).and_then(|lr| self.p.rooms.get(&lr.id)).unwrap_or(&GENERIC_ROOM)
    }

    /// (bed_a, wake_a): bed in 12..36, wake in 24..36 (anchored).
    pub fn bed_wake(&self, r: usize, weekend: bool) -> (f64, f64) {
        let rp = self.room_p(r);
        let id = &self.layout.rooms[r].id;
        let mut bed = anchored(rp.bed_default);
        let mut wake = rp.wake_default;
        let prior = self.p.learning.as_ref().and_then(|l| l.prior.get(id).copied());
        let w = self.p.learning.as_ref().and_then(|l| l.prior_weight.get(id).copied()).unwrap_or(0.0);
        match (self.p.learner, self.p.sleep_learn.as_ref()) {
            (LearnerKind::Robust, Some(c)) => {
                let (pb, pw) = prior.unwrap_or((rp.bed_default, rp.wake_default));
                let s = &self.st.rooms[r].sleep;
                bed = s.estimate(c, weekend, true, anchored(pb), w).value;
                wake = s.estimate(c, weekend, false, pw, w).value;
            }
            _ => {
                if let Some(l) = &self.p.learning {
                    let s = &self.st.rooms[r];
                    let pick = |v: &[(bool, f64)]| -> Vec<f64> {
                        let mut sel: Vec<f64> =
                            if l.split_daytype { v.iter().filter(|x| x.0 == weekend).map(|x| x.1).collect() } else { v.iter().map(|x| x.1).collect() };
                        if sel.len() < l.min_samples {
                            sel = v.iter().map(|x| x.1).collect();
                        }
                        let k = sel.len().saturating_sub(l.window_nights);
                        sel[k..].to_vec()
                    };
                    let bs = pick(&s.det_bed);
                    let ws = pick(&s.det_wake);
                    if bs.len() >= l.min_samples {
                        let est = stats::quantile(&bs, l.bed_q);
                        bed = match prior {
                            Some((pb, _)) => (1.0 - w) * est + w * anchored(pb),
                            None => est,
                        };
                    } else if let Some((pb, _)) = prior {
                        bed = anchored(pb);
                    }
                    if ws.len() >= l.min_samples {
                        let est = stats::quantile(&ws, l.wake_q);
                        wake = match prior {
                            Some((_, pw)) => (1.0 - w) * est + w * pw,
                            None => est,
                        };
                    } else if let Some((_, pw)) = prior {
                        wake = pw;
                    }
                }
            }
        }
        let bed_a = bed % 48.0;
        let wake_a = (if wake < 12.0 { wake } else { wake - 24.0 }) + 24.0;
        (bed_a, wake_a)
    }

    fn quiet_min(&mut self, o: &Observation, r: usize) -> f64 {
        let a = &o.rooms[r].activity;
        let (on, ext) = if self.p.ignore_automation_activity { (a.on_human, a.last_on_human) } else { (a.on_any, a.last_on_any) };
        let s = &mut self.st.rooms[r];
        if on {
            s.last_act_on = Some(o.ts);
        } else if let Some(e) = ext {
            s.last_act_on = Some(s.last_act_on.map_or(e, |x| x.max(e)));
        }
        match (on, s.last_act_on) {
            (true, _) => 0.0,
            (false, Some(l)) => ((o.ts - l) as f64 / 60.0).max(0.0),
            (false, None) => 999.0,
        }
    }

    /// Target of one room (template sensor equivalent). Mutates learner bookkeeping.
    fn target(&mut self, o: &Observation, r: usize, quiet_min: f64) -> RoomTarget {
        let lr = self.layout.rooms[r].clone();
        let rp = self.room_p(r).clone();
        let pres = |i: usize| o.persons.get(i).copied().unwrap_or_default();
        let room_bad = lr.trust.iter().any(|&i| pres(i).state == Presence::Unknown);
        let global_ok = self
            .p
            .global_trust_persons
            .iter()
            .all(|id| self.layout.persons.iter().position(|p| p == id).is_none_or(|i| pres(i).trusted && pres(i).state != Presence::Unknown));
        let present = match lr.presence {
            crate::config::PresenceMode::Occupants => lr.occupants.iter().any(|&i| pres(i).state == Presence::Home),
            crate::config::PresenceMode::Always => true,
            crate::config::PresenceMode::Never => false,
        };
        let active = quiet_min < self.p.active_window_min;
        let hm = hour_of(o.ts);
        let a_now = anchored(hm);
        let out_t = o.t_out;
        let lead_min = (rp.lead + if out_t < self.p.lead_cold_below { self.p.lead_cold_extra_min } else { 0.0 }).round();
        let weekend_next = time::kst_weekday(o.ts + if hm >= 12.0 { 86_400 } else { 0 }) >= 5;
        let mut stage = "awake";
        let mut bed_est = None;
        let mut wake_est = None;
        let act = &o.rooms[r].activity;
        if rp.sleep {
            let (bed_a, wake_a) = self.bed_wake(r, weekend_next);
            bed_est = Some(bed_a);
            wake_est = Some(wake_a - 24.0);
            let in_win = a_now >= bed_a - rp.early_h && a_now < wake_a;
            let q_need = if a_now < bed_a + self.p.late_after_h { self.p.q_need_early } else { self.p.q_need_late };
            let asleep = match self.p.sleep_detect {
                SleepDetect::Activity => in_win && present && quiet_min >= q_need,
                SleepDetect::Window => in_win && present && a_now >= bed_a,
                SleepDetect::Hybrid => {
                    let pc_on = act.on_any && lr.has_pc;
                    in_win && present && (quiet_min >= q_need || (a_now >= bed_a + self.p.hybrid_after_min / 60.0 && !pc_on))
                }
            };
            let slept_min = ((a_now - (bed_a - rp.early_h).max(a_now - quiet_min / 60.0)) * 60.0).round();
            if asleep {
                stage = if a_now >= wake_a - lead_min / 60.0 {
                    "prewake"
                } else if slept_min < self.p.early_stage_min {
                    "early"
                } else {
                    "deep"
                };
                if self.p.fix_quiet_deep && stage == "early" && (1.0..self.p.quiet_from).contains(&hm) {
                    stage = "deep";
                }
            }
            // legacy learner bookkeeping (onset = last activity off when sleep is first detected)
            let s = &mut self.st.rooms[r];
            if asleep && !s.was_asleep && s.night_onset.is_none() && (a_now >= 20.0) {
                s.night_onset = Some(a_now - quiet_min / 60.0);
                s.night_onset_ts = Some(o.ts);
            }
            if asleep {
                s.asleep_since.get_or_insert(o.ts);
            } else {
                s.asleep_since = None;
            }
            if let Some(om) = s.night_onset_ts
                && s.night_wake.is_none()
                && o.ts > om + 7200
                && (4.0..13.0).contains(&hm)
                && act.on_human
            {
                s.night_wake = Some(hm);
            }
            s.was_asleep = asleep;
        }
        let night_mode = {
            let (a, b) = self.p.night_hours;
            !(b..a).contains(&hm)
        };
        let occ = if room_bad || !global_ok {
            Occ::Unknown
        } else if self.st.house_empty {
            Occ::Away
        } else if !present {
            Occ::Absent
        } else if stage != "awake" {
            Occ::Asleep
        } else if active {
            Occ::Active
        } else {
            Occ::Idle
        };
        let mut rt = RoomTarget {
            target: None,
            occ,
            stage,
            base: f64::NAN,
            comp: 0.0,
            nudge: 0.0,
            status: Status::Waiting,
            hold_until: None,
            bed_est,
            wake_est,
            lead_min,
            quiet_min,
            present,
        };
        if occ == Occ::Unknown {
            return rt;
        }
        if occ == Occ::Away {
            rt.target = Some(10.0);
            rt.base = 10.0;
            return rt;
        }
        let a = rp.awake;
        let base = match occ {
            Occ::Asleep => match stage {
                "early" => a + self.p.sleep_early_offset,
                "deep" => rp.deep,
                _ => a + self.p.prewake_offset,
            },
            Occ::Active => {
                let pc_on = !rp.eve_bonus_needs_activity || act.on_any;
                a + if rp.eve_bonus > 0.0 && (18.0..24.0).contains(&hm) && pc_on { rp.eve_bonus } else { 0.0 }
            }
            _ => {
                if night_mode {
                    rp.deep
                } else {
                    rp.idle
                }
            }
        };
        let comp = if occ == Occ::Active && out_t.is_finite() && (out_t <= self.p.comp_out_cold || (out_t <= 0.0 && o.wind_kmh >= self.p.comp_wind_kmh)) {
            1.0
        } else {
            0.0
        };
        let score = self.st.rooms[r].pref_score;
        let nudge = if occ == Occ::Active {
            if score >= 3.0 {
                1.0
            } else if score <= -3.0 {
                -1.0
            } else {
                0.0
            }
        } else {
            0.0
        };
        let mut tgt = (base + comp + nudge).max(self.p.cap_lo).min(self.p.cap_hi);
        if self.p.onset_hold_min > 0.0
            && occ == Occ::Asleep
            && stage == "early"
            && let Some(since) = self.st.rooms[r].asleep_since
            && (((o.ts - since) / 60) as f64) < self.p.onset_hold_min
        {
            tgt = tgt.max(a);
        }
        if self.p.fix_quiet_deep
            && occ == Occ::Asleep
            && stage == "deep"
            && (self.p.quiet_to..self.p.quiet_to + 2.0).contains(&hm)
            && let Some(h) = o.rooms[r].heater
        {
            tgt = tgt.max(h.sp_raw as f64);
        }
        rt.target = Some(tgt);
        rt.base = base;
        rt.comp = comp;
        rt.nudge = nudge;
        rt
    }

    fn next_boundary_hours(&self, h: f64) -> f64 {
        let last = self.p.hold_boundaries.last().copied().unwrap_or(30.0);
        self.p.hold_boundaries.iter().copied().find(|b| *b > h).unwrap_or(last)
    }

    fn in_quiet(&self, hm: f64) -> bool {
        self.p.quiet_from <= hm && hm < self.p.quiet_to
    }

    /// Learners that do not depend on the target (robust sleep learner).
    fn robust_learn(&mut self, o: &Observation, quiet: &[f64]) {
        let Some(c) = self.p.sleep_learn.clone() else { return };
        if self.p.learner != LearnerKind::Robust {
            return;
        }
        let shared_q = self.shared_room.map(|s| quiet[s]).unwrap_or(999.0);
        for r in 0..self.layout.rooms.len() {
            if !self.room_p(r).sleep {
                continue;
            }
            let lr = &self.layout.rooms[r];
            let present = match lr.sleeper {
                Some(i) => o.persons.get(i).is_some_and(|p| p.state == Presence::Home && p.trusted),
                None => false,
            };
            let a = &o.rooms[r].activity;
            let on_age = a.on_since_human.map(|t| (o.ts - t) as f64 / 60.0).unwrap_or(0.0);
            let wake_fresh = a.last_wake_on.map(|t| (o.ts - t) as f64 / 60.0).unwrap_or(999.0);
            let x = learn::SleepInput {
                ts: o.ts,
                present,
                n_known: a.n_known.max(1),
                quiet_min: quiet[r],
                shared_quiet_min: if self.shared_room == Some(r) { 999.0 } else { shared_q },
                on_age_min: on_age,
                wake_fresh_min: wake_fresh,
            };
            if let Some(msg) = self.st.rooms[r].sleep.update(&c, &x) {
                self.push_log(o.ts, Some(r), "learn", msg);
            }
        }
    }

    /// Manual-change detector: a setpoint/away change or a switch-on that is not ours puts the
    /// room on hold (and, for settled setpoint changes, nudges the preference score).
    fn detect_manual_changes(&mut self, o: &Observation) {
        for r in 0..self.layout.rooms.len() {
            let Some(room) = o.rooms.get(r) else { continue };
            let origin = room.sp_origin.unwrap_or(Origin::Unknown);
            let Some(st) = self.st.rooms.get_mut(r) else { continue };
            let Some(h) = room.heater else {
                st.last_seen_sp = None;
                continue;
            };
            if !h.heat {
                st.last_seen_sp = None;
                st.seen_off = true;
                continue;
            }
            let switched_on = std::mem::take(&mut st.seen_off);
            let prev = st.last_seen_sp.replace(h.sp);
            if switched_on {
                self.on_switch_on(o.ts, r, h.sp, origin);
            } else if let Some(prev) = prev
                && prev != h.sp
            {
                self.on_setpoint_change(o.ts, r, prev, h.sp, origin);
            }
        }
    }

    /// Hold length after a manual change at `ts`: up to the next day-block boundary, at most
    /// `hold_hours`, never less than an hour.
    fn manual_hold_h(&self, ts: i64) -> f64 {
        let hm = hour_of(ts);
        let min_h = safety::MIN_MANUAL_HOLD_S as f64 / 3600.0;
        self.p.hold_hours.min((self.next_boundary_hours(hm) - hm).max(min_h)).max(min_h)
    }

    /// A heater was switched on: a person (or another automation) chose this setpoint, so the
    /// room holds it like any manual change. We never switch heaters on ourselves.
    fn on_switch_on(&mut self, ts: i64, r: usize, sp: i32, origin: Origin) {
        if origin == Origin::Ours || (origin == Origin::Automation && !self.p.automation_changes_hold) {
            return;
        }
        let hold_h = self.manual_hold_h(ts);
        if let Some(s) = self.st.rooms.get_mut(r) {
            s.hold_until = ts + (hold_h * 3600.0) as i64;
            s.last_manual = ts;
        }
        self.st.away_rooms.retain(|&x| x != r);
        self.push_log(ts, Some(r), "manual", format!("{} switch-on at {sp} hold {hold_h:.1}h", who(origin)));
    }

    /// The reported setpoint changed from `prev` to `rep` between two steps.
    fn on_setpoint_change(&mut self, ts: i64, r: usize, prev: i32, rep: i32, origin: Origin) {
        let Some(s) = self.st.rooms.get(r) else { return };
        let away_change = rep == 10 || prev == 10;
        let heuristic_ours = (rep == s.last_cmd_val && ts - s.last_cmd_ts < 120) || (away_change && ts - self.st.last_away_cmd < 300);
        let ours = match origin {
            Origin::Ours => true,
            Origin::Human => false,
            Origin::Automation => !self.p.automation_changes_hold || heuristic_ours,
            Origin::Unknown => heuristic_ours,
        };
        if ours {
            return;
        }
        let hm = hour_of(ts);
        let hold_eff = if rep == 10 { self.p.manual_away_hold_h } else { self.manual_hold_h(ts) };
        let settled = !self.p.pref_unsettled.iter().any(|&(a, b)| (a..b).contains(&hm))
            && (self.p.pref_presence_settled_min <= 0.0 || (ts - self.st.presence_changed_ts) as f64 > self.p.pref_presence_settled_min * 60.0);
        let count_it = !away_change && ts - s.last_manual > 300 && settled && origin != Origin::Automation;
        if let Some(s) = self.st.rooms.get_mut(r) {
            s.hold_until = ts + (hold_eff * 3600.0) as i64;
            s.last_manual = ts;
            if count_it {
                s.pref_score = (s.pref_score + if rep > prev { 1.0 } else { -1.0 }).clamp(-6.0, 6.0);
            }
        }
        // a person changed a room we put into away: it is theirs now (never restored by us)
        self.st.away_rooms.retain(|&x| x != r);
        self.push_log(ts, Some(r), "manual", format!("{} {prev}->{rep} hold {hold_eff:.1}h{}", who(origin), if count_it { " (preference)" } else { "" }));
    }

    /// One evaluation. Returns per-room targets and the intents to send.
    pub fn step(&mut self, o: &Observation) -> (Vec<RoomTarget>, Vec<Intent>) {
        let nr = self.layout.rooms.len();
        let ts = o.ts;
        let hm = hour_of(ts);
        let minute = ts.div_euclid(60);
        let day = time::kst_day_index(ts);
        let prev_step = self.st.last_step_minute.replace(minute);
        // ---- presence-change bookkeeping (preference settling)
        let pres_now: Vec<Presence> = o.persons.iter().map(|p| p.state).collect();
        if pres_now != self.st.last_presence {
            if !self.st.last_presence.is_empty() {
                self.st.presence_changed_ts = ts;
            }
            self.st.last_presence = pres_now;
        }
        self.detect_manual_changes(o);
        // ---- preference decay once a day at 03:00
        if hm >= 3.0 && self.st.last_decay_day != Some(day) {
            self.st.last_decay_day = Some(day);
            for s in self.st.rooms.iter_mut() {
                s.pref_score = if s.pref_score > 0.0 {
                    (s.pref_score - 0.25).max(0.0)
                } else if s.pref_score < 0.0 {
                    (s.pref_score + 0.25).min(0.0)
                } else {
                    0.0
                };
            }
        }
        // ---- house empty (availability + debounce on, immediate off)
        let pres = |i: usize| o.persons.get(i).copied().unwrap_or_default();
        let all_avail = (0..self.layout.persons.len()).all(|i| pres(i).state != Presence::Unknown);
        let trusted = self.p.global_trust_persons.iter().all(|id| self.layout.persons.iter().position(|p| p == id).is_none_or(|i| pres(i).trusted));
        let away_allowed = self.p.away_min_outdoor.is_none_or(|t| o.t_out >= t);
        let raw_empty = away_allowed
            && all_avail
            && trusted
            && !self.layout.house_empty_persons.is_empty()
            && self.layout.house_empty_persons.iter().all(|&i| pres(i).state != Presence::Home);
        let was_empty = self.st.house_empty;
        if raw_empty {
            let since = *self.st.empty_since.get_or_insert(ts);
            if (ts - since) / 60 >= self.p.empty_debounce_min as i64 {
                self.st.house_empty = true;
            }
        } else {
            self.st.empty_since = None;
            if all_avail {
                self.st.house_empty = false;
            }
        }
        // ---- targets
        let mut quiet = vec![999.0; nr];
        for (r, q) in quiet.iter_mut().enumerate() {
            *q = self.quiet_min(o, r);
        }
        let mut targets: Vec<RoomTarget> = (0..nr).map(|r| self.target(o, r, quiet[r])).collect();
        let mut stable = vec![true; nr];
        for r in 0..nr {
            let t = targets[r].target;
            if t.is_none() {
                self.st.targets_unknown_min += 1;
            }
            let s = &mut self.st.rooms[r];
            if s.tgt_val != t {
                s.tgt_val = t;
                s.tgt_since = ts;
            }
            stable[r] = ((ts - s.tgt_since) / 60) as f64 >= self.p.target_dwell_min;
            if s.hold_until > ts {
                targets[r].hold_until = Some(s.hold_until);
            }
        }
        // ---- learners
        self.robust_learn(o, &quiet);
        if (13.0..20.0).contains(&hm) && self.st.last_close_day != Some(day) {
            self.st.last_close_day = Some(day);
            let we = time::kst_weekday(ts) >= 5;
            for s in self.st.rooms.iter_mut() {
                if let Some(b) = s.night_onset.take() {
                    s.det_bed.push((we, b));
                    if let Some(w) = s.night_wake.take() {
                        s.det_wake.push((we, w));
                    }
                    let k = s.det_bed.len().saturating_sub(200);
                    s.det_bed.drain(0..k);
                    let k = s.det_wake.len().saturating_sub(200);
                    s.det_wake.drain(0..k);
                }
                s.night_onset_ts = None;
                s.night_wake = None;
            }
        }
        // ---- diagnostics for every room (also outside controller minutes)
        let quiet_now = self.in_quiet(hm);
        for r in 0..nr {
            targets[r].status = self.diagnose(o, r, &targets[r], quiet_now);
        }
        let mut cmds = Vec::new();
        if !o.heating_season {
            return (targets, cmds);
        }
        let can_away = o.control_enabled && !(self.p.quiet_hours_apply_to_away && quiet_now);
        // ---- away entry
        let entry_now = self.st.house_empty && !was_empty;
        let entry_retry = self.p.share_rate_limit && self.st.house_empty && was_empty;
        if (entry_now || entry_retry) && can_away {
            let mut sec = 0;
            for oi in 0..self.order.len() {
                let r = self.order[oi];
                let Some(d) = o.rooms[r].heater else { continue };
                if d.heat && !d.away && d.sp_raw > 10 && !self.st.away_rooms.contains(&r) && o.rooms[r].enabled {
                    if self.p.share_rate_limit && ts + sec - self.st.rooms[r].last_cmd_ts < 1800 {
                        continue;
                    }
                    cmds.push(Intent { room: r, kind: IntentKind::AwayOn, ts, sec, from_sp: Some(d.sp), target_since: None, reason: "house_empty".into() });
                    self.st.away_rooms.push(r);
                    if self.p.share_rate_limit {
                        self.st.rooms[r].last_cmd_ts = ts + sec;
                    }
                    sec += 15;
                }
            }
            if !cmds.is_empty() {
                self.st.last_away_cmd = ts;
                self.push_log(ts, None, "away", "house empty -> away".into());
                return (targets, cmds);
            }
            if entry_now {
                return (targets, cmds);
            }
        }
        // ---- away exit (house_empty on -> off, after 60 s)
        if was_empty && !self.st.house_empty {
            self.st.pending_exit = Some(ts);
        }
        let exit_due = self.st.pending_exit.is_some_and(|pm| ts - pm >= 60) || (self.st.exit_retry && !self.st.house_empty);
        if exit_due
            && (ts - self.st.last_away_cmd) as f64 >= self.p.away_exit_settle_min * 60.0
            && (o.control_enabled || self.st.away_rooms.is_empty())
            && !(self.p.quiet_hours_apply_to_away && quiet_now)
        {
            self.st.pending_exit = None;
            self.st.exit_retry = false;
            let mut sec = 0;
            let rooms = std::mem::take(&mut self.st.away_rooms);
            for &r in &rooms {
                if o.rooms[r].heater.is_some_and(|h| h.away) {
                    cmds.push(Intent {
                        room: r,
                        kind: IntentKind::AwayOff,
                        ts,
                        sec,
                        from_sp: o.rooms[r].heater.map(|h| h.sp),
                        target_since: None,
                        reason: "arrival".into(),
                    });
                    if self.p.share_rate_limit {
                        self.st.rooms[r].last_cmd_ts = ts + sec;
                    }
                    sec += 30;
                }
            }
            self.st.last_away_cmd = ts;
            self.push_log(ts, None, "away", "arrival -> away off".into());
            return (targets, cmds);
        }
        // ---- controller every period_min minutes (once per minute)
        // controller every period_min minutes; a late tick (busy host) runs the missed period once
        let period = self.p.period_min.max(1) as i64;
        let since_boundary = time::kst_minute_of_day(ts) % period;
        // only a boundary minute that was never evaluated counts as missed (not one that returned early)
        let missed = prev_step.is_some_and(|l| l < minute - since_boundary);
        if (since_boundary != 0 && !missed) || self.st.last_controller_minute == Some(minute) {
            return (targets, cmds);
        }
        self.st.last_controller_minute = Some(minute);
        if !o.control_enabled {
            return (targets, cmds);
        }
        let mut sec = 0i64;
        for oi in 0..self.order.len() {
            let r = self.order[oi];
            let d = o.rooms[r].heater;
            let rec = targets[r].target;
            let sp = d.filter(|h| h.heat).map(|h| h.sp as f64);
            let cur = o.rooms[r].reading.map(|v| v as f64);
            let (Some(rec), Some(sp), Some(cur), Some(d)) = (rec, sp, cur, d) else {
                sec += 15;
                continue;
            };
            let new = sp + if rec > sp { 1.0 } else { -1.0 };
            let s = &self.st.rooms[r];
            let ok = d.heat
                && o.rooms[r].enabled
                && stable[r]
                && sp > 10.0
                && rec > 10.0
                && (rec - sp).abs() >= 1.0
                && ts - s.last_cmd_ts >= 1800
                && ts >= s.hold_until
                && !quiet_now
                && !o.rooms[r].aircon_on
                && (rec < sp || o.t_out < 18.0)
                && cur <= sp.max(new) + self.p.lazy_margin;
            if ok {
                let s = &mut self.st.rooms[r];
                s.last_cmd_ts = ts + sec;
                s.last_cmd_val = new as i32;
                let reason = format!("{} {}", targets[r].occ.as_str(), targets[r].stage);
                let target_since = Some(s.tgt_since);
                cmds.push(Intent { room: r, kind: IntentKind::SetTemp(new as i32), ts, sec, from_sp: Some(sp as i32), target_since, reason });
                targets[r].status = Status::Commanded;
                sec += 35; // 20 s verification + 15 s spacing
            } else {
                sec += 15;
            }
        }
        (targets, cmds)
    }

    fn diagnose(&self, o: &Observation, r: usize, t: &RoomTarget, quiet_now: bool) -> Status {
        let ro = &o.rooms[r];
        if !o.heating_season || !o.control_enabled || !ro.enabled {
            return Status::Disabled;
        }
        let Some(h) = ro.heater.filter(|h| h.heat) else { return Status::Unavailable };
        if h.away || h.sp <= 10 {
            return Status::Away;
        }
        let Some(rec) = t.target else { return Status::Uncertain };
        let Some(cur) = ro.reading else { return Status::Unavailable };
        let sp = h.sp as f64;
        if (rec - sp).abs() < 1.0 {
            return Status::Applied;
        }
        if self.st.rooms[r].hold_until > o.ts {
            return Status::ManualHold;
        }
        if ro.aircon_on {
            return Status::AirconOn;
        }
        if quiet_now {
            return Status::QuietHours;
        }
        if rec > sp && (o.t_out.is_nan() || o.t_out >= 18.0) {
            return Status::MildOutside;
        }
        let new = sp + if rec > sp { 1.0 } else { -1.0 };
        if (cur as f64) > sp.max(new) + self.p.lazy_margin {
            return Status::RoomWarm;
        }
        Status::Waiting
    }

    /// Feedback from the command queue: a set-temperature step that was not applied (sent but
    /// unverified, or refused by the guard) puts the room on a 60-minute hold (no retry). The log
    /// line says which of the two happened. An away entry the guard refused was never sent: the
    /// room is not in away, so it is released for a later entry retry (an unverified entry may
    /// still be applied by the device and stays listed, so its exit is not forgotten). A refused
    /// away exit is listed again and retried (no sooner than the away settle time) unless a person
    /// changed the room since the decision.
    pub fn feedback(&mut self, ts: i64, executed: &[(Intent, Delivery)]) {
        for (c, d) in executed {
            let refused = matches!(d, Delivery::Rejected(_));
            match c.kind {
                IntentKind::AwayOn if refused => self.st.away_rooms.retain(|&r| r != c.room),
                IntentKind::AwayOff if refused => self.retry_exit(c),
                _ => {}
            }
            if !matches!(c.kind, IntentKind::SetTemp(_)) {
                continue;
            }
            let msg = match d {
                Delivery::Applied => continue,
                Delivery::Unverified => "command not applied -> 60 min hold".to_string(),
                Delivery::Rejected(why) => format!("command rejected ({why}) -> 60 min hold"),
            };
            if let Some(s) = self.st.rooms.get_mut(c.room) {
                s.hold_until = ts + c.sec + 20 + 3600;
            }
            self.push_log(ts, Some(c.room), "verify", msg);
        }
    }

    /// After the wall clock went back: event times later than `now` become `now`, so the budget,
    /// the dwell and the away settle run from now instead of until real time catches up (holds
    /// keep their end, which only makes them longer).
    pub fn clamp_future(&mut self, now: i64) {
        let clamp = |t: &mut i64| *t = (*t).min(now);
        for s in &mut self.st.rooms {
            clamp(&mut s.last_cmd_ts);
            clamp(&mut s.last_manual);
            clamp(&mut s.tgt_since);
        }
        clamp(&mut self.st.last_away_cmd);
        clamp(&mut self.st.presence_changed_ts);
        self.st.empty_since.iter_mut().chain(self.st.pending_exit.iter_mut()).for_each(clamp);
    }

    /// List a room whose away exit was refused again, unless a person changed it since.
    fn retry_exit(&mut self, c: &Intent) {
        let person_changed = self.st.rooms.get(c.room).is_some_and(|s| s.last_manual >= c.ts);
        if !person_changed && !self.st.away_rooms.contains(&c.room) {
            self.st.away_rooms.push(c.room);
            self.st.exit_retry = true;
        }
    }

    /// Learned bed/wake per sleeping room for reports and the UI.
    pub fn learned_summary(&self) -> serde_json::Value {
        let mut learned = Vec::new();
        for r in 0..self.layout.rooms.len() {
            if !self.room_p(r).sleep {
                continue;
            }
            let (bwd, wwd) = self.bed_wake(r, false);
            let (bwe, wwe) = self.bed_wake(r, true);
            let s = &self.st.rooms[r];
            learned.push(serde_json::json!({
                "room": self.layout.rooms[r].id,
                "bed_weekday": time::fmt_hhmm(bwd * 60.0),
                "wake_weekday": time::fmt_hhmm(wwd * 60.0),
                "bed_weekend": time::fmt_hhmm(bwe * 60.0),
                "wake_weekend": time::fmt_hhmm(wwe * 60.0),
                "n_bed_detections": if self.p.learner == LearnerKind::Robust { s.sleep.onset_wd.len() + s.sleep.onset_we.len() } else { s.det_bed.len() },
                "n_wake_detections": if self.p.learner == LearnerKind::Robust { s.sleep.wake_wd.len() + s.sleep.wake_we.len() } else { s.det_wake.len() },
            }));
        }
        serde_json::json!({
            "targets_unknown_minutes": self.st.targets_unknown_min,
            "learned_sleep_times": learned,
            "log_tail": self.log.iter().rev().take(15).map(|l| format!("{} {}{}", time::fmt_kst(l.ts), l.room.map(|r| format!("{} ", self.layout.rooms[r].id)).unwrap_or_default(), l.msg)).collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PresenceMode;
    use crate::policy::{HeaterObs, PersonObs, RoomObs};

    fn layout(n_rooms: usize) -> PolicyLayout {
        PolicyLayout {
            rooms: (0..n_rooms)
                .map(|r| PolicyRoom {
                    id: format!("r{r}"),
                    occupants: vec![0],
                    trust: vec![0],
                    presence: PresenceMode::Always,
                    has_pc: false,
                    shared: false,
                    sleeper: None,
                })
                .collect(),
            persons: vec!["p".into()],
            house_empty_persons: vec![0],
        }
    }

    fn policy() -> HeatingPolicy {
        HeatingPolicy::new(HeatingParams::generic(&[("r0".into(), false)]), layout(1))
    }

    fn obs(ts: i64, heater: HeaterObs, origin: Option<Origin>, presence: Presence, t_out: f64) -> Observation {
        Observation {
            ts,
            t_out,
            wind_kmh: 5.0,
            heating_season: true,
            control_enabled: true,
            persons: vec![PersonObs { state: presence, trusted: true }],
            rooms: vec![RoomObs { heater: Some(heater), reading: Some(19), sp_origin: origin, enabled: true, ..Default::default() }],
        }
    }

    fn at(s: &str) -> i64 {
        time::parse_kst(s).unwrap_or_default()
    }

    /// Regression: a heater switched on at 22 °C was never detected as a manual change (the
    /// last seen setpoint was reset while off) and was stepped down within the hour.
    #[test]
    fn switch_on_by_a_person_is_a_manual_change() {
        for origin in [Some(Origin::Human), None] {
            let mut pol = policy();
            let t0 = at("2026-12-01 19:00");
            let mut sent = Vec::new();
            for k in 0..240 {
                let on = k >= 40;
                let o = obs(t0 + k * 60, HeaterObs::simple(on, false, 22), if k == 40 { origin } else { None }, Presence::Home, 0.0);
                sent.extend(pol.step(&o).1.into_iter().map(|i| (k, i.kind)));
            }
            // switched on 19:40, hold until the earlier of +2 h and the 23:00 block boundary
            assert_eq!(sent.first(), Some(&(160, IntentKind::SetTemp(21))), "{origin:?}: nothing during the hold, then one step");
            assert!(pol.log.iter().any(|l| l.kind == "manual" && l.msg.contains("switch-on at 22")));
        }
    }

    #[test]
    fn our_own_or_tolerated_switch_on_does_not_hold() {
        let mut pol = policy();
        pol.p.automation_changes_hold = false;
        let t0 = at("2026-12-01 19:00");
        pol.step(&obs(t0, HeaterObs::simple(false, false, 22), None, Presence::Home, 0.0));
        pol.step(&obs(t0 + 60, HeaterObs::simple(true, false, 22), Some(Origin::Automation), Presence::Home, 0.0));
        assert!(pol.st.rooms[0].hold_until < t0, "automation switch-on tolerated in observation mode");
    }

    #[test]
    fn set_params_fills_missing_rooms_and_enforces_the_safety_floors() {
        let mut pol = HeatingPolicy::new(HeatingParams::generic(&[("r0".into(), false), ("r1".into(), false)]), layout(2));
        let mut p = HeatingParams::generic(&[("r0".into(), false)]);
        p.target_dwell_min = 0.0;
        p.away_min_outdoor = None;
        p.away_exit_settle_min = 0.0;
        p.quiet_from = 3.0;
        p.quiet_to = 4.0;
        p.share_rate_limit = false;
        pol.set_params(p);
        assert!(pol.p.rooms.contains_key("r1"), "a rollback target without a room must not panic later");
        assert_eq!(pol.p.target_dwell_min, safety::MIN_TARGET_DWELL_MIN);
        assert_eq!(pol.p.away_min_outdoor, Some(safety::AWAY_MIN_OUTDOOR_C));
        assert_eq!(pol.p.away_exit_settle_min, safety::AWAY_EXIT_SETTLE_MIN);
        assert_eq!((pol.p.quiet_from, pol.p.quiet_to), (safety::QUIET_FROM_H, safety::QUIET_TO_H));
        assert!(pol.p.share_rate_limit);
        // stepping both rooms works (room parameters are looked up by id)
        let o = Observation {
            rooms: vec![RoomObs::default(), RoomObs::default()],
            ..obs(at("2026-12-01 19:00"), HeaterObs::simple(true, false, 20), None, Presence::Home, 0.0)
        };
        assert_eq!(pol.step(&o).0.len(), 2);
        // floors only raise
        let mut q = HeatingParams::generic(&[]);
        q.target_dwell_min = 40.0;
        q.away_min_outdoor = Some(25.0);
        q.enforce_safety();
        assert_eq!((q.target_dwell_min, q.away_min_outdoor), (40.0, Some(25.0)));
    }

    #[test]
    fn set_temp_intents_carry_the_target_dwell_start() {
        let mut pol = policy();
        let t0 = at("2026-12-01 19:00");
        let mut first = None;
        for k in 0..120 {
            let o = obs(t0 + k * 60, HeaterObs::simple(true, false, 22), None, Presence::Home, 0.0);
            if let Some(i) = pol.step(&o).1.into_iter().next() {
                first.get_or_insert(i);
            }
        }
        let i = first.expect("a step toward the 20 °C target");
        let since = i.target_since.expect("set-temperature intents carry the dwell start");
        assert!(i.ts - since >= safety::MIN_TARGET_DWELL_S, "decided after the dwell");
    }

    #[test]
    fn away_exit_waits_ten_minutes_after_the_entry() {
        let mut pol = policy();
        let t0 = at("2026-12-01 10:00");
        let mut heater = HeaterObs::simple(true, false, 20);
        let mut sent = Vec::new();
        for k in 0..40 {
            let presence = if (1..17).contains(&k) { Presence::Away } else { Presence::Home };
            for i in pol.step(&obs(t0 + k * 60, heater, None, presence, 22.0)).1 {
                match i.kind {
                    IntentKind::AwayOn => heater = HeaterObs::simple(true, true, 10),
                    IntentKind::AwayOff => heater = HeaterObs::simple(true, false, 20),
                    IntentKind::SetTemp(_) => {}
                }
                sent.push((k, i.kind));
            }
        }
        // empty from 10:01, debounced 15 min -> entry 10:16; back 10:17 -> exit only at 10:26
        assert_eq!(sent, vec![(16, IntentKind::AwayOn), (26, IntentKind::AwayOff)]);
    }

    #[test]
    fn a_refused_away_entry_is_retried_after_the_budget() {
        let mut pol = policy();
        let t0 = at("2026-12-01 10:00");
        let mut heater = HeaterObs::simple(true, false, 20);
        let mut sent = Vec::new();
        for k in 0..80 {
            let presence = if k >= 1 { Presence::Away } else { Presence::Home };
            let (_, intents) = pol.step(&obs(t0 + k * 60, heater, None, presence, 22.0));
            for i in intents {
                let refuse = sent.is_empty();
                if !refuse {
                    heater = HeaterObs::simple(true, true, 10);
                }
                let d = if refuse { Delivery::Rejected("room_budget".into()) } else { Delivery::Applied };
                pol.feedback(t0 + k * 60, &[(i.clone(), d)]);
                sent.push((k, i.kind));
            }
        }
        assert_eq!(sent, vec![(16, IntentKind::AwayOn), (46, IntentKind::AwayOn)], "retried once the room's budget allows");
    }

    /// Regression: an away exit the guard refused was forgotten (away_rooms already cleared), so
    /// the room stayed in away.
    #[test]
    fn a_refused_away_exit_is_retried_but_a_room_a_person_took_over_is_not() {
        for person_takes_over in [false, true] {
            let mut pol = policy();
            let t0 = at("2026-12-01 10:00");
            let mut heater = HeaterObs::simple(true, false, 20);
            let mut sent = Vec::new();
            for k in 0..60 {
                let presence = if (1..20).contains(&k) { Presence::Away } else { Presence::Home };
                let mut origin = None;
                if person_takes_over && k == 30 {
                    // the person leaves away on the wall pad and puts the room back into away
                    heater = HeaterObs::simple(true, true, 10);
                    origin = Some(Origin::Human);
                    pol.step(&obs(t0 + k * 60 - 30, HeaterObs::simple(true, false, 20), Some(Origin::Human), presence, 22.0));
                }
                for i in pol.step(&obs(t0 + k * 60, heater, origin, presence, 22.0)).1 {
                    let refuse = i.kind == IntentKind::AwayOff && !sent.iter().any(|s: &(i64, IntentKind)| s.1 == IntentKind::AwayOff);
                    match (i.kind, refuse) {
                        (IntentKind::AwayOn, _) => heater = HeaterObs::simple(true, true, 10),
                        (IntentKind::AwayOff, false) => heater = HeaterObs::simple(true, false, 20),
                        _ => {}
                    }
                    let d = if refuse { Delivery::Rejected("manual_hold".into()) } else { Delivery::Applied };
                    pol.feedback(t0 + k * 60, &[(i.clone(), d)]);
                    sent.push((k, i.kind));
                }
            }
            let expected = if person_takes_over {
                vec![(16, IntentKind::AwayOn), (26, IntentKind::AwayOff)]
            } else {
                vec![(16, IntentKind::AwayOn), (26, IntentKind::AwayOff), (36, IntentKind::AwayOff)]
            };
            assert_eq!(sent, expected, "person takes over: {person_takes_over}");
        }
    }

    #[test]
    fn a_backward_clock_jump_does_not_block_until_real_time_catches_up() {
        let mut pol = policy();
        let now = at("2026-12-01 19:00");
        pol.st.rooms[0].last_cmd_ts = now + 3600;
        pol.st.rooms[0].tgt_since = now + 3600;
        pol.st.rooms[0].hold_until = now + 7200;
        pol.st.last_away_cmd = now + 3600;
        pol.clamp_future(now);
        assert_eq!((pol.st.rooms[0].last_cmd_ts, pol.st.rooms[0].tgt_since, pol.st.last_away_cmd), (now, now, now));
        assert_eq!(pol.st.rooms[0].hold_until, now + 7200, "holds keep their end");
    }

    #[test]
    fn feedback_says_why_a_step_was_not_applied() {
        let mut pol = policy();
        let it = Intent { room: 0, kind: IntentKind::SetTemp(21), ts: 0, sec: 0, from_sp: Some(20), target_since: Some(0), reason: String::new() };
        pol.feedback(100, &[(it.clone(), Delivery::Applied)]);
        assert!(pol.log.is_empty());
        pol.feedback(100, &[(it.clone(), Delivery::Rejected("quiet_hours".into())), (it, Delivery::Unverified)]);
        let msgs: Vec<&str> = pol.log.iter().map(|l| l.msg.as_str()).collect();
        assert_eq!(msgs, vec!["command rejected (quiet_hours) -> 60 min hold", "command not applied -> 60 min hold"]);
        assert_eq!(pol.st.rooms[0].hold_until, 100 + 20 + 3600);
    }
}
