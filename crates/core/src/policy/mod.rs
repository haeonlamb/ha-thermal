//! Controller policies shared by the simulator and the Home Assistant service.
//!
//! A policy is a deterministic state machine: it is fed an [`Observation`] (what Home Assistant
//! shows at time `ts`) and returns per-room targets/diagnostics and command [`Intent`]s. It never
//! talks to devices. The simulator feeds it simulated observations once per minute; the service
//! feeds it live observations on every minute tick and on relevant state changes. All internal
//! timing is timestamp based and every periodic action is guarded per minute/day, so calling
//! `step` more than once per minute gives the same commands as calling it once.

#![warn(missing_docs)]

pub mod heating;
pub mod learn;

use serde::{Deserialize, Serialize};

/// Presence of one person as the policy sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Presence {
    /// At home.
    Home,
    /// Not at home.
    Away,
    /// No usable signal: rooms that depend on this person do nothing.
    #[default]
    Unknown,
}

/// Presence of one person at the time of the observation.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct PersonObs {
    /// Home / away / unknown.
    pub state: Presence,
    /// signals fresh enough to act on whole-house decisions
    pub trusted: bool,
}

/// Who changed a device value (from the Home Assistant context when available).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// our own call_service (context id matched, or the echo of a pending command)
    Ours,
    /// a person: context with user_id, or a device-side change without parent (wall pad)
    Human,
    /// another automation/script (context.parent_id set)
    Automation,
    /// no context information (simulation / history replay) -> value heuristic
    #[default]
    Unknown,
}

/// State of a floor-heating thermostat.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct HeaterObs {
    /// hvac mode heat (false = off)
    pub heat: bool,
    /// wall-pad away (외출) preset
    pub away: bool,
    /// setpoint as Home Assistant reports it (10 while in away)
    pub sp: i32,
    /// setpoint the controller keeps internally (the pre-away value while in away when known)
    pub sp_raw: i32,
}

impl HeaterObs {
    /// Heater state with the internal setpoint equal to the reported one.
    pub fn simple(heat: bool, away: bool, sp: i32) -> Self {
        HeaterObs { heat, away, sp, sp_raw: sp }
    }
}

/// Activity in a room (lights, PC, TV) at the time of the observation.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct ActivityObs {
    /// any activity entity on (as HA shows it)
    pub on_any: bool,
    /// any activity entity on whose change was not made by an automation
    pub on_human: bool,
    /// the activity that is on was switched on by an automation only
    pub auto_only: bool,
    /// exact last time activity was on (from `last_changed`); None = let the policy track it
    pub last_on_any: Option<i64>,
    /// Exact last time human (non-automation) activity was on, unix seconds; None = let the policy track it.
    pub last_on_human: Option<i64>,
    /// most recent off->on transition of a wake-signal entity (human), for the learner
    pub last_wake_on: Option<i64>,
    /// earliest still-on human activity started at (continuous on-age), for the learner
    pub on_since_human: Option<i64>,
    /// number of activity entities with a known state
    pub n_known: usize,
}

/// Everything the policy needs to know about one room.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoomObs {
    /// None = heater entity unavailable
    pub heater: Option<HeaterObs>,
    /// heater thermostat reading (1 C), None = unavailable
    pub reading: Option<i32>,
    /// Room activity (see [`ActivityObs`]).
    pub activity: ActivityObs,
    /// room aircon is running (not off) -> heating blocked (mutual exclusion)
    pub aircon_on: bool,
    /// origin of the last setpoint change since the previous step (if known)
    pub sp_origin: Option<Origin>,
    /// the room may be commanded (per-room switch); false = observe only
    pub enabled: bool,
}

/// What Home Assistant shows at one moment, as the policy consumes it (built identically by the simulator and the service).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Observation {
    /// Time of the observation (unix seconds).
    pub ts: i64,
    /// outdoor temperature (NaN = unknown)
    pub t_out: f64,
    /// wind speed km/h (NaN = unknown)
    pub wind_kmh: f64,
    /// heating season resolved (season lock)
    pub heating_season: bool,
    /// kill switch on and not in a safety stop
    pub control_enabled: bool,
    /// in config person order
    pub persons: Vec<PersonObs>,
    /// in config room order
    pub rooms: Vec<RoomObs>,
}

/// What the policy wants to do to a heater.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntentKind {
    /// Set the setpoint to this value (°C, exactly 1 °C from the current one).
    SetTemp(i32),
    /// Switch the heater to the away preset (whole house empty).
    AwayOn,
    /// Leave the away preset (someone came home).
    AwayOff,
}

/// A command the policy wants sent. `sec` is the policy's own pacing hint (seconds after `ts`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Intent {
    /// Room index (config order).
    pub room: usize,
    /// The requested change.
    pub kind: IntentKind,
    /// Time of the decision (unix seconds).
    pub ts: i64,
    /// Pacing hint: seconds after `ts` the simulator applies the command (the queue paces on its own).
    pub sec: i64,
    /// setpoint the policy saw when deciding (for the guard's 1 C step check)
    pub from_sp: Option<i32>,
    /// Set-temperature steps: since when (unix seconds) the room's target has been the one this
    /// step moves toward (the guard's dwell rule); None for away entry/exit.
    pub target_since: Option<i64>,
    /// Short reason (occupancy and sleep stage) for logs.
    pub reason: String,
}

/// What became of an intent in the command queue (fed back to the policy).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// Sent and confirmed by the device state (or, in observation mode, assumed).
    Applied,
    /// Sent, but the new state did not appear within the verification time (no retry).
    Unverified,
    /// Not sent: the command guard or the queue's stale-decision check refused it.
    Rejected(String),
}
