//! Cooling (aircon) policy shared by the simulator and the service.
//!
//! INTERFACE CONTRACT (the service and the simulator depend on these names):
//! `CoolingParams`, `CoolingPolicy::{new, step, feedback}`, `CoolingObservation`, `CoolRoomObs`,
//! `AirconObs`, `CoolTarget`, `CoolIntent`, `CoolingState` (serde, persisted in /data).
//! Per-room permission (`guard::CoolPermission`: off / assist / auto) gates what the policy may do;
//! the command guard re-checks it. The policy never acts outside `cooling_season`.
//!
//! Rules (validated in the summer simulation, `ha_thermal_sim::cooling`):
//! * ASSIST (default): only an aircon a person switched on is touched, it is never switched on
//!   or off. The person's own setpoint is the reference and is never undercut. At night (learned
//!   bed time + `night_delay_min`, sleeper home) the setpoint goes up by `sleep_early_offset` in one
//!   command; `prewake_min` before the learned wake it returns to the person's setpoint (comfort
//!   at wake). A night change that would leave less than `min_night_h` is skipped. Optional:
//!   a one-time +1 C "gentle drift" while awake when the person's setpoint is below the
//!   comfort-efficient point for the current humidity; dry mode when it is humid but the room
//!   is already at its setpoint; wind-free at night (no draught).
//! * AUTO: additionally may switch off a room that has been empty for `off_after_empty_min`
//!   and (only with `precool`) switch on before a predicted arrival / bedtime on hot days.
//! * Manual changes win: a change of setpoint or mode that is not ours holds the room for
//!   `hold_h` and becomes the new reference; after a manual change in an episode there is no more
//!   drift. Switching the unit on (by a person, another automation, or of unknown origin) holds
//!   the room for `cooling_power_on_hold_min`, after which ASSIST may resume its gentle steps;
//!   switching it off holds it for `hold_h` (AUTO does not switch it back on).
//! * One command per intent, >= `safety::DEVICE_BUDGET_S` between commands to one aircon, none
//!   in the quiet hours (`safety`). AUTO never switches a unit off while presence is unknown.

#![warn(missing_docs)]

pub mod comfort;
pub mod site;
#[allow(missing_docs)] // tariff.rs is maintained separately
pub mod tariff;

use crate::guard::{Command, CoolPermission};
use crate::policy::{ActivityObs, Delivery, Origin, PersonObs};
use crate::{safety, time};
use serde::{Deserialize, Serialize};

/// Live state of one room's aircon as the cooling policy consumes it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AirconObs {
    /// The entity is available.
    pub available: bool,
    /// off / cool / dry / fan_only / auto
    pub hvac_mode: String,
    /// Setpoint (°C).
    pub sp: Option<f64>,
    /// indoor-unit temperature (0.1 C)
    pub current: Option<f64>,
    /// Room relative humidity (%).
    pub humidity: Option<f64>,
    /// Fan mode.
    pub fan_mode: Option<String>,
    /// Preset (e.g. "windFree").
    pub preset: Option<String>,
    /// the current "on" was made by a person (not by us / an automation)
    pub on_by_person: bool,
    /// origin of the last setpoint / mode change since the previous step
    pub change_origin: Option<Origin>,
    /// since when the aircon is in its current (non-off) mode
    pub on_since: Option<i64>,
    /// wind-free (low-draught) mode active, if the unit has one
    #[serde(default)]
    pub wind_free: Option<bool>,
}

/// Everything the cooling policy needs to know about one room.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CoolRoomObs {
    /// The room's aircon (None = no aircon).
    pub aircon: Option<AirconObs>,
    /// Room activity.
    pub activity: ActivityObs,
    /// The owner's per-room cooling mode.
    pub permission: CoolPermission,
    /// learned sleep window of the room's sleeper: (bed, wake) anchored hours (bed 12..36, wake 24..36)
    pub sleep_window: Option<(f64, f64)>,
    /// someone the room belongs to is home (None = unknown)
    pub occupied: Option<bool>,
    /// the room's sleeper is home (None = unknown / no sleeper)
    #[serde(default)]
    pub sleeper_home: Option<bool>,
    /// the unit supports wind-free
    #[serde(default)]
    pub has_wind_free: bool,
    /// indoor-unit (ceiling intake) reading minus the occupied-zone temperature (C)
    #[serde(default)]
    pub comfort_offset: f64,
}

/// What Home Assistant shows at one moment, as the cooling policy consumes it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CoolingObservation {
    /// Time of the observation (unix seconds).
    pub ts: i64,
    /// Outdoor temperature (°C, NaN = unknown).
    pub t_out: f64,
    /// Outdoor relative humidity (%, NaN = unknown).
    pub rh_out: f64,
    /// The cooling season is resolved (season lock).
    pub cooling_season: bool,
    /// Kill switch on and no safety stop.
    pub control_enabled: bool,
    /// Presence per person, in config order.
    pub persons: Vec<PersonObs>,
    /// Rooms in config order.
    pub rooms: Vec<CoolRoomObs>,
    /// predicted next arrival (unix s) of the room's people, if learned
    pub arrival_eta: Vec<Option<i64>>,
}

