//! Outdoor-climate reconstruction.
//!
//! Sources (in order of trust):
//!  1. Met.no nowcast attributes of `weather.home` (recorder, ~hourly updates).
//!  2. Open-Meteo ERA5/ERA5T hourly archive for city-level coordinates (data/external, optional).
//!  3. The aircon outdoor-unit air sensor. It sits in the semi-enclosed outdoor-unit room, so it
//!     reads several degrees high even with the compressors off and 5-13 C high while they run.
//!     It is calibrated against (1)+(2) with a lagged linear model and only used as a fallback.
//!
//! Fusion: temperature/RH/wind = mean of the available model sources (independent model errors
//! partly cancel); solar = Open-Meteo shortwave radiation (hour-mean, re-centred by -30 min)
//! when available, else NOAA clear-sky (Haurwitz) x Kasten-Czeplak cloud attenuation.

use crate::config::Config;
use crate::series::{Grid, Points, Steps};
use crate::solar;
use crate::source::HistorySource;
use crate::stats;
use anyhow::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default)]
pub struct Outdoor {
    pub t_out: Vec<f64>,
    pub rh: Vec<f64>,
    pub wind_ms: Vec<f64>,
    pub wind_dir: Vec<f64>,
    pub cloud: Vec<f64>,
    pub ghi: Vec<f64>,
    pub ghi_proxy: Vec<f64>,
    pub elev: Vec<f64>,
    pub t_metno: Vec<f64>,
    pub t_om: Vec<f64>,
    pub t_unit: Vec<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UnitCalibration {
    /// T_unit = a + b * EMA_tau(T_ref) (aircons off)
    pub a: f64,
    pub b: f64,
    pub tau_h: f64,
    pub resid_sd: f64,
    pub r2: f64,
    pub n: usize,
    pub median_bias_idle: f64,
    pub median_bias_running: f64,
    pub n_running: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OutdoorReport {
    pub n_metno: usize,
    pub n_openmeteo: usize,
    pub metno_minus_om_mean: f64,
    pub metno_minus_om_rmse: f64,
    pub metno_om_r2: f64,
    pub coverage_frac: f64,
    pub t_min: f64,
    pub t_max: f64,
    pub t_mean: f64,
    pub wind_mean_ms: f64,
    pub unit: UnitCalibration,
    pub method: String,
}

#[derive(Debug, Clone, Default)]
pub struct OpenMeteo {
    pub t: Points,
    pub rh: Points,
    pub wind_kmh: Points,
    pub wind_dir: Points,
    pub cloud: Points,
    pub sw: Points,
}

pub fn load_openmeteo(cfg: &Config) -> Option<OpenMeteo> {
    let s = std::fs::read_to_string(&cfg.openmeteo_path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&s).ok()?;
    let h = v.get("hourly")?;
    let times = h.get("time")?.as_array()?;
    let col = |name: &str| -> Vec<f64> {
        h.get(name)
            .and_then(|a| a.as_array())
            .map(|a| a.iter().map(|x| x.as_f64().unwrap_or(f64::NAN)).collect())
            .unwrap_or_else(|| vec![f64::NAN; times.len()])
    };
    let (t2, rh, ws, wd, cc, sw) =
        (col("temperature_2m"), col("relative_humidity_2m"), col("wind_speed_10m"), col("wind_direction_10m"), col("cloud_cover"), col("shortwave_radiation"));
    let mut om = OpenMeteo::default();
    for (i, tv) in times.iter().enumerate() {
        let Some(ts) = tv.as_f64() else { continue };
        om.t.push(ts, t2[i]);
        om.rh.push(ts, rh[i]);
        om.wind_kmh.push(ts, ws[i]);
        om.wind_dir.push(ts, wd[i]);
        om.cloud.push(ts, cc[i]);
        // shortwave_radiation is the mean of the preceding hour -> centre it.
        om.sw.push(ts - 1800.0, sw[i]);
    }
    Some(om)
}

fn mean2(a: f64, b: f64) -> f64 {
    match (a.is_finite(), b.is_finite()) {
        (true, true) => 0.5 * (a + b),
        (true, false) => a,
        (false, true) => b,
        _ => f64::NAN,
    }
}

/// Exponential moving average with time constant tau (in samples), NaN-tolerant.
pub fn ema(v: &[f64], tau_samples: f64) -> Vec<f64> {
    let a = 1.0 / tau_samples.max(1.0);
    let mut out = vec![f64::NAN; v.len()];
    let mut s = f64::NAN;
    for (i, x) in v.iter().enumerate() {
        if x.is_finite() {
            s = if s.is_finite() { s + a * (x - s) } else { *x };
        }
        out[i] = s;
    }
    out
}

pub fn build_outdoor(db: &dyn HistorySource, cfg: &Config, g: &Grid, any_ac_on: &[f64]) -> Result<(Outdoor, OutdoorReport)> {
    // --- Met.no
    let mut mt = Points::default();
    let mut mrh = Points::default();
    let mut mws = Points::default();
    let mut mwd = Points::default();
    let mut mcc = Points::default();
    let mut n_metno = 0;
    for r in db.states(&cfg.weather_entity, true)? {
        let Some(a) = r.attrs.as_deref() else { continue };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(a) else { continue };
        let f = |k: &str| v.get(k).and_then(|x| x.as_f64()).unwrap_or(f64::NAN);
        let temp = f("temperature");
        if temp.is_finite() {
            n_metno += 1;
        }
        mt.push(r.ts, temp);
        mrh.push(r.ts, f("humidity"));
        let unit = v.get("wind_speed_unit").and_then(|x| x.as_str()).unwrap_or("km/h");
        let ws = f("wind_speed");
        mws.push(r.ts, if unit == "m/s" { ws * 3.6 } else { ws });
        mwd.push(r.ts, f("wind_bearing"));
        mcc.push(r.ts, f("cloud_coverage"));
    }
    let om = load_openmeteo(cfg);
    let gap = 3.0 * 3600.0;
    let t_metno = mt.sample(g, gap);
    let rh_m = mrh.sample(g, gap);
    let ws_m = mws.sample(g, gap);
    let wd_m = mwd.sample(g, gap);
    let cc_m = mcc.sample(g, gap);
    let (t_om, rh_o, ws_o, wd_o, cc_o, sw_o) = match &om {
        Some(o) => (
            o.t.sample(g, 2.5 * 3600.0),
            o.rh.sample(g, 2.5 * 3600.0),
            o.wind_kmh.sample(g, 2.5 * 3600.0),
            o.wind_dir.sample(g, 2.5 * 3600.0),
            o.cloud.sample(g, 2.5 * 3600.0),
            o.sw.sample(g, 2.5 * 3600.0),
        ),
        None => {
            let nan = vec![f64::NAN; g.n];
            (nan.clone(), nan.clone(), nan.clone(), nan.clone(), nan.clone(), nan)
        }
    };
    // --- outdoor-unit enclosure sensor
    let mut us = Steps::default();
    for r in db.states(&cfg.outdoor_unit_sensor, false)? {
        us.push(r.ts, r.state.parse::<f64>().unwrap_or(f64::NAN));
    }
    let t_unit = us.sample(g, Some(6.0 * 3600.0));

    let mut o = Outdoor { t_metno: t_metno.clone(), t_om: t_om.clone(), t_unit: t_unit.clone(), ..Default::default() };
    o.t_out = (0..g.n).map(|i| mean2(t_metno[i], t_om[i])).collect();
    o.rh = (0..g.n).map(|i| mean2(rh_m[i], rh_o[i])).collect();
    o.wind_ms = (0..g.n).map(|i| mean2(ws_m[i], ws_o[i]) / 3.6).collect();
    o.wind_dir = (0..g.n).map(|i| if wd_m[i].is_finite() { wd_m[i] } else { wd_o[i] }).collect();
    o.cloud = (0..g.n).map(|i| mean2(cc_m[i], cc_o[i])).collect();
    o.elev = (0..g.n).map(|i| solar::solar_position(g.t(i), cfg.lat, cfg.lon).elevation).collect();
    o.ghi_proxy = (0..g.n)
        .map(|i| {
            let c = if o.cloud[i].is_finite() { o.cloud[i] } else { 50.0 };
            solar::cloud_attenuated_ghi(o.elev[i], c)
        })
        .collect();
    o.ghi = (0..g.n).map(|i| if sw_o[i].is_finite() { sw_o[i].max(0.0) } else { o.ghi_proxy[i] }).collect();

    // --- calibrate the enclosure sensor: T_unit = a + b*EMA_tau(T_ref) using idle periods.
    let mut best: Option<UnitCalibration> = None;
    for tau_h in [0.25, 0.5, 1.0, 1.5, 2.0, 3.0, 4.0, 6.0] {
        let e = ema(&o.t_out, tau_h * 3600.0 / g.dt as f64);
        let mut xs = Vec::new();
        let mut ys = Vec::new();
        for i in (0..g.n).step_by(10) {
            let idle = any_ac_on.get(i).copied().unwrap_or(0.0) < 0.5;
            if idle && e[i].is_finite() && t_unit[i].is_finite() {
                xs.push(e[i]);
                ys.push(t_unit[i]);
            }
        }
        let (a, b, r2, n) = stats::linfit(&xs, &ys);
        if n < 50 || !r2.is_finite() {
            continue;
        }
        let res: Vec<f64> = xs.iter().zip(&ys).map(|(x, y)| y - (a + b * x)).collect();
        let cal = UnitCalibration { a, b, tau_h, resid_sd: stats::sd(&res), r2, n, ..Default::default() };
        if best.as_ref().is_none_or(|bc| cal.r2 > bc.r2) {
            best = Some(cal);
        }
    }
    let mut unit = best.unwrap_or_default();
    let mut bias_idle = Vec::new();
    let mut bias_run = Vec::new();
    for i in (0..g.n).step_by(10) {
        if t_unit[i].is_finite() && o.t_out[i].is_finite() {
            if any_ac_on.get(i).copied().unwrap_or(0.0) > 0.5 {
                bias_run.push(t_unit[i] - o.t_out[i]);
            } else {
                bias_idle.push(t_unit[i] - o.t_out[i]);
            }
        }
    }
    unit.median_bias_idle = stats::median(&bias_idle);
    unit.median_bias_running = stats::median(&bias_run);
    unit.n_running = bias_run.len();

    // Fallback: where no model source exists, invert the calibrated enclosure model
    // (only valid with compressors off; documented as low trust).
    if unit.b.abs() > 0.1 {
        for i in 0..g.n {
            if !o.t_out[i].is_finite() && t_unit[i].is_finite() {
                o.t_out[i] = (t_unit[i] - unit.a) / unit.b;
            }
        }
    }
    crate::series::fill_short_gaps(&mut o.t_out, 360);
    crate::series::fill_short_gaps(&mut o.wind_ms, 360);
    crate::series::fill_short_gaps(&mut o.rh, 360);

    let diffs: Vec<f64> = (0..g.n).step_by(10).filter(|&i| t_metno[i].is_finite() && t_om[i].is_finite()).map(|i| t_metno[i] - t_om[i]).collect();
    let (_, _, r2mo, _) =
        stats::linfit(&(0..g.n).step_by(10).map(|i| t_om[i]).collect::<Vec<_>>(), &(0..g.n).step_by(10).map(|i| t_metno[i]).collect::<Vec<_>>());
    let report = OutdoorReport {
        n_metno,
        n_openmeteo: om.as_ref().map(|o| o.t.t.len()).unwrap_or(0),
        metno_minus_om_mean: stats::mean(&diffs),
        metno_minus_om_rmse: stats::rmse(&diffs),
        metno_om_r2: r2mo,
        coverage_frac: o.t_out.iter().filter(|x| x.is_finite()).count() as f64 / g.n as f64,
        t_min: stats::quantile(&o.t_out, 0.0),
        t_max: stats::quantile(&o.t_out, 1.0),
        t_mean: stats::mean(&o.t_out),
        wind_mean_ms: stats::mean(&o.wind_ms),
        unit,
        method: "T_out = mean(Met.no weather.home nowcast (linear interp), Open-Meteo ERA5 hourly); \
                 GHI = Open-Meteo shortwave (re-centred) else NOAA elevation x Haurwitz clear-sky x Kasten-Czeplak cloud; \
                 aircon outdoor-unit sensor calibrated as T_unit = a + b*EMA_tau(T_out) and used only to fill gaps"
            .into(),
    };
    Ok((o, report))
}
