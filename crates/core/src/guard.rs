//! The rules every device command must pass, as one pure function.
//!
//! The policy already respects these rules; the command queue re-checks them against the live
//! state right before sending (defence in depth), and the simulator counts violations (must be 0).
//! Bus spacing and the away-exit settle time are the only rules that delay instead of rejecting.

#![warn(missing_docs)]

use crate::safety;
use crate::season::Mode;
use serde::{Deserialize, Serialize};

/// A device command, as the queue sends it and the guard checks it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Command {
    /// Set the floor-heating thermostat setpoint.
    HeaterSetTemp {
        /// New setpoint (°C, integer; must be exactly 1 °C from the current one).
        value: i32,
    },
    /// Put the heater into the wall-pad away (외출) preset.
    HeaterAwayOn,
    /// Take the heater out of the away preset (the wall pad restores the previous setpoint).
    HeaterAwayOff,
    /// Set an aircon setpoint.
    AirconSetTemp {
        /// New setpoint (°C, integer).
        value: i32,
    },
    /// cool / dry / fan_only / auto / off
    AirconHvacMode {
        /// Target HVAC mode.
        mode: String,
    },
    /// Set an aircon preset (or toggle the room's wind-free switch).
    AirconPreset {
        /// Preset name ("none" = off).
        preset: String,
    },
    /// Set the aircon fan mode.
    AirconFanMode {
        /// Fan mode name.
        fan: String,
    },
}

impl Command {
    /// Whether this command goes to a floor-heating thermostat (wall-pad bus).
    pub fn is_heater(&self) -> bool {
        matches!(self, Command::HeaterSetTemp { .. } | Command::HeaterAwayOn | Command::HeaterAwayOff)
    }
    /// Short English label for logs and the timeline.
    pub fn label(&self) -> String {
        match self {
            Command::HeaterSetTemp { value } => format!("heater set {value}"),
            Command::HeaterAwayOn => "heater away on".into(),
            Command::HeaterAwayOff => "heater away off".into(),
            Command::AirconSetTemp { value } => format!("aircon set {value}"),
            Command::AirconHvacMode { mode } => format!("aircon mode {mode}"),
            Command::AirconPreset { preset } => format!("aircon preset {preset}"),
            Command::AirconFanMode { fan } => format!("aircon fan {fan}"),
        }
    }
}

/// Per-room cooling permission chosen by the owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CoolPermission {
    /// The room's aircon is never touched.
    Off,
    /// only adjust an aircon a person turned on; never on/off
    #[default]
    Assist,
    /// may also turn on (pre-cool) and off (room empty)
    Auto,
}

/// Tunable limits of [`check`]. The pacing and quiet-hour rules are not tunable: they come from
/// [`crate::safety`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GuardCfg {
    /// Lazy rule margin (°C): a heater setpoint changes only if the reading <= max(old, new) + margin.
    pub lazy_margin: f64,
    /// circuit breaker: commands per rolling hour (all devices)
    pub max_per_hour: usize,
    /// Allowed heater setpoints (°C, inclusive); outside only a step back toward the range is allowed.
    pub heater_bounds: (i32, i32),
    /// Allowed aircon setpoints (°C, inclusive).
    pub aircon_bounds: (i32, i32),
}

impl Default for GuardCfg {
    fn default() -> Self {
        GuardCfg { lazy_margin: 1.0, max_per_hour: 12, heater_bounds: (16, 25), aircon_bounds: (22, 30) }
    }
}

/// Live device state as the queue sees it right before sending.
#[derive(Debug, Clone, Default)]
pub struct LiveDevice {
    /// The entity is available and Home Assistant is connected.
    pub available: bool,
    /// heater: "heat"/"off"; aircon: hvac mode
    pub mode: String,
    /// Current preset (`preset_mode` attribute).
    pub preset: Option<String>,
    /// Current setpoint (°C).
    pub sp: Option<f64>,
    /// Current temperature reading (°C).
    pub reading: Option<f64>,
}

