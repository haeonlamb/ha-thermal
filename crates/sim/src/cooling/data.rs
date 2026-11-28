//! Hourly summer table from long-term statistics (+ reanalysis outdoor weather).
//!
//! Statistics rows are hourly: `mean` over [start, start + 1 h), `sum` = cumulative total at the
//! end of the hour, so the energy of hour h is sum[h] - sum[h-1]. Outdoor temperature / RH /
//! shortwave come from the Open-Meteo ERA5 archive when present (instantaneous values
//! interpolated to the middle of the hour; shortwave is a preceding-hour mean, re-centred). The
//! aircon outdoor-unit air sensor reads high (compressor heat, sheltered enclosure): it is only
//! used to fill gaps after removing its median bias, separately for idle and running hours.

use ha_thermal_core::config::Config;
use ha_thermal_core::cooling::site::CoolingSiteCfg;
use ha_thermal_core::source::HistorySource;
use ha_thermal_core::{stats, time, weather};
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Clone, Default, Serialize)]
pub struct RoomHourly {
    pub id: String,
    pub name: String,
    /// indoor-unit intake temperature (hourly mean, C)
    pub temp: Vec<f64>,
    /// indoor RH (%)
    pub rh: Vec<f64>,
    /// capacity request (hourly mean of the unit's request value)
    pub cap: Vec<f64>,
    /// capacity request normalised to the unit's full request (0..1 = fraction of full)
    pub frac: Vec<f64>,
    pub cap_full: f64,
    pub eva_in: Vec<f64>,
    pub has_wind_free: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Hourly {
    /// unix start of hour 0
    pub t0: i64,
    pub n: usize,
    pub t_out: Vec<f64>,
    /// 6-h exponential moving average of the outdoor temperature (thermal mass)
    pub t_out_ema: Vec<f64>,
    pub rh_out: Vec<f64>,
    /// shortwave radiation (W/m2, hour mean)
    pub sw: Vec<f64>,
    /// outdoor source per hour: 0 ERA5, 1 bias-corrected outdoor unit, 2 missing
    pub t_out_src: Vec<u8>,
    /// metered outdoor-unit energy in the hour (Wh), NaN if unknown
    pub energy_wh: Vec<f64>,
    /// other tracked loads in the hour (kWh)
    pub plugs_kwh: Vec<f64>,
    pub rooms: Vec<RoomHourly>,
    pub unit_bias_idle: f64,
    pub unit_bias_running: f64,
}

impl Hourly {
    pub fn ts(&self, h: usize) -> i64 {
        self.t0 + h as i64 * 3600
    }
    pub fn month(&self, h: usize) -> u32 {
        time::kst_civil(self.ts(h)).month
    }
    /// sum of capacity requests in hour h (NaN if any missing)
    pub fn sum_cap(&self, h: usize) -> f64 {
        self.rooms.iter().map(|r| r.cap[h]).sum()
    }
}

fn mean_map(src: &dyn HistorySource, id: &Option<String>) -> HashMap<i64, f64> {
    let Some(id) = id else { return HashMap::new() };
    src.statistics(id).map(|v| v.into_iter().filter(|r| r.mean.is_finite()).map(|r| (r.start_ts, r.mean)).collect()).unwrap_or_default()
}

fn sum_deltas(src: &dyn HistorySource, id: &str) -> HashMap<i64, f64> {
    let mut out = HashMap::new();
    let Ok(v) = src.statistics(id) else { return out };
    for w in v.windows(2) {
        if w[1].start_ts - w[0].start_ts == 3600 && w[0].sum.is_finite() && w[1].sum.is_finite() {
            out.insert(w[1].start_ts, w[1].sum - w[0].sum);
        }
    }
    out
}

pub fn load(cfg: &Config, cc: &CoolingSiteCfg, src: &dyn HistorySource) -> anyhow::Result<Hourly> {
    let cool_rooms: Vec<_> = cfg.rooms.iter().filter(|r| r.aircon.is_some() && r.cooling_request_stat.is_some() && r.fine_sensor.is_some()).collect();
    anyhow::ensure!(!cool_rooms.is_empty(), "no room with aircon + cooling_request_stat + fine_sensor");
    let caps: Vec<HashMap<i64, f64>> = cool_rooms.iter().map(|r| mean_map(src, &r.cooling_request_stat)).collect();
    // time range: hours where the capacity requests exist, restricted to the analysis months
    let mut hours: Vec<i64> = caps[0].keys().copied().collect();
    hours.sort();
    let in_months = |t: i64| cc.months.contains(&time::kst_civil(t).month);
    let hours: Vec<i64> = hours.into_iter().filter(|t| in_months(*t)).collect();
    anyhow::ensure!(!hours.is_empty(), "no capacity_request statistics in the cooling months");
    let t0 = hours[0];
    let n = ((hours[hours.len() - 1] - t0) / 3600 + 1) as usize;
    let idx = |t: i64| -> Option<usize> {
        if t < t0 {
            return None;
        }
        let i = ((t - t0) / 3600) as usize;
        (i < n).then_some(i)
    };
    let fill = |m: &HashMap<i64, f64>| -> Vec<f64> {
        let mut v = vec![f64::NAN; n];
        for (t, x) in m {
            if let Some(i) = idx(*t) {
                v[i] = *x;
            }
        }
        v
    };
    let mut rooms = Vec::new();
    for (k, rc) in cool_rooms.iter().enumerate() {
        let cap = fill(&caps[k]);
        let full = cc.cap_max.get(&rc.id).copied().unwrap_or_else(|| {
            // full request = the most common large hourly max
            let st = src.statistics(rc.cooling_request_stat.as_ref().unwrap()).unwrap_or_default();
            let mut mx: Vec<f64> = st.iter().map(|r| r.max).filter(|x| x.is_finite() && *x > 0.0).collect();
            mx.sort_by(|a, b| a.partial_cmp(b).unwrap());
            stats::quantile_sorted(&mx, 0.9).max(1.0)
        });
        rooms.push(RoomHourly {
            id: rc.id.clone(),
            name: rc.name_ko.clone(),
            temp: fill(&mean_map(src, &rc.fine_sensor)),
            rh: fill(&mean_map(src, &rc.humidity_sensor)),
            frac: cap.iter().map(|c| (c / full).clamp(0.0, 1.5)).collect(),
            cap,
            cap_full: full,
            eva_in: fill(&mean_map(src, &rc.eva_in_stat)),
            has_wind_free: rc.wind_free_entity.is_some() || cc.wind_free.contains_key(&rc.id),
        });
    }
    // energy
    let e = sum_deltas(src, &cfg.aircon_energy_stat);
    let energy_wh = fill(&e);
    let mut plugs_kwh = vec![0.0; n];
    for id in &cc.plug_energy_stats {
        let d = sum_deltas(src, id);
        for (t, x) in d {
            if let Some(i) = idx(t)
                && x.is_finite()
                && (0.0..20.0).contains(&x)
            {
                plugs_kwh[i] += x;
            }
        }
    }
    // outdoor
    let om = weather::load_openmeteo(cfg);
    let mut t_out = vec![f64::NAN; n];
    let mut rh_out = vec![f64::NAN; n];
    let mut sw = vec![f64::NAN; n];
    let mut src_flag = vec![2u8; n];
    if let Some(o) = &om {
        for h in 0..n {
            let mid = (t0 + h as i64 * 3600 + 1800) as f64;
            t_out[h] = o.t.interp(mid, 2.5 * 3600.0);
            rh_out[h] = o.rh.interp(mid, 2.5 * 3600.0);
            sw[h] = o.sw.interp(mid, 2.5 * 3600.0).max(0.0);
            if t_out[h].is_finite() {
                src_flag[h] = 0;
            }
        }
    }
    let unit = fill(&mean_map(src, &Some(cfg.outdoor_unit_stat.clone())));
    let running = |h: usize| rooms.iter().any(|r| r.cap[h] > 0.0);
    let mut bi = Vec::new();
    let mut br = Vec::new();
    for h in 0..n {
        if unit[h].is_finite() && t_out[h].is_finite() {
            if running(h) { br.push(unit[h] - t_out[h]) } else { bi.push(unit[h] - t_out[h]) }
        }
    }
    // without a reanalysis overlap fall back to the biases measured on this unit type
    // (summer: +2.2 C idle, +3.2 C running; documented in the study output)
    let med = |v: &[f64], d: f64| if v.len() >= 24 { stats::median(v) } else { d };
    let (b_idle, b_run) = (med(&bi, 2.2), med(&br, 3.2));
    for h in 0..n {
        if !t_out[h].is_finite() && unit[h].is_finite() {
            let b = if running(h) { b_run } else { b_idle };
            if b.is_finite() {
                t_out[h] = unit[h] - b;
                src_flag[h] = 1;
            }
        }
        if !rh_out[h].is_finite() {
            rh_out[h] = 70.0;
        }
        if !sw[h].is_finite() {
            sw[h] = 0.0;
        }
    }
    let t_out_ema = weather::ema(&t_out, 6.0);
    Ok(Hourly { t0, n, t_out, t_out_ema, rh_out, sw, t_out_src: src_flag, energy_wh, plugs_kwh, rooms, unit_bias_idle: b_idle, unit_bias_running: b_run })
}
