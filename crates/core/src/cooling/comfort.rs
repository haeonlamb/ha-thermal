//! Humidity-aware cooling comfort.
//!
//! Awake occupants: ISO 7730 PMV (crate::comfort::pmv) with summer indoor clothing; acceptable
//! |PMV| <= 0.5 (ASHRAE 55 / ISO 7730 cat. B, ~26 C at 50-60 % RH).
//! Sleep: PMV is not valid for people in bedding (ASHRAE 55 scope; Okamoto-Mizuno & Mizuno 2012,
//! J Physiol Anthropol 31:14), so sleep comfort is a band
//! on a humidity-adjusted temperature T_eq = T + k_rh (RH - 55) with the evidence range
//! 24.5-27 C (26 C at 50-60 % RH as the centre; humidity matters more during sleep, ISO 7730
//! Annex F gives 0.3 K per 10 % RH awake). Air blowing on a sleeper is a penalty (Tsuzuki 2015);
//! wind-free gives no air-speed cooling credit (it is defined as <= 0.15 m/s, below the 0.2 m/s where ASHRAE 55
//! starts crediting air movement). Parameters are configurable;
//! the defaults are documented assumptions.

use serde::{Deserialize, Serialize};

/// Comfort model of the cooling policy and the summer study (awake PMV, sleep band).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoolComfort {
    /// Metabolic rate of awake occupants (met).
    pub awake_met: f64,
    /// Clothing insulation of awake occupants (clo).
    pub awake_clo: f64,
    /// air speed while the aircon blows (m/s)
    pub v_cool: f64,
    /// air speed in wind-free mode / with the unit idle
    pub v_windfree: f64,
    /// Air speed in still air (m/s).
    pub v_still: f64,
    /// acceptable |PMV| while awake
    pub pmv_ok: f64,
    /// sleep band on the humidity-adjusted temperature (C)
    pub sleep_lo: f64,
    /// Upper end of the sleep band (°C, humidity-adjusted).
    pub sleep_hi: f64,
    /// K per % RH above 55 % in the sleep temperature
    pub sleep_k_rh: f64,
    /// discomfort units per hour while cold air blows on a sleeper (not wind-free)
    pub sleep_draught_penalty: f64,
    /// below this adjusted temperature a sleeper is too cold (noticeable)
    pub sleep_too_cold: f64,
    /// PMV the "comfort-efficient" setpoint aims at (slightly warm of neutral)
    pub pmv_efficient: f64,
    /// Provenance of the defaults (shown in the UI).
    pub source: String,
}

impl Default for CoolComfort {
    fn default() -> Self {
        CoolComfort {
            awake_met: 1.1,
            awake_clo: 0.5,
            v_cool: 0.2,
            v_windfree: 0.1,
            v_still: 0.1,
            pmv_ok: 0.5,
            sleep_lo: 24.5,
            sleep_hi: 27.0,
            sleep_k_rh: 0.04,
            sleep_draught_penalty: 0.2,
            sleep_too_cold: 24.0,
            pmv_efficient: 0.3,
            source: "ASHRAE 55 / ISO 7730 (awake), Okamoto-Mizuno & Mizuno 2012 (sleep): awake PMV +-0.5 (met 1.1, clo 0.5); sleep band 24.5-27 C humidity-adjusted (0.04 K/%RH, ASSUMPTION), draught penalty while blowing on a sleeper (ASSUMPTION), wind-free = still air".into(),
        }
    }
}

/// Saturation vapour pressure over water (hPa), Magnus formula.
pub fn psat_hpa(t: f64) -> f64 {
    6.112 * ((17.62 * t) / (243.12 + t)).exp()
}

/// Humidity ratio (g water / kg dry air) at sea-level pressure.
pub fn humidity_ratio(t: f64, rh: f64) -> f64 {
    let e = psat_hpa(t) * rh.clamp(0.0, 100.0) / 100.0;
    622.0 * e / (1013.25 - e)
}

/// Relative humidity (%) from humidity ratio (g/kg) and temperature.
pub fn rh_from_ratio(t: f64, w: f64) -> f64 {
    let e = w * 1013.25 / (622.0 + w);
    (100.0 * e / psat_hpa(t)).clamp(1.0, 100.0)
}

/// Dew point (°C) from temperature (°C) and relative humidity (%), Magnus formula.
pub fn dew_point(t: f64, rh: f64) -> f64 {
    let g = (rh.clamp(1.0, 100.0) / 100.0).ln() + 17.62 * t / (243.12 + t);
    243.12 * g / (17.62 - g)
}

impl CoolComfort {
    /// PMV of an awake occupant at air temperature `t` (°C), humidity `rh` (%) and air speed `v` (m/s).
    pub fn pmv_awake(&self, t: f64, rh: f64, v: f64) -> f64 {
        crate::comfort::pmv(t, t, v.max(0.05), rh, self.awake_met, self.awake_clo)
    }
    /// humidity-adjusted sleep temperature
    pub fn sleep_teq(&self, t: f64, rh: f64) -> f64 {
        t + self.sleep_k_rh * (rh - 55.0)
    }
    /// PMV units outside the acceptable range (0 when comfortable).
    pub fn awake_discomfort(&self, t: f64, rh: f64, v: f64) -> f64 {
        (self.pmv_awake(t, rh, v).abs() - self.pmv_ok).max(0.0)
    }
    /// K outside the sleep band (+ draught penalty while cold air blows on the bed)
    pub fn sleep_discomfort(&self, t: f64, rh: f64, blowing: bool) -> f64 {
        let q = self.sleep_teq(t, rh);
        (q - self.sleep_hi).max(0.0) + (self.sleep_lo - q).max(0.0) + if blowing { self.sleep_draught_penalty } else { 0.0 }
    }
    /// Air temperature where awake PMV equals `target` at this humidity and air speed.
    pub fn awake_temp_for(&self, target: f64, rh: f64, v: f64) -> f64 {
        let (mut lo, mut hi) = (18.0, 34.0);
        for _ in 0..50 {
            let m = 0.5 * (lo + hi);
            if self.pmv_awake(m, rh, v) < target { lo = m } else { hi = m }
        }
        0.5 * (lo + hi)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn humidity_roundtrip_and_comfort_ordering() {
        let w = humidity_ratio(26.0, 60.0);
        assert!((rh_from_ratio(26.0, w) - 60.0).abs() < 1e-6);
        assert!((dew_point(26.0, 60.0) - 17.6).abs() < 0.3);
        let c = CoolComfort::default();
        // humid air at the same temperature is warmer
        assert!(c.pmv_awake(27.0, 75.0, 0.1) > c.pmv_awake(27.0, 45.0, 0.1));
        // draught cools
        assert!(c.pmv_awake(27.0, 60.0, 0.3) < c.pmv_awake(27.0, 60.0, 0.08));
        // neutral awake temperature in summer clothing is in the mid 20s
        let n = c.awake_temp_for(0.0, 55.0, 0.15);
        assert!((24.0..28.0).contains(&n), "{n}");
        // sleep: 26 C at 55 % is comfortable, humid 27 C is not, blowing air costs
        assert_eq!(c.sleep_discomfort(26.0, 55.0, false), 0.0);
        assert!(c.sleep_discomfort(27.0, 80.0, false) > 0.5);
        assert!(c.sleep_discomfort(26.0, 55.0, true) > 0.0);
    }
}