/// Everything besides the device state the rules depend on.
#[derive(Debug, Clone, Default)]
pub struct GuardCtx {
    /// Time of the check (unix seconds).
    pub now: i64,
    /// Resolved season (heater commands need heating, aircon commands cooling).
    pub season: Mode,
    /// Master switch (`switch.smart_heating_enabled`).
    pub kill_switch_on: bool,
    /// A latched safety stop blocks every command.
    pub safety_stop: bool,
    /// The room's heating switch.
    pub room_enabled: bool,
    /// The room's cooling mode (off / assist / auto).
    pub cool_permission: CoolPermission,
    /// last command actually sent to this device
    pub last_device_cmd: Option<i64>,
    /// last command sent on this bus
    pub last_bus_cmd: Option<i64>,
    /// Commands sent in the last hour (all devices), for the circuit breaker.
    pub cmds_last_hour: usize,
    /// manual hold end for this device (policy and/or detected human change)
    pub hold_until: Option<i64>,
    /// the room's aircon runs (blocks heater raises) / the room's heater heats (blocks aircon on)
    pub other_device_active: bool,
    /// the aircon was switched on by a person (assist may only touch those)
    pub aircon_on_by_person: bool,
    /// heater set-temperature commands: since when (unix seconds) the room's target has been
    /// the one this step moves toward (dwell rule; None = unknown -> rejected)
    pub target_since: Option<i64>,
}

/// Outcome of [`check`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Verdict {
    /// Send now.
    Allow,
    /// wait this many seconds, then re-check
    Wait {
        /// Seconds until the command may be sent.
        seconds: i64,
    },
    /// Do not send; the reason is logged.
    Reject {
        /// Machine-readable reason (e.g. "quiet_hours", "room_budget", "lazy").
        why: String,
    },
}

fn reject(s: &str) -> Verdict {
    Verdict::Reject { why: s.into() }
}

/// Check one command against every rule. Two rules delay instead of rejecting: bus spacing and
/// the settle time between an away entry and its exit.
pub fn check(cfg: &GuardCfg, cmd: &Command, live: &LiveDevice, ctx: &GuardCtx) -> Verdict {
    let rejected = gates(cfg, cmd, live, ctx).or_else(|| budget(cmd, ctx)).or_else(|| match cmd {
        Command::HeaterSetTemp { value } => heater_set_temp(cfg, *value, live, ctx),
        Command::HeaterAwayOn => (!heating(live) || live.sp.is_none() || in_away(live)).then_some("not_applicable"),
        Command::HeaterAwayOff => (!heating(live) || !in_away(live)).then_some("not_applicable"),
        Command::AirconSetTemp { value } => aircon_set_temp(cfg, *value, live, ctx),
        Command::AirconHvacMode { mode } => aircon_mode(mode, live, ctx),
        Command::AirconPreset { .. } | Command::AirconFanMode { .. } => aircon_running_and_allowed(live, ctx),
    });
    match rejected {
        Some(why) => reject(why),
        None => wait(cmd, ctx),
    }
}

/// Rules that do not depend on the command details: switches, safety stop, availability,
/// circuit breaker, hold, season lock, per-room permission, quiet hours.
fn gates(cfg: &GuardCfg, cmd: &Command, live: &LiveDevice, ctx: &GuardCtx) -> Option<&'static str> {
    let heater = cmd.is_heater();
    if !ctx.kill_switch_on {
        Some("kill_switch_off")
    } else if ctx.safety_stop {
        Some("safety_stop")
    } else if !live.available {
        Some("unavailable")
    } else if ctx.cmds_last_hour >= cfg.max_per_hour {
        Some("rate_limit")
    } else if ctx.hold_until.is_some_and(|h| h > ctx.now) {
        Some("manual_hold")
    } else if !matches!((heater, ctx.season), (true, Mode::Heating) | (false, Mode::Cooling)) {
        Some("season")
    } else if (heater && !ctx.room_enabled) || (!heater && ctx.cool_permission == CoolPermission::Off) {
        Some("room_disabled")
    } else if safety::in_quiet_hours(ctx.now) {
        Some("quiet_hours")
    } else {
        None
    }
}

/// Per-device budget; the away exit is exempt (arrival comfort) and waits for its settle time instead.
fn budget(cmd: &Command, ctx: &GuardCtx) -> Option<&'static str> {
    let exempt = matches!(cmd, Command::HeaterAwayOff);
    (!exempt && ctx.last_device_cmd.is_some_and(|t| ctx.now - t < safety::DEVICE_BUDGET_S)).then_some("room_budget")
}

fn heating(live: &LiveDevice) -> bool {
    live.mode == "heat"
}

