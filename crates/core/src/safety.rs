//! Safety invariants of the device bus, defined once.
//!
//! These values protect the wall-pad RS485 bus (a command burst once caused an E400 controller
//! fault) and the family's sleep. They are constants on purpose: no parameter file, refit,
//! optimiser run or UI setting can change them. Parameters that exist for the legacy-study
//! replica (`HeatingParams::target_dwell_min`, `away_min_outdoor`, `away_exit_settle_min`, the
//! quiet hours) are raised to these floors by `HeatingParams::enforce_safety`, which every
//! production path applies; `guard::check` enforces them again right before a command is sent.
//!
//! The season lock (no heater command outside the heating season, no aircon command outside the
//! cooling season) is structural: `guard::check` matches the command kind against the resolved
//! season, which comes only from the calendar windows and can be narrowed but never widened.

use crate::time;

/// Start of the quiet hours (decimal KST hours): no device command until [`QUIET_TO_H`].
pub const QUIET_FROM_H: f64 = 1.5;
/// End of the quiet hours (decimal KST hours, exclusive).
pub const QUIET_TO_H: f64 = 5.0;
/// Minimum time between two commands to the same device, heater or aircon (seconds).
pub const DEVICE_BUDGET_S: i64 = 1800;
/// Minimum time between two commands on the same bus, i.e. between rooms (seconds).
pub const BUS_SPACING_S: i64 = 15;
/// A new heating target must be stable this long before a setpoint step toward it (minutes).
pub const MIN_TARGET_DWELL_MIN: f64 = 25.0;
/// [`MIN_TARGET_DWELL_MIN`] in seconds.
pub const MIN_TARGET_DWELL_S: i64 = 25 * 60;
/// Whole-house away is used only when the outdoor temperature is at least this (°C).
pub const AWAY_MIN_OUTDOOR_C: f64 = 21.0;
/// An away exit is sent no sooner than this after the away entry of the same heater (minutes).
pub const AWAY_EXIT_SETTLE_MIN: f64 = 10.0;
/// [`AWAY_EXIT_SETTLE_MIN`] in seconds.
pub const AWAY_EXIT_SETTLE_S: i64 = 10 * 60;
/// Shortest hold after a manual change of a heater (seconds); the policy holds until the next
/// day-block boundary, but never less than this.
pub const MIN_MANUAL_HOLD_S: i64 = 3600;

/// Whether `ts` (unix seconds) falls into the quiet hours (KST).
pub fn in_quiet_hours(ts: i64) -> bool {
    in_quiet_hour_of_day(time::kst_hour(ts))
}

/// Whether a decimal KST hour of day falls into the quiet hours.
pub fn in_quiet_hour_of_day(hour: f64) -> bool {
    (QUIET_FROM_H..QUIET_TO_H).contains(&hour)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_hours_are_01_30_to_05_00_kst() {
        let at = |s: &str| time::parse_kst(s).unwrap_or_default();
        assert!(!in_quiet_hours(at("2026-12-01 01:29")));
        assert!(in_quiet_hours(at("2026-12-01 01:30")));
        assert!(in_quiet_hours(at("2026-12-01 04:59")));
        assert!(!in_quiet_hours(at("2026-12-01 05:00")));
        assert_eq!(MIN_TARGET_DWELL_S as f64, MIN_TARGET_DWELL_MIN * 60.0);
        assert_eq!(AWAY_EXIT_SETTLE_S as f64, AWAY_EXIT_SETTLE_MIN * 60.0);
    }
}