/// A command the cooling policy wants sent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoolIntent {
    /// Room index (config order).
    pub room: usize,
    /// The command.
    pub cmd: Command,
    /// Time of the decision (unix seconds).
    pub ts: i64,
    /// Korean reason for the log.
    pub reason: String,
    /// Setpoint the policy saw when deciding (the queue drops the command if it changed).
    pub from_sp: Option<f64>,
    /// HVAC mode the policy saw when deciding (the queue drops the command if it changed).
    pub from_mode: String,
}

/// The cooling policy's view of one room after a step.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CoolTarget {
    /// Recommended setpoint (°C).
    pub setpoint: Option<f64>,
    /// Current HVAC mode.
    pub mode: Option<String>,
    /// Stage: awake / night / night_hold / morning.
    pub stage: String,
    /// Status code (applied, waiting, manual_hold, quiet_hours, ...).
    pub status: String,
    /// Korean reason.
    pub reason: String,
}

/// Parameters of the cooling policy (validated in the summer study; partly owner-editable).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CoolingParams {
    /// awake comfort setpoint reference (C) when the person's own setpoint is unknown
    pub awake_sp: f64,
    /// night setpoint offset above the person's setpoint from bed + `night_delay_min` (C)
    pub sleep_early_offset: f64,
    /// offset from bed + `deep_after_h` (only if that time is outside quiet hours; equal to the
    /// early offset = no extra command)
    pub sleep_deep_offset: f64,
    /// Hours after the bed estimate from which the deep offset applies.
    pub deep_after_h: f64,
    /// minutes before the learned wake to return to the person's setpoint
    pub prewake_min: f64,
    /// Highest setpoint the policy sets (°C; a person's higher setpoint is kept).
    pub max_sp: f64,
    /// Lowest setpoint the policy ever sets (°C).
    pub min_sp: f64,
    /// pre-cool before predicted arrival (AUTO rooms only)
    pub precool: bool,
    /// How long before the predicted arrival / bedtime pre-cooling starts (minutes).
    pub precool_lead_min: f64,
    /// Pre-cool only when the outdoor temperature is at least this (°C).
    pub precool_outdoor_min: f64,
    /// turn off after the room is empty this long (AUTO rooms only)
    pub off_after_empty_min: f64,
    /// apply the night offset this long after the learned bed time
    pub night_delay_min: f64,
    /// skip the night change if less than this remains before the morning return (h)
    pub min_night_h: f64,
    /// one-time +1 C drift while awake toward the comfort-efficient point
    pub drift: bool,
    /// The drift waits until the unit has run this long (minutes).
    pub drift_after_min: f64,
    /// dry mode when humid and the room is at its setpoint
    pub dry_mode: bool,
    /// Switch to dry mode from this room humidity (%).
    pub rh_dry_on: f64,
    /// Return from dry mode at or below this room humidity (%).
    pub rh_dry_off: f64,
    /// wind-free at night where the unit supports it
    pub wind_free_night: bool,
    /// return to the person's setpoint `prewake_min` before the learned wake (false: return
    /// once the person is up, i.e. no command while asleep - quieter for un-muted units)
    pub morning_return: bool,
    /// pre-cool a sleeping room before bedtime on hot evenings (AUTO only)
    pub bed_precool: bool,
    /// room temperature from which pre-cooling is worth it (C)
    pub precool_room_min: f64,
    /// manual-change hold (h)
    pub hold_h: f64,
    /// Hold after the unit is switched on by anyone but us (minutes); ASSIST then resumes.
    pub cooling_power_on_hold_min: f64,
    /// comfort model used for the drift / efficient point
    pub comfort: comfort::CoolComfort,
}

impl Default for CoolingParams {
    fn default() -> Self {
        CoolingParams {
            awake_sp: 26.0,
            sleep_early_offset: 2.0,
            sleep_deep_offset: 2.0,
            deep_after_h: 3.0,
            prewake_min: 30.0,
            max_sp: 28.0,
            min_sp: 22.0,
            precool: false,
            precool_lead_min: 30.0,
            precool_outdoor_min: 30.0,
            off_after_empty_min: 60.0,
            night_delay_min: 30.0,
            min_night_h: 1.5,
            drift: true,
            drift_after_min: 60.0,
            dry_mode: true,
            rh_dry_on: 65.0,
            rh_dry_off: 55.0,
            wind_free_night: false,
            morning_return: true,
            bed_precool: false,
            precool_room_min: 28.0,
            hold_h: 2.0,
            cooling_power_on_hold_min: 60.0,
            comfort: comfort::CoolComfort::default(),
        }
    }
}

/// Serializable runtime state of the cooling policy (persisted by the service).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CoolingState {
    /// Per-room state in config order.
    pub rooms: Vec<CoolRoomState>,
}

