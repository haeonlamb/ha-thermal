//! Typed cooling inputs parsed from the site config's opaque `cooling:` block.

use super::CoolingParams;
use super::comfort::CoolComfort;
use super::tariff::Tariff;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Summer sleep timing prior per room: (bed mean h, sd) and (wake mean h, sd); bed > 24 = after midnight.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SleepPrior {
    /// Bed time: (mean decimal hours, standard deviation h).
    pub bed: (f64, f64),
    /// Wake time: (mean decimal hours, standard deviation h).
    pub wake: (f64, f64),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
/// The site config's `cooling:` block (study inputs, tariff, comfort and the validated policy).
pub struct CoolingSiteCfg {
    /// months analysed / simulated (cooling season)
    pub months: Vec<u32>,
    /// accumulating energy statistics of tracked loads other than the aircon (kWh, `sum`)
    pub plug_energy_stats: Vec<String>,
    /// HA entity holding the monthly estimate of untracked loads (kWh) - informational
    pub untracked_baseline_entity: Option<String>,
    /// untracked monthly baseline used in the bill (kWh)
    pub untracked_baseline_kwh: f64,
    /// standby power of the outdoor unit not seen by its meter (W) - ASSUMPTION
    /// (the NASA 0x8414 counter integrates only while the compressor runs, so crankcase-heater standby is not metered)
    pub standby_w: f64,
    /// indoor-unit fan power while the unit is on (W, separate supply) - ASSUMPTION
    pub indoor_fan_w: f64,
    /// meter scale factor (true = k * metered) and its relative uncertainty
    pub meter_k: f64,
    /// Relative standard deviation of `meter_k`.
    pub meter_k_sd: f64,
    /// heat-pump capacity-request steps per room id (largest value = full request)
    pub cap_max: BTreeMap<String, f64>,
    /// rooms whose aircon beeps are muted (commands at night are not heard)
    pub muted_rooms: Vec<String>,
    /// indoor-unit intake minus occupied-zone temperature per room (C); ASSUMPTION
    pub intake_offset: BTreeMap<String, f64>,
    /// Intake offset of rooms not listed in `intake_offset` (°C).
    pub intake_offset_default: f64,
    /// wind-free switch per room (room id -> entity), in addition to RoomCfg.wind_free_entity
    pub wind_free: BTreeMap<String, String>,
    /// summer sleep priors per room (default: the household sleeper spec, else 23:30 / 07:00)
    pub sleep_priors: BTreeMap<String, SleepPrior>,
    /// supply type: "low" (저압, 종합/호별계약) or "high" (고압, 단일계약)
    pub voltage: String,
    /// Electricity tariff.
    pub tariff: Tariff,
    /// Comfort model.
    pub comfort: CoolComfort,
    /// Validated cooling policy parameters (the owner's settings are applied on top).
    pub policy: CoolingParams,
    /// Monte-Carlo runs per policy variant.
    pub mc_runs: usize,
    /// Monte-Carlo spread of the bed time (h).
    pub mc_bed_sd_h: f64,
    /// probability per episode-day that the room is left empty with the aircon on (h, mean)
    pub p_leave_on: f64,
    /// Duration a room is left empty with the aircon on: (mean h, sd h).
    pub leave_on_h: (f64, f64),
    /// Random seed of the study.
    pub seed: u64,
    /// chronological hold-out fraction for validation
    pub holdout_frac: f64,
}

impl Default for CoolingSiteCfg {
    fn default() -> Self {
        CoolingSiteCfg {
            months: vec![5, 6, 7, 8, 9],
            plug_energy_stats: vec![],
            untracked_baseline_entity: None,
            untracked_baseline_kwh: 150.0,
            standby_w: 15.0,
            indoor_fan_w: 23.0,
            meter_k: 1.0,
            meter_k_sd: 0.10,
            cap_max: BTreeMap::new(),
            muted_rooms: vec![],
            wind_free: BTreeMap::new(),
            intake_offset: BTreeMap::new(),
            intake_offset_default: 1.0,
            sleep_priors: BTreeMap::new(),
            voltage: "low".into(),
            tariff: Tariff::default(),
            comfort: CoolComfort::default(),
            policy: CoolingParams::default(),
            mc_runs: 30,
            mc_bed_sd_h: 0.5,
            p_leave_on: 0.12,
            leave_on_h: (2.0, 1.0),
            seed: 20_260_801,
            holdout_frac: 0.3,
        }
    }
}

impl CoolingSiteCfg {
    /// Indoor-unit intake minus occupied-zone temperature of a room (°C).
    pub fn offset(&self, room: &str) -> f64 {
        self.intake_offset.get(room).copied().unwrap_or(self.intake_offset_default)
    }

    /// Parse the opaque `cooling:` block (null = defaults); a high-voltage site without an
    /// explicit tariff gets the high-voltage tariff.
    pub fn from_value(v: &serde_json::Value) -> anyhow::Result<CoolingSiteCfg> {
        if v.is_null() {
            return Ok(CoolingSiteCfg::default());
        }
        let mut c: CoolingSiteCfg = serde_json::from_value(v.clone())?;
        if c.voltage == "high" && v.get("tariff").is_none() {
            c.tariff = Tariff::high_voltage();
        }
        Ok(c)
    }
}