fn in_away(live: &LiveDevice) -> bool {
    live.preset.as_deref() == Some("away") || live.sp.is_some_and(|s| s <= 10.0)
}

fn heater_set_temp(cfg: &GuardCfg, value: i32, live: &LiveDevice, ctx: &GuardCtx) -> Option<&'static str> {
    if !heating(live) {
        return Some("not_heat_mode");
    }
    let Some(sp) = live.sp else { return Some("no_setpoint") };
    if in_away(live) {
        return Some("away");
    }
    if ctx.target_since.is_none_or(|t| ctx.now - t < safety::MIN_TARGET_DWELL_S) {
        return Some("dwell");
    }
    let v = value as f64;
    if (v - sp).abs() != 1.0 {
        return Some("not_one_step");
    }
    let (lo, hi) = cfg.heater_bounds;
    let toward = (sp > hi as f64 && v < sp) || (sp < lo as f64 && v > sp);
    if !(lo..=hi).contains(&value) && !toward {
        return Some("out_of_bounds");
    }
    if v > sp && ctx.other_device_active {
        return Some("aircon_on");
    }
    let Some(cur) = live.reading else { return Some("no_reading") };
    (cur > sp.max(v) + cfg.lazy_margin).then_some("lazy")
}

fn aircon_running_and_allowed(live: &LiveDevice, ctx: &GuardCtx) -> Option<&'static str> {
    if live.mode == "off" {
        Some("aircon_off")
    } else if ctx.cool_permission == CoolPermission::Assist && !ctx.aircon_on_by_person {
        Some("not_turned_on_by_person")
    } else {
        None
    }
}

fn aircon_set_temp(cfg: &GuardCfg, value: i32, live: &LiveDevice, ctx: &GuardCtx) -> Option<&'static str> {
    if let Some(why) = aircon_running_and_allowed(live, ctx) {
        return Some(why);
    }
    let (lo, hi) = cfg.aircon_bounds;
    if !(lo..=hi).contains(&value) {
        return Some("out_of_bounds");
    }
    live.sp.is_some_and(|s| (s - value as f64).abs() < 0.5).then_some("no_change")
}

fn aircon_mode(mode: &str, live: &LiveDevice, ctx: &GuardCtx) -> Option<&'static str> {
    let on_now = live.mode != "off";
    let to_on = mode != "off";
    let why = match ctx.cool_permission {
        // assist never switches an aircon on or off; only cool <-> dry while running
        CoolPermission::Assist if !on_now || !to_on => Some("assist_no_power"),
        CoolPermission::Assist if !ctx.aircon_on_by_person => Some("not_turned_on_by_person"),
        CoolPermission::Assist if !matches!(mode, "cool" | "dry") => Some("mode_not_allowed"),
        CoolPermission::Auto if !matches!(mode, "cool" | "dry" | "off" | "fan_only") => Some("mode_not_allowed"),
        CoolPermission::Auto if to_on && ctx.other_device_active => Some("heater_on"),
        CoolPermission::Off => Some("room_disabled"),
        _ => None,
    };
    why.or_else(|| (live.mode == mode).then_some("no_change"))
}