/// Per-room runtime state of the cooling policy.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CoolRoomState {
    /// the person's own setpoint for the current episode (reference, never undercut)
    pub person_sp: Option<f64>,
    /// Time of the last command decided for the room (unix seconds).
    pub last_cmd_ts: Option<i64>,
    /// Hold end after a change that was not ours (unix seconds).
    pub hold_until: Option<i64>,
    /// The unit was on at the previous step.
    pub last_on: Option<bool>,
    /// Setpoint at the previous step (°C).
    pub last_sp: Option<f64>,
    /// HVAC mode at the previous step.
    pub last_mode: Option<String>,
    /// Since when the current on-episode runs (unix seconds).
    pub episode_start: Option<i64>,
    /// current episode was started by us (AUTO pre-cool)
    pub on_by_us: bool,
    /// pending command (value echo detection when no context is available)
    pub pending: Option<(i64, Command)>,
    /// The night raise was applied in this night (night id).
    pub night_applied: Option<i64>,
    /// The morning return was done in this night (night id).
    pub morning_done: Option<i64>,
    /// The one-time awake drift was applied in this episode.
    pub drift_applied: bool,
    /// A person changed the unit during this episode (no more drift).
    pub manual_in_episode: bool,
    /// night id in which a person changed the aircon (no more night offset that night)
    pub manual_night: Option<i64>,
    /// Dry mode was switched on by us (we may switch it back).
    pub dry_by_us: bool,
    /// Wind-free was switched on by us (we may switch it back).
    pub windfree_by_us: bool,
    /// Since when the room has been empty with the unit on (AUTO off-after-empty).
    pub empty_since: Option<i64>,
    /// we switched it off: (ts, setpoint, mode)
    pub turned_off_by_us: Option<(i64, f64, String)>,
    /// typical person setpoint (EMA over episodes)
    pub typical_sp: Option<f64>,
    /// Commands decided for the room so far (diagnostics).
    pub n_commands: usize,
}

/// The cooling policy (ASSIST / AUTO).
pub struct CoolingPolicy {
    /// Parameters.
    pub p: CoolingParams,
    /// Runtime state (persisted by the service).
    pub st: CoolingState,
}

fn anchored(h: f64) -> f64 {
    if h >= 12.0 { h } else { h + 24.0 }
}

fn is_on(mode: &str) -> bool {
    !matches!(mode, "off" | "" | "unavailable" | "unknown")
}

fn cmd_matches(c: &Command, a: &AirconObs) -> bool {
    match c {
        Command::AirconSetTemp { value } => a.sp.is_some_and(|s| (s - *value as f64).abs() < 0.5),
        Command::AirconHvacMode { mode } => &a.hvac_mode == mode,
        Command::AirconPreset { preset } => a.preset.as_deref() == Some(preset.as_str()) || (preset == "windFree") == a.wind_free.unwrap_or(false),
        Command::AirconFanMode { fan } => a.fan_mode.as_deref() == Some(fan.as_str()),
        _ => false,
    }
}

impl CoolRoomState {
    /// A new on-episode: the person's setpoint becomes the reference, per-episode flags reset.
    fn start_episode(&mut self, ts: i64, a: &AirconObs, ours: bool) {
        self.episode_start = Some(a.on_since.unwrap_or(ts));
        self.on_by_us = ours;
        self.person_sp = a.sp;
        self.night_applied = None;
        self.morning_done = None;
        self.drift_applied = false;
        self.manual_in_episode = false;
        self.dry_by_us = false;
        self.windfree_by_us = false;
        self.empty_since = None;
        if !ours {
            self.turned_off_by_us = None;
            if let Some(sp) = a.sp {
                self.typical_sp = Some(self.typical_sp.map_or(sp, |t| 0.7 * t + 0.3 * sp));
            }
        }
    }
}

impl CoolingPolicy {
    /// A fresh policy for `n_rooms` rooms.
    pub fn new(p: CoolingParams, n_rooms: usize) -> Self {
        CoolingPolicy { p, st: CoolingState { rooms: vec![CoolRoomState::default(); n_rooms] } }
    }

    /// Track device changes and classify them (ours / not ours); changes that are not ours put
    /// the room on hold.
    fn track(&mut self, ts: i64, r: usize, a: &AirconObs, night: Option<i64>) {
        let hold_s = (self.p.hold_h * 3600.0) as i64;
        let power_on_hold_s = (self.p.cooling_power_on_hold_min * 60.0) as i64;
        let Some(s) = self.st.rooms.get_mut(r) else { return };
        let on = is_on(&a.hvac_mode);
        let pending_ours = s.pending.as_ref().is_some_and(|(t, c)| ts - t < 180 && cmd_matches(c, a));
        let ours = match a.change_origin.unwrap_or(Origin::Unknown) {
            Origin::Ours => true,
            Origin::Human | Origin::Automation => false,
            Origin::Unknown => pending_ours,
        };
        match (s.last_on, on) {
            (Some(false) | None, true) => {
                s.start_episode(ts, a, ours);
                if !ours {
                    // counted from the switch-on (when known), so a unit that has been running
                    // for hours before a restart is not held again
                    s.hold_until = s.episode_start.map(|e| e + power_on_hold_s);
                }
            }
            (Some(true), false) => {
                s.episode_start = None;
                if !ours {
                    s.turned_off_by_us = None;
                    s.hold_until = Some(ts + hold_s);
                }
            }
            (Some(true), true) => {
                let sp_changed = s.last_sp.zip(a.sp).is_some_and(|(l, n)| (l - n).abs() >= 0.5);
                let mode_changed = s.last_mode.as_deref().is_some_and(|m| m != a.hvac_mode);
                if (sp_changed || mode_changed) && !ours {
                    s.hold_until = Some(ts + hold_s);
                    s.manual_in_episode = true;
                    if night.is_some() {
                        s.manual_night = night;
                    }
                    if sp_changed {
                        s.person_sp = a.sp;
                    }
                    if mode_changed {
                        s.dry_by_us = false;
                    }
                }
            }
            (_, false) => {}
        }
        if pending_ours {
            s.pending = None;
        }
        s.last_on = Some(on);
        s.last_sp = a.sp;
        s.last_mode = Some(a.hvac_mode.clone());
    }

