//! Season lock: heating and cooling are mutually exclusive and each is only possible inside its
//! calendar window. An optional Home Assistant season entity can narrow a window further but can
//! never widen it ("no aircon action outside the cooling season, ever").

#![warn(missing_docs)]

use crate::time;
use serde::{Deserialize, Serialize};

/// The active climate mode; heating and cooling are mutually exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Heating season: only heater commands are allowed.
    Heating,
    /// Cooling season: only aircon commands are allowed.
    Cooling,
    /// Neither (outside both windows or undecided on overlap days): no device commands.
    #[default]
    Neutral,
}

/// Calendar windows of the seasons, the optional HA season entities and the overlap rule.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SeasonCfg {
    /// inclusive (month, day) window, may wrap the year end
    pub heating_from: (u32, u32),
    /// Last day of the heating window (month, day), inclusive; may be in the next year.
    pub heating_to: (u32, u32),
    /// First day of the cooling window (month, day), inclusive.
    pub cooling_from: (u32, u32),
    /// Last day of the cooling window (month, day), inclusive.
    pub cooling_to: (u32, u32),
    /// optional binary_sensor narrowing each window
    #[serde(default)]
    pub heating_entity: Option<String>,
    /// Optional binary_sensor that can only narrow the cooling window.
    #[serde(default)]
    pub cooling_entity: Option<String>,
    /// overlap days: 24-h mean outdoor >= this -> cooling, <= `heat_below` -> heating
    pub cool_above: f64,
    /// On overlap days: 24-h mean outdoor temperature (°C) at or below which heating is chosen.
    pub heat_below: f64,
}

impl Default for SeasonCfg {
    fn default() -> Self {
        SeasonCfg {
            heating_from: (10, 15),
            heating_to: (4, 30),
            cooling_from: (5, 1),
            cooling_to: (10, 31),
            heating_entity: None,
            cooling_entity: None,
            cool_above: 22.0,
            heat_below: 16.0,
        }
    }
}

fn in_window(md: (u32, u32), from: (u32, u32), to: (u32, u32)) -> bool {
    if from <= to { md >= from && md <= to } else { md >= from || md <= to }
}

impl SeasonCfg {
    /// Whether `ts` (unix seconds) falls inside the heating calendar window (KST date).
    pub fn heating_window(&self, ts: i64) -> bool {
        let c = time::kst_civil(ts);
        in_window((c.month, c.day), self.heating_from, self.heating_to)
    }
    /// Whether `ts` (unix seconds) falls inside the cooling calendar window (KST date).
    pub fn cooling_window(&self, ts: i64) -> bool {
        let c = time::kst_civil(ts);
        in_window((c.month, c.day), self.cooling_from, self.cooling_to)
    }

    /// Resolve the active mode. `*_flag` = state of the optional season entity (None = not
    /// configured; Some(None) = configured but unavailable -> treated as off). `t_out_24h` = mean
    /// outdoor temperature of the last 24 h (NaN = unknown). `prev` gives hysteresis on overlap days.
    pub fn resolve(&self, ts: i64, heating_flag: Option<Option<bool>>, cooling_flag: Option<Option<bool>>, t_out_24h: f64, prev: Mode) -> Mode {
        let h = self.heating_window(ts) && heating_flag.is_none_or(|f| f == Some(true));
        let c = self.cooling_window(ts) && cooling_flag.is_none_or(|f| f == Some(true));
        match (h, c) {
            (true, false) => Mode::Heating,
            (false, true) => Mode::Cooling,
            (false, false) => Mode::Neutral,
            (true, true) => {
                if !t_out_24h.is_finite() {
                    // overlap without weather: stay where we were, else do nothing
                    return if prev == Mode::Cooling || prev == Mode::Heating { prev } else { Mode::Neutral };
                }
                match prev {
                    Mode::Heating if t_out_24h < self.cool_above => Mode::Heating,
                    Mode::Cooling if t_out_24h > self.heat_below => Mode::Cooling,
                    _ if t_out_24h >= self.cool_above => Mode::Cooling,
                    _ if t_out_24h <= self.heat_below => Mode::Heating,
                    _ => Mode::Neutral,
                }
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

    #[test]
    fn windows_and_lock() {
        let c = SeasonCfg::default();
        assert_eq!(c.resolve(ts("2026-01-10 12:00"), None, None, 0.0, Mode::Neutral), Mode::Heating);
        assert_eq!(c.resolve(ts("2026-07-10 12:00"), None, None, 30.0, Mode::Neutral), Mode::Cooling);
        // an entity can narrow but never widen: cooling flag on in January is ignored
        assert_eq!(c.resolve(ts("2026-01-10 12:00"), Some(Some(false)), Some(Some(true)), 30.0, Mode::Neutral), Mode::Neutral);
        assert_eq!(c.resolve(ts("2026-07-10 12:00"), Some(Some(true)), Some(Some(true)), 30.0, Mode::Neutral), Mode::Cooling);
        // unavailable entity = off
        assert_eq!(c.resolve(ts("2026-07-10 12:00"), None, Some(None), 30.0, Mode::Cooling), Mode::Neutral);
        // in summer, heating is impossible even if everything else says so
        assert_ne!(c.resolve(ts("2026-07-10 12:00"), Some(Some(true)), Some(Some(false)), 5.0, Mode::Heating), Mode::Heating);
    }

    #[test]
    fn overlap_uses_outdoor_with_hysteresis() {
        let c = SeasonCfg::default();
        let t = ts("2026-10-20 12:00");
        assert_eq!(c.resolve(t, None, None, 12.0, Mode::Neutral), Mode::Heating);
        assert_eq!(c.resolve(t, None, None, 24.0, Mode::Neutral), Mode::Cooling);
        assert_eq!(c.resolve(t, None, None, 19.0, Mode::Neutral), Mode::Neutral);
        assert_eq!(c.resolve(t, None, None, 19.0, Mode::Heating), Mode::Heating);
        assert_eq!(c.resolve(t, None, None, 19.0, Mode::Cooling), Mode::Cooling);
        assert_eq!(c.resolve(t, None, None, f64::NAN, Mode::Neutral), Mode::Neutral);
    }
}