/// The delaying rules: bus spacing, and the away exit's settle time after the away entry.
fn wait(cmd: &Command, ctx: &GuardCtx) -> Verdict {
    let bus = ctx.last_bus_cmd.map_or(0, |t| safety::BUS_SPACING_S - (ctx.now - t));
    let settle = match cmd {
        Command::HeaterAwayOff => ctx.last_device_cmd.map_or(0, |t| safety::AWAY_EXIT_SETTLE_S - (ctx.now - t)),
        _ => 0,
    };
    match bus.max(settle) {
        s if s > 0 => Verdict::Wait { seconds: s },
        _ => Verdict::Allow,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::parse_kst;

    fn heater(sp: f64, cur: f64) -> LiveDevice {
        LiveDevice { available: true, mode: "heat".into(), preset: Some("none".into()), sp: Some(sp), reading: Some(cur) }
    }
    fn ctx(now: &str) -> GuardCtx {
        let now = parse_kst(now).unwrap_or_default();
        GuardCtx { now, season: Mode::Heating, kill_switch_on: true, room_enabled: true, target_since: Some(now - 3600), ..Default::default() }
    }
    fn why(v: Verdict) -> String {
        match v {
            Verdict::Reject { why } => why,
            Verdict::Wait { seconds } => format!("wait{seconds}"),
            Verdict::Allow => "allow".into(),
        }
    }

    #[test]
    fn heater_rules() {
        let g = GuardCfg::default();
        let c = ctx("2026-12-01 21:00");
        let up = Command::HeaterSetTemp { value: 21 };
        assert_eq!(check(&g, &up, &heater(20.0, 20.0), &c), Verdict::Allow);
        // integer 1 C steps only
        assert_eq!(why(check(&g, &Command::HeaterSetTemp { value: 22 }, &heater(20.0, 20.0), &c)), "not_one_step");
        // lazy rule: reading 23 > max(20,21)+1
        assert_eq!(why(check(&g, &up, &heater(20.0, 23.0), &c)), "lazy");
        assert_eq!(check(&g, &up, &heater(20.0, 22.0), &c), Verdict::Allow);
        // quiet hours
        assert_eq!(why(check(&g, &up, &heater(20.0, 20.0), &ctx("2026-12-01 03:00"))), "quiet_hours");
        assert_eq!(check(&g, &up, &heater(20.0, 20.0), &ctx("2026-12-01 05:00")), Verdict::Allow);
        // season lock: no heating commands in cooling or neutral mode
        let mut s = c.clone();
        s.season = Mode::Cooling;
        assert_eq!(why(check(&g, &up, &heater(20.0, 20.0), &s)), "season");
        s.season = Mode::Neutral;
        assert_eq!(why(check(&g, &up, &heater(20.0, 20.0), &s)), "season");
        // kill switch, room switch, safety stop
        let mut k = c.clone();
        k.kill_switch_on = false;
        assert_eq!(why(check(&g, &up, &heater(20.0, 20.0), &k)), "kill_switch_off");
        let mut k = c.clone();
        k.room_enabled = false;
        assert_eq!(why(check(&g, &up, &heater(20.0, 20.0), &k)), "room_disabled");
        let mut k = c.clone();
        k.safety_stop = true;
        assert_eq!(why(check(&g, &up, &heater(20.0, 20.0), &k)), "safety_stop");
        // budget per room and spacing per bus
        let mut b = c.clone();
        b.last_device_cmd = Some(c.now - 1799);
        assert_eq!(why(check(&g, &up, &heater(20.0, 20.0), &b)), "room_budget");
        b.last_device_cmd = Some(c.now - 1800);
        b.last_bus_cmd = Some(c.now - 5);
        assert_eq!(why(check(&g, &up, &heater(20.0, 20.0), &b)), "wait10");
        // manual hold
        let mut h = c.clone();
        h.hold_until = Some(c.now + 60);
        assert_eq!(why(check(&g, &up, &heater(20.0, 20.0), &h)), "manual_hold");
        // respect a person's wall-pad away: never set a temperature on it
        let mut away = heater(10.0, 18.0);
        away.preset = Some("away".into());
        assert_eq!(why(check(&g, &Command::HeaterSetTemp { value: 11 }, &away, &c)), "away");
        // unavailable heater
        let mut u = heater(20.0, 20.0);
        u.available = false;
        assert_eq!(why(check(&g, &up, &u, &c)), "unavailable");
        // mutual exclusion: no raise while the room aircon runs
        let mut m = c.clone();
        m.other_device_active = true;
        assert_eq!(why(check(&g, &up, &heater(20.0, 20.0), &m)), "aircon_on");
        // out of bounds unless moving back toward the bounds
        assert_eq!(why(check(&g, &Command::HeaterSetTemp { value: 26 }, &heater(25.0, 20.0), &c)), "out_of_bounds");
        assert_eq!(check(&g, &Command::HeaterSetTemp { value: 26 }, &heater(27.0, 20.0), &c), Verdict::Allow);
        // away entry is not exempt from the room budget
        let mut a = c.clone();
        a.last_device_cmd = Some(c.now - 60);
        assert_eq!(why(check(&g, &Command::HeaterAwayOn, &heater(20.0, 20.0), &a)), "room_budget");
    }

    #[test]
    fn target_dwell_is_enforced_whatever_the_parameters() {
        let g = GuardCfg::default();
        let up = Command::HeaterSetTemp { value: 21 };
        let mut c = ctx("2026-12-01 21:00");
        c.target_since = Some(c.now - safety::MIN_TARGET_DWELL_S + 1);
        assert_eq!(why(check(&g, &up, &heater(20.0, 20.0), &c)), "dwell");
        c.target_since = None;
        assert_eq!(why(check(&g, &up, &heater(20.0, 20.0), &c)), "dwell", "unknown dwell is not assumed stable");
        c.target_since = Some(c.now - safety::MIN_TARGET_DWELL_S);
        assert_eq!(check(&g, &up, &heater(20.0, 20.0), &c), Verdict::Allow);
    }

    #[test]
    fn away_exit_is_budget_exempt_but_waits_ten_minutes_after_entry() {
        let g = GuardCfg::default();
        let mut away = heater(10.0, 18.0);
        away.preset = Some("away".into());
        let mut c = ctx("2026-12-01 18:00");
        c.last_device_cmd = Some(c.now - 60);
        assert_eq!(check(&g, &Command::HeaterAwayOff, &away, &c), Verdict::Wait { seconds: safety::AWAY_EXIT_SETTLE_S - 60 });
        c.last_device_cmd = Some(c.now - safety::AWAY_EXIT_SETTLE_S);
        assert_eq!(check(&g, &Command::HeaterAwayOff, &away, &c), Verdict::Allow, "well inside the 30-min budget");
        // bus spacing still applies to the exit
        c.last_bus_cmd = Some(c.now - 5);
        assert_eq!(why(check(&g, &Command::HeaterAwayOff, &away, &c)), "wait10");
    }

    #[test]
    fn aircon_rules() {
        let g = GuardCfg::default();
        let mut c = ctx("2026-07-20 23:30");
        c.season = Mode::Cooling;
        c.cool_permission = CoolPermission::Assist;
        c.aircon_on_by_person = true;
        let on = LiveDevice { available: true, mode: "cool".into(), sp: Some(25.0), reading: Some(27.0), ..Default::default() };
        let off = LiveDevice { mode: "off".into(), ..on.clone() };
        assert_eq!(check(&g, &Command::AirconSetTemp { value: 26 }, &on, &c), Verdict::Allow);
        // assist never powers an aircon on or off
        assert_eq!(why(check(&g, &Command::AirconHvacMode { mode: "cool".into() }, &off, &c)), "assist_no_power");
        assert_eq!(why(check(&g, &Command::AirconHvacMode { mode: "off".into() }, &on, &c)), "assist_no_power");
        assert_eq!(check(&g, &Command::AirconHvacMode { mode: "dry".into() }, &on, &c), Verdict::Allow);
        assert_eq!(why(check(&g, &Command::AirconSetTemp { value: 26 }, &off, &c)), "aircon_off");
        // assist only touches aircons a person turned on
        let mut np = c.clone();
        np.aircon_on_by_person = false;
        assert_eq!(why(check(&g, &Command::AirconSetTemp { value: 26 }, &on, &np)), "not_turned_on_by_person");
        // auto may power on, but never in the heating season
        let mut a = c.clone();
        a.cool_permission = CoolPermission::Auto;
        assert_eq!(check(&g, &Command::AirconHvacMode { mode: "cool".into() }, &off, &a), Verdict::Allow);
        a.season = Mode::Heating;
        assert_eq!(why(check(&g, &Command::AirconHvacMode { mode: "cool".into() }, &off, &a)), "season");
        // room set to off
        let mut o = c.clone();
        o.cool_permission = CoolPermission::Off;
        assert_eq!(why(check(&g, &Command::AirconSetTemp { value: 26 }, &on, &o)), "room_disabled");
        // bounds
        assert_eq!(why(check(&g, &Command::AirconSetTemp { value: 18 }, &on, &c)), "out_of_bounds");
        // the aircon budget is the same 30 minutes as the heaters'
        let mut b = c.clone();
        b.last_device_cmd = Some(c.now - 1799);
        assert_eq!(why(check(&g, &Command::AirconSetTemp { value: 26 }, &on, &b)), "room_budget");
        b.last_device_cmd = Some(c.now - safety::DEVICE_BUDGET_S);
        assert_eq!(check(&g, &Command::AirconSetTemp { value: 26 }, &on, &b), Verdict::Allow);
    }
}