    /// One evaluation. Returns per-room targets and the intents to send.
    pub fn step(&mut self, o: &CoolingObservation) -> (Vec<CoolTarget>, Vec<CoolIntent>) {
        let ts = o.ts;
        let hm = time::kst_hour(ts);
        let a_now = anchored(hm);
        let quiet = safety::in_quiet_hours(ts);
        let mut targets = Vec::with_capacity(o.rooms.len());
        let mut intents = Vec::new();
        if self.st.rooms.len() < o.rooms.len() {
            self.st.rooms.resize(o.rooms.len(), CoolRoomState::default());
        }
        for (r, ro) in o.rooms.iter().enumerate() {
            let mut t = CoolTarget::default();
            let Some(a) = ro.aircon.as_ref() else {
                t.status = "no_aircon".into();
                targets.push(t);
                continue;
            };
            if !a.available {
                t.status = "unavailable".into();
                targets.push(t);
                continue;
            }
            // ---- sleep stage from the learned window (before tracking: manual changes at night)
            let mut stage = "awake";
            let mut remaining_night = 0.0;
            if let (Some((bed, wake)), Some(true)) = (ro.sleep_window, ro.sleeper_home) {
                let night_start = bed + self.p.night_delay_min / 60.0;
                let morning = wake - self.p.prewake_min / 60.0;
                if a_now >= night_start && a_now < morning {
                    stage = "night";
                    remaining_night = morning - a_now;
                } else if a_now >= morning && a_now < wake + 2.0 {
                    stage = if self.p.morning_return || a_now >= wake + 0.5 { "morning" } else { "night_hold" };
                }
            }
            let night_id = time::kst_day_index(ts - 14 * 3600);
            self.track(ts, r, a, (stage == "night").then_some(night_id));
            let on = is_on(&a.hvac_mode);
            // empty tracking (AUTO off-after-empty)
            {
                let s = &mut self.st.rooms[r];
                if on && ro.occupied == Some(false) && !ro.activity.on_human {
                    s.empty_since.get_or_insert(ts);
                } else {
                    s.empty_since = None;
                }
            }
            if !o.cooling_season {
                t.status = "off_season".into();
                targets.push(t);
                continue;
            }
            if !o.control_enabled || ro.permission == CoolPermission::Off {
                t.status = "disabled".into();
                t.setpoint = a.sp;
                targets.push(t);
                continue;
            }
            let s = self.st.rooms[r].clone();
            let p = &self.p;
            let night_ok = stage == "night" && s.manual_night != Some(night_id) && (remaining_night > p.min_night_h || s.night_applied == Some(night_id));
            let person_sp = s.person_sp.or(a.sp).unwrap_or(p.awake_sp);
            let rh = a.humidity.unwrap_or(55.0);
            let cur = a.current.unwrap_or(person_sp);
            let mut desired = person_sp;
            let mut why = String::from("사람 설정 유지");
            let deep = ro.sleep_window.is_some_and(|(bed, _)| a_now >= bed + p.deep_after_h);
            let off = if deep { p.sleep_deep_offset.max(p.sleep_early_offset) } else { p.sleep_early_offset };
            // never warmer than the sleep comfort band allows at this humidity (see `comfort`)
            let c = &p.comfort;
            let sleep_cap = (c.sleep_hi - c.sleep_k_rh * (rh - 55.0) - 0.3 + ro.comfort_offset).floor();
            let night_sp = (person_sp + off).min(sleep_cap);
            if on && stage == "night" && night_ok && off > 0.0 && night_sp > person_sp {
                desired = night_sp;
                why = format!("수면 중 +{:.0}°C (수면 쾌적 범위 안)", night_sp - person_sp);
            } else if on && stage == "night_hold" && s.night_applied == Some(night_id) {
                desired = a.sp.unwrap_or(person_sp).max(person_sp);
                why = "기상 후 복귀 대기".into();
            } else if on && stage == "awake" && p.drift && !s.manual_in_episode {
                let eff = p.comfort.awake_temp_for(p.comfort.pmv_efficient, rh, p.comfort.v_cool) + ro.comfort_offset;
                let long_on = s.episode_start.is_some_and(|e| (ts - e) as f64 >= p.drift_after_min * 60.0);
                if s.drift_applied || (long_on && cur <= a.sp.unwrap_or(person_sp) + 0.3 && person_sp + 1.0 <= eff.floor()) {
                    desired = person_sp + 1.0;
                    why = "쾌적 범위 안에서 +1°C (절약)".into();
                }
            }
            desired = desired.clamp(person_sp, p.max_sp.max(person_sp)).round();
            t.setpoint = Some(desired);
            t.mode = Some(a.hvac_mode.clone());
            t.stage = stage.into();
            t.reason = why;
            // ---- gates
            let gap_ok = s.last_cmd_ts.is_none_or(|l| ts - l >= safety::DEVICE_BUDGET_S);
            let hold = s.hold_until.is_some_and(|h| h > ts);
            let allowed = on && (a.on_by_person || (ro.permission == CoolPermission::Auto && s.on_by_us));
            t.status = if !on {
                "aircon_off".into()
            } else if hold {
                "manual_hold".into()
            } else if a.sp.is_some_and(|x| (x - desired).abs() < 0.5) {
                "applied".into()
            } else if quiet {
                "quiet_hours".into()
            } else {
                "waiting".into()
            };
            let push = |cmd: Command, reason: String, intents: &mut Vec<CoolIntent>, st: &mut CoolRoomState| {
                st.last_cmd_ts = Some(ts);
                st.pending = Some((ts, cmd.clone()));
                st.n_commands += 1;
                intents.push(CoolIntent { room: r, cmd, ts, reason, from_sp: a.sp, from_mode: a.hvac_mode.clone() });
            };
            if quiet || !gap_ok || hold {
                targets.push(t);
                continue;
            }
            let auto = ro.permission == CoolPermission::Auto;
            let st = &mut self.st.rooms[r];
            // 1. AUTO: off after the room has been empty
            if auto && on && st.empty_since.is_some_and(|e| (ts - e) as f64 >= p.off_after_empty_min * 60.0) {
                st.turned_off_by_us = Some((ts, a.sp.unwrap_or(person_sp), a.hvac_mode.clone()));
                push(Command::AirconHvacMode { mode: "off".into() }, format!("{}분 비어 있음 → 끔", p.off_after_empty_min), &mut intents, st);
                t.status = "commanded".into();
                targets.push(t);
                continue;
            }
            // 2. AUTO: pre-cool before arrival / bedtime (opt-in)
            if auto && !on && p.precool && o.t_out >= p.precool_outdoor_min && cur >= p.precool_room_min {
                let eta = o.arrival_eta.get(r).copied().flatten();
                let arrival_soon = eta.is_some_and(|e| e > ts && ((e - ts) as f64) <= p.precool_lead_min * 60.0) && ro.occupied == Some(false);
                let bed_soon = p.bed_precool
                    && ro.sleeper_home == Some(true)
                    && !ro.activity.on_human
                    && ro.sleep_window.is_some_and(|(bed, _)| a_now >= bed - p.precool_lead_min / 60.0 && a_now < bed);
                if arrival_soon || bed_soon {
                    push(
                        Command::AirconHvacMode { mode: "cool".into() },
                        if arrival_soon { "귀가 전 예냉".into() } else { "취침 전 예냉".into() },
                        &mut intents,
                        st,
                    );
                    t.status = "commanded".into();
                    targets.push(t);
                    continue;
                }
            }
            if !allowed {
                if on && !a.on_by_person && !auto {
                    t.status = "not_person_on".into();
                }
                targets.push(t);
                continue;
            }
            // 3. setpoint (the main intent); never below the safe minimum
            if a.sp.is_none_or(|x| (x - desired).abs() >= 0.5) && desired >= p.min_sp && desired <= p.max_sp.max(person_sp) {
                if stage == "night" && desired > person_sp {
                    st.night_applied = Some(night_id);
                }
                if stage == "awake" && desired > person_sp {
                    st.drift_applied = true;
                }
                if stage == "morning" {
                    st.morning_done = Some(night_id);
                }
                let v = desired as i32;
                push(Command::AirconSetTemp { value: v }, t.reason.clone(), &mut intents, st);
                t.status = "commanded".into();
                targets.push(t);
                continue;
            }
            // 4. dry mode while humid and at setpoint (awake)
            if p.dry_mode && stage != "night" {
                if a.hvac_mode == "cool" && rh >= p.rh_dry_on && cur <= desired + 0.3 {
                    st.dry_by_us = true;
                    push(Command::AirconHvacMode { mode: "dry".into() }, format!("습도 {rh:.0}% → 제습"), &mut intents, st);
                    t.status = "commanded".into();
                    targets.push(t);
                    continue;
                }
                if a.hvac_mode == "dry" && st.dry_by_us && (rh <= p.rh_dry_off || cur >= desired + 1.0) {
                    st.dry_by_us = false;
                    push(Command::AirconHvacMode { mode: "cool".into() }, "제습 → 냉방 복귀".into(), &mut intents, st);
                    t.status = "commanded".into();
                    targets.push(t);
                    continue;
                }
            }
            // 5. wind-free at night
            if p.wind_free_night && ro.has_wind_free {
                let wf = a.wind_free.unwrap_or(false);
                if stage == "night" && night_ok && !wf {
                    st.windfree_by_us = true;
                    push(Command::AirconPreset { preset: "windFree".into() }, "수면 중 무풍".into(), &mut intents, st);
                    t.status = "commanded".into();
                } else if stage != "night" && wf && st.windfree_by_us {
                    st.windfree_by_us = false;
                    push(Command::AirconPreset { preset: "none".into() }, "무풍 해제".into(), &mut intents, st);
                    t.status = "commanded".into();
                }
            }
            targets.push(t);
        }
        (targets, intents)
    }

    /// After the wall clock went back: event times later than `now` become `now` (holds keep
    /// their end).
    pub fn clamp_future(&mut self, now: i64) {
        let clamp = |t: &mut i64| *t = (*t).min(now);
        for s in &mut self.st.rooms {
            s.last_cmd_ts.iter_mut().chain(s.episode_start.iter_mut()).chain(s.empty_since.iter_mut()).for_each(clamp);
            if let Some((t, _)) = s.pending.as_mut() {
                clamp(t);
            }
        }
    }

    /// Commands that were not applied: forget the pending echo; the next step re-evaluates after
    /// the room budget (no immediate retry).
    pub fn feedback(&mut self, executed: &[(CoolIntent, Delivery)]) {
        for (c, d) in executed {
            if *d != Delivery::Applied
                && let Some(s) = self.st.rooms.get_mut(c.room)
            {
                s.pending = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> i64 {
        time::parse_kst(s).unwrap()
    }

    fn room(mode: &str, sp: f64, perm: CoolPermission) -> CoolRoomObs {
        CoolRoomObs {
            aircon: Some(AirconObs {
                available: true,
                hvac_mode: mode.into(),
                sp: Some(sp),
                current: Some(sp),
                humidity: Some(55.0),
                on_by_person: mode != "off",
                ..Default::default()
            }),
            permission: perm,
            sleep_window: Some((23.5, 31.0)),
            occupied: Some(true),
            sleeper_home: Some(true),
            ..Default::default()
        }
    }

    fn obs(t: i64, rooms: Vec<CoolRoomObs>) -> CoolingObservation {
        CoolingObservation {
            ts: t,
            t_out: 30.0,
            rh_out: 70.0,
            cooling_season: true,
            control_enabled: true,
            persons: vec![],
            arrival_eta: vec![None; rooms.len()],
            rooms,
        }
    }

    fn run(p: &mut CoolingPolicy, t: i64, rooms: Vec<CoolRoomObs>) -> Vec<CoolIntent> {
        p.step(&obs(t, rooms)).1
    }

    #[test]
    fn season_lock_and_permission_off() {
        let mut p = CoolingPolicy::new(CoolingParams::default(), 1);
        let t = ts("2026-07-20 00:30");
        let mut o = obs(t - 3600, vec![room("cool", 25.0, CoolPermission::Assist)]);
        p.step(&o);
        o.ts = t;
        o.cooling_season = false;
        assert!(p.step(&o).1.is_empty(), "never outside the cooling season");
        o.cooling_season = true;
        o.rooms[0].permission = CoolPermission::Off;
        assert!(p.step(&o).1.is_empty(), "room set to off");
        o.control_enabled = false;
        o.rooms[0].permission = CoolPermission::Assist;
        assert!(p.step(&o).1.is_empty(), "kill switch");
    }

    fn plain() -> CoolingParams {
        CoolingParams { drift: false, dry_mode: false, sleep_early_offset: 1.0, sleep_deep_offset: 1.0, ..Default::default() }
    }

    #[test]
    fn defaults_are_the_simulated_choice() {
        let d = CoolingParams::default();
        // ha-thermal cooling (summer study): assist with a comfort-capped night raise, one-time
        // drift and dry mode; no wind-free at night (beeps), no pre-cooling (costs energy)
        assert!(d.sleep_early_offset == 2.0 && d.morning_return && d.drift && d.dry_mode);
        assert!(!d.wind_free_night && !d.precool && !d.bed_precool);
        assert_eq!(d.min_sp, 22.0);
        assert_eq!(d.cooling_power_on_hold_min, 60.0);
    }

    #[test]
    fn night_raise_is_capped_by_sleep_comfort() {
        let mut p = CoolingPolicy::new(CoolingParams::default(), 1);
        let t0 = ts("2026-07-21 00:00");
        run(&mut p, t0 - 7200, vec![room("cool", 25.0, CoolPermission::Assist)]);
        // +2 would be 27, the sleep band at 55 % RH allows 26 (occupied = intake, offset 0)
        let i = run(&mut p, t0, vec![room("cool", 25.0, CoolPermission::Assist)]);
        assert!(matches!(i[0].cmd, Command::AirconSetTemp { value: 26 }), "{:?}", i[0].cmd);
        // a person who already sleeps warm (27) is left alone
        let mut p = CoolingPolicy::new(CoolingParams::default(), 1);
        run(&mut p, t0 - 7200, vec![room("cool", 27.0, CoolPermission::Assist)]);
        assert!(run(&mut p, t0, vec![room("cool", 27.0, CoolPermission::Assist)]).is_empty());
    }

    #[test]
    fn drift_once_while_awake_and_never_after_a_manual_change() {
        let mut p = CoolingPolicy::new(CoolingParams::default(), 1);
        let t0 = ts("2026-07-20 14:00");
        let mut r = room("cool", 24.0, CoolPermission::Assist);
        r.sleep_window = None;
        run(&mut p, t0, vec![r.clone()]);
        let mut cmds = Vec::new();
        let mut sp = 24.0;
        for k in 1..240 {
            let mut x = r.clone();
            x.aircon.as_mut().unwrap().sp = Some(sp);
            for i in run(&mut p, t0 + k * 60, vec![x]) {
                if let Command::AirconSetTemp { value } = i.cmd {
                    sp = value as f64;
                    cmds.push((k, value));
                }
            }
        }
        assert_eq!(cmds, vec![(60, 25)], "one +1 C after an hour");
        // the person lowers it again -> stays
        let mut x = r.clone();
        x.aircon.as_mut().unwrap().sp = Some(24.0);
        x.aircon.as_mut().unwrap().change_origin = Some(Origin::Human);
        run(&mut p, t0 + 240 * 60, vec![x]);
        for k in 241..600 {
            let mut x = r.clone();
            x.aircon.as_mut().unwrap().sp = Some(24.0);
            assert!(run(&mut p, t0 + k * 60, vec![x]).is_empty());
        }
    }

    #[test]
    fn sleep_curve_timing_and_one_command_each() {
        let mut p = CoolingPolicy::new(plain(), 1);
        let mut out = Vec::new();
        // person turns the aircon on at 22:00 with 25 C; bed 23:30, wake 07:00
        let mut t = ts("2026-07-20 22:00");
        let end = ts("2026-07-21 09:00");
        let mut sp = 25.0;
        while t < end {
            let mut r = room("cool", sp, CoolPermission::Assist);
            r.aircon.as_mut().unwrap().sp = Some(sp);
            for i in run(&mut p, t, vec![r]) {
                if let Command::AirconSetTemp { value } = i.cmd {
                    sp = value as f64;
                    out.push((time::fmt_kst(t), value));
                }
            }
            t += 60;
        }
        assert_eq!(out, vec![("2026-07-21 00:00".to_string(), 26), ("2026-07-21 06:30".to_string(), 25)], "{out:?}");
    }

    #[test]
    fn assist_never_powers_on_or_off() {
        let pr = CoolingParams { precool: true, bed_precool: true, ..Default::default() };
        let mut p = CoolingPolicy::new(pr, 1);
        let mut t = ts("2026-07-20 12:00");
        for _ in 0..600 {
            let mut r = room("off", 26.0, CoolPermission::Assist);
            r.occupied = Some(false);
            r.aircon.as_mut().unwrap().current = Some(31.0);
            let mut o = obs(t, vec![r]);
            o.arrival_eta = vec![Some(t + 600)];
            o.t_out = 34.0;
            assert!(p.step(&o).1.iter().all(|i| !matches!(i.cmd, Command::AirconHvacMode { .. })));
            t += 60;
        }
        // and does not switch off an empty room either
        let mut p = CoolingPolicy::new(CoolingParams::default(), 1);
        let mut t = ts("2026-07-20 12:00");
        for _ in 0..300 {
            let mut r = room("cool", 26.0, CoolPermission::Assist);
            r.occupied = Some(false);
            assert!(run(&mut p, t, vec![r]).iter().all(|i| !matches!(i.cmd, Command::AirconHvacMode { .. })));
            t += 60;
        }
    }

    #[test]
    fn manual_change_holds_and_becomes_reference() {
        let mut p = CoolingPolicy::new(plain(), 1);
        let t0 = ts("2026-07-21 00:00");
        run(&mut p, t0 - 7200, vec![room("cool", 25.0, CoolPermission::Assist)]);
        let i = run(&mut p, t0, vec![room("cool", 25.0, CoolPermission::Assist)]);
        assert_eq!(i.len(), 1, "night +1");
        run(&mut p, t0 + 60, vec![room("cool", 26.0, CoolPermission::Assist)]);
        // the person lowers to 24 at 00:20
        let mut r = room("cool", 24.0, CoolPermission::Assist);
        r.aircon.as_mut().unwrap().change_origin = Some(Origin::Human);
        assert!(run(&mut p, t0 + 1200, vec![r]).is_empty());
        assert_eq!(p.st.rooms[0].person_sp, Some(24.0));
        // the person's night choice stands: no more commands that night (no raise, no morning
        // return because the reference is already the current setpoint)
        let mut t = t0 + 1260;
        while t < ts("2026-07-21 10:00") {
            assert!(run(&mut p, t, vec![room("cool", 24.0, CoolPermission::Assist)]).is_empty(), "{}", time::fmt_kst(t));
            t += 60;
        }
        // the next night starts again from the (new) reference
        assert_eq!(p.st.rooms[0].person_sp, Some(24.0));
    }

    #[test]
    fn auto_off_after_empty_and_precool_default_off() {
        let pr = CoolingParams::default();
        assert!(!pr.precool && !pr.bed_precool, "pre-cooling is opt-in");
        let mut p = CoolingPolicy::new(pr, 1);
        let t0 = ts("2026-07-20 14:00");
        let mut got = None;
        let running = |occupied: bool| {
            let mut r = room("cool", 26.0, CoolPermission::Auto);
            r.occupied = Some(occupied);
            if let Some(a) = r.aircon.as_mut() {
                a.on_since = Some(t0 - 7200);
            }
            r
        };
        for k in 0..60 {
            let o = obs(t0 + k * 60, vec![running(k < 5)]);
            for i in p.step(&o).1 {
                if matches!(&i.cmd, Command::AirconHvacMode { mode } if mode == "off") {
                    got.get_or_insert(k);
                }
            }
        }
        assert_eq!(got, None, "default waits 60 min");
        let pr = CoolingParams { off_after_empty_min: 30.0, ..Default::default() };
        let mut p = CoolingPolicy::new(pr, 1);
        for k in 0..60 {
            for i in p.step(&obs(t0 + k * 60, vec![running(k < 5)])).1 {
                if matches!(&i.cmd, Command::AirconHvacMode { mode } if mode == "off") {
                    got.get_or_insert(k);
                }
            }
        }
        assert_eq!(got, Some(35), "off 30 min after the room became empty");
        // no pre-cool by default even in AUTO
        let mut p = CoolingPolicy::new(CoolingParams::default(), 1);
        for k in 0..120 {
            let mut r = room("off", 26.0, CoolPermission::Auto);
            r.occupied = Some(false);
            r.aircon.as_mut().unwrap().current = Some(31.0);
            let mut o = obs(t0 + k * 60, vec![r]);
            o.t_out = 34.0;
            o.arrival_eta = vec![Some(t0 + 1800)];
            assert!(p.step(&o).1.is_empty());
        }
    }

    #[test]
    fn quiet_hours_defer_and_short_nights_skip() {
        let mut p = CoolingPolicy::new(plain(), 1);
        // bed estimate 01:30 -> night change due 02:00 is in quiet hours; at 05:00 only 1.5 h remain
        let mut t = ts("2026-07-21 00:30");
        let mut cmds = 0;
        while t < ts("2026-07-21 09:00") {
            let mut r = room("cool", 25.0, CoolPermission::Assist);
            r.sleep_window = Some((25.5, 31.0));
            let o = obs(t, vec![r]);
            let i = p.step(&o).1;
            for x in &i {
                let h = time::kst_hour(t);
                assert!(!safety::in_quiet_hour_of_day(h), "command in quiet hours");
                let _ = x;
            }
            cmds += i.len();
            t += 60;
        }
        assert_eq!(cmds, 0, "a night change leaving < 1.5 h is skipped");
    }

    #[test]
    fn auto_never_switches_off_while_presence_is_unknown() {
        let mut p = CoolingPolicy::new(CoolingParams { off_after_empty_min: 30.0, ..Default::default() }, 1);
        let t0 = ts("2026-07-20 14:00");
        for k in 0..240 {
            let mut r = room("cool", 26.0, CoolPermission::Auto);
            r.occupied = None;
            if let Some(a) = r.aircon.as_mut() {
                a.on_since = Some(t0 - 7200);
            }
            assert!(run(&mut p, t0 + k * 60, vec![r]).iter().all(|i| !matches!(&i.cmd, Command::AirconHvacMode { mode } if mode == "off")));
        }
    }

    /// Regression: a person switching the aircon on right after bed time got the night raise
    /// within minutes. The switch-on is a manual change: the room holds for
    /// `cooling_power_on_hold_min`, then ASSIST resumes its gentle steps.
    #[test]
    fn switch_on_by_a_person_holds_then_assist_resumes() {
        for origin in [Some(Origin::Human), None] {
            let mut p = CoolingPolicy::new(CoolingParams::default(), 1);
            let t0 = ts("2026-07-20 23:55");
            let mut first = None;
            for k in 0..180 {
                let on = k >= 1;
                let mut r = room(if on { "cool" } else { "off" }, 24.0, CoolPermission::Assist);
                r.sleep_window = Some((23.0, 31.0));
                if let Some(a) = r.aircon.as_mut() {
                    a.current = Some(27.0);
                    a.change_origin = if k == 1 { origin } else { None };
                }
                for i in run(&mut p, t0 + k * 60, vec![r]) {
                    first.get_or_insert((k, i.cmd));
                }
            }
            let (k, cmd) = first.expect("ASSIST resumes after the hold");
            assert_eq!(k, 61, "first command one hour after the 23:56 switch-on ({origin:?})");
            assert_eq!(cmd, Command::AirconSetTemp { value: 26 }, "then the night raise resumes");
        }
    }

    #[test]
    fn intents_carry_the_state_they_were_decided_on() {
        let mut p = CoolingPolicy::new(plain(), 1);
        let t0 = ts("2026-07-21 00:00");
        run(&mut p, t0 - 7200, vec![room("cool", 25.0, CoolPermission::Assist)]);
        let i = run(&mut p, t0, vec![room("cool", 25.0, CoolPermission::Assist)]);
        assert_eq!((i[0].from_sp, i[0].from_mode.as_str()), (Some(25.0), "cool"));
    }

    #[test]
    fn a_backward_clock_jump_does_not_block_until_real_time_catches_up() {
        let mut p = CoolingPolicy::new(plain(), 1);
        let now = ts("2026-07-21 00:00");
        p.st.rooms[0].last_cmd_ts = Some(now + 3600);
        p.st.rooms[0].hold_until = Some(now + 7200);
        p.clamp_future(now);
        assert_eq!((p.st.rooms[0].last_cmd_ts, p.st.rooms[0].hold_until), (Some(now), Some(now + 7200)));
    }
}
