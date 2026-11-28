//! Cooling models fitted on the hourly summer table, with chronological hold-out validation.
//!
//! * Room temperature (per room): `T[h+1] - T[h] = c0 + c1 T + c2 T_out + c3 SW + c4 F +
//!   c5 (T_oth - T) + c6 sin(2 pi hod/24) + c7 cos(..) + c8 T_out,ema6h` with F the aircon's
//!   request fraction averaged over the step (0 = idle, 1 = full request); c2 (+c8) = outdoor
//!   conductance (fast / through the mass), c3 = solar gain, -c4 = pull-down at full request
//!   (C/h), c6/c7 = daily pattern of internal gains / ventilation habits.
//! * Indoor moisture (per room): w[h+1] - w[h] = d0 + d1 (w_out - w) + d2 F (latent removal).
//! * Shared outdoor unit (house): E = e0 [any unit on] + e1 SC + e2 SC (T_out - 26)+ + e3 SC^2
//!   with SC = sum of capacity requests; e0 = fixed running cost of the shared compressor,
//!   e3 < 0 = better part-load efficiency when several units share it.
//! * Episodes: runs of hours with a capacity request (gaps <= 1 h merged) = the family's actual
//!   aircon use; the person's setpoint of an episode is inferred from the temperature the unit
//!   holds (the indoor-unit sensor is the one the unit regulates on).

use super::data::Hourly;
use ha_thermal_core::cooling::comfort::{humidity_ratio, rh_from_ratio};
use ha_thermal_core::stats;
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct Fold {
    pub fold: String,
    pub n: usize,
    pub rmse_1h: f64,
    pub r2_1h: f64,
    pub rmse_24h: f64,
    pub persistence_24h: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RoomModel {
    pub room: String,
    pub name: String,
    /// c0..c5
    pub c: Vec<f64>,
    pub se: Vec<f64>,
    pub r2: f64,
    pub n: usize,
    pub validation: Vec<Fold>,
    /// moisture d0..d2
    pub d: Vec<f64>,
    pub d_r2: f64,
    pub d_validation_rmse: f64,
    pub cap_full: f64,
    pub has_wind_free: bool,
    /// summaries
    pub pulldown_c_per_h: f64,
    pub ua_out_per_h: f64,
    pub solar_c_per_h_per_kw: f64,
    pub free_running_at_30: f64,
    pub kwh_per_c_hour_at_30: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct EnergyModel {
    /// e0..e3 (Wh)
    pub e: Vec<f64>,
    pub se: Vec<f64>,
    pub r2: f64,
    pub rmse_wh: f64,
    pub n: usize,
    pub holdout: Vec<(String, f64, f64)>,
    pub corr_sum_cap: f64,
    pub monthly_kwh_actual: Vec<(String, f64)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Episode {
    pub room: usize,
    pub start: usize,
    /// exclusive
    pub end: usize,
    pub sp: f64,
    pub inferred_from_hold: bool,
}

fn frac_step(h: &Hourly, r: usize, i: usize) -> f64 {
    let a = h.rooms[r].frac[i];
    let b = h.rooms[r].frac.get(i + 1).copied().unwrap_or(a);
    if a.is_finite() && b.is_finite() { 0.5 * (a + b) } else { f64::NAN }
}

fn t_oth(h: &Hourly, r: usize, i: usize) -> f64 {
    let v: Vec<f64> = (0..h.rooms.len()).filter(|&k| k != r).map(|k| h.rooms[k].temp[i]).filter(|x| x.is_finite()).collect();
    if v.is_empty() { f64::NAN } else { stats::mean(&v) }
}

/// Regressors of hour i given the state (shared by the fit, the validation and the simulator).
pub fn regressors(ts: i64, t: f64, t_out: f64, t_out_ema: f64, sw: f64, f: f64, t_oth: f64) -> [f64; 9] {
    let hod = ha_thermal_core::time::kst_hour(ts) * std::f64::consts::PI / 12.0;
    [1.0, t, t_out, sw / 1000.0, f, t_oth - t, hod.sin(), hod.cos(), t_out_ema]
}

fn row(h: &Hourly, r: usize, i: usize) -> Option<(Vec<f64>, f64)> {
    let t = h.rooms[r].temp[i];
    let t1 = *h.rooms[r].temp.get(i + 1)?;
    let f = frac_step(h, r, i);
    let oth = t_oth(h, r, i);
    let x = regressors(h.ts(i), t, h.t_out[i], h.t_out_ema[i], h.sw[i], f, oth).to_vec();
    (x.iter().all(|v| v.is_finite()) && t1.is_finite()).then_some((x, t1 - t))
}

pub fn fit_room(h: &Hourly, r: usize, mask: &dyn Fn(usize) -> bool) -> Option<(Vec<f64>, Vec<f64>, f64, usize)> {
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    for i in 0..h.n.saturating_sub(1) {
        if !mask(i) {
            continue;
        }
        if let Some((x, y)) = row(h, r, i) {
            xs.push(x);
            ys.push(y);
        }
    }
    let (b, se, r2, _) = stats::ols_fit(&xs, &ys)?;
    Some((b, se, r2, ys.len()))
}

/// dT/dt of the fitted model (C/h).
pub fn drift(c: &[f64], ts: i64, t: f64, t_out: f64, t_out_ema: f64, sw: f64, f: f64, t_oth: f64) -> f64 {
    regressors(ts, t, t_out, t_out_ema, sw, f, t_oth).iter().zip(c).map(|(a, b)| a * b).sum()
}

fn validate(h: &Hourly, r: usize, c: &[f64], test: &dyn Fn(usize) -> bool, fold: &str) -> Fold {
    let mut e1 = Vec::new();
    let mut ys = Vec::new();
    for i in 0..h.n.saturating_sub(1) {
        if !test(i) {
            continue;
        }
        if let Some((x, y)) = row(h, r, i) {
            let yh: f64 = x.iter().zip(c).map(|(a, b)| a * b).sum();
            e1.push(y - yh);
            ys.push(y);
        }
    }
    let ym = stats::mean(&ys);
    let sst: f64 = ys.iter().map(|y| (y - ym).powi(2)).sum();
    let sse: f64 = e1.iter().map(|e| e * e).sum();
    // 24-h open-loop runs from every local midnight in the test set (actual F, outdoor, others)
    let mut e24 = Vec::new();
    let mut p24 = Vec::new();
    for s in 0..h.n.saturating_sub(25) {
        if !test(s) || ha_thermal_core::time::kst_civil(h.ts(s)).hour != 0 {
            continue;
        }
        let Some(&t0) = h.rooms[r].temp.get(s).filter(|x| x.is_finite()) else { continue };
        let mut t = t0;
        let mut ok = true;
        for k in 0..24 {
            let i = s + k;
            let f = frac_step(h, r, i);
            let oth = t_oth(h, r, i);
            if !(f.is_finite() && oth.is_finite() && h.t_out[i].is_finite()) {
                ok = false;
                break;
            }
            t += drift(c, h.ts(i), t, h.t_out[i], h.t_out_ema[i], h.sw[i], f, oth);
            let obs = h.rooms[r].temp[i + 1];
            if obs.is_finite() {
                e24.push(t - obs);
                p24.push(t0 - obs);
            }
        }
        let _ = ok;
    }
    Fold {
        fold: fold.into(),
        n: ys.len(),
        rmse_1h: stats::rmse(&e1),
        r2_1h: if sst > 0.0 { 1.0 - sse / sst } else { f64::NAN },
        rmse_24h: stats::rmse(&e24),
        persistence_24h: stats::rmse(&p24),
    }
}

fn moisture_row(h: &Hourly, r: usize, i: usize) -> Option<(Vec<f64>, f64)> {
    let rm = &h.rooms[r];
    let (t, rh, t1, rh1) = (rm.temp[i], rm.rh[i], *rm.temp.get(i + 1)?, *rm.rh.get(i + 1)?);
    let f = frac_step(h, r, i);
    let wo = humidity_ratio(h.t_out[i], h.rh_out[i]);
    if ![t, rh, t1, rh1, f, wo].iter().all(|v| v.is_finite()) {
        return None;
    }
    let w = humidity_ratio(t, rh);
    let w1 = humidity_ratio(t1, rh1);
    Some((vec![1.0, wo - w, f], w1 - w))
}

pub fn fit_moisture(h: &Hourly, r: usize, mask: &dyn Fn(usize) -> bool) -> Option<(Vec<f64>, f64, usize)> {
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    for i in 0..h.n.saturating_sub(1) {
        if mask(i)
            && let Some((x, y)) = moisture_row(h, r, i)
        {
            xs.push(x);
            ys.push(y);
        }
    }
    let (b, _, r2, _) = stats::ols_fit(&xs, &ys)?;
    Some((b, r2, ys.len()))
}

/// Energy-model regressors for one hour from request fractions (shared by fit and simulator).
pub fn energy_x(caps: &[f64], t_out: f64) -> Vec<f64> {
    let sc: f64 = caps.iter().sum();
    let any = if caps.iter().any(|c| *c > 0.0) { 1.0 } else { 0.0 };
    vec![any, sc, sc * (t_out - 26.0).max(0.0), sc * sc / 100.0]
}

pub fn energy_wh(e: &[f64], caps: &[f64], t_out: f64) -> f64 {
    let x = energy_x(caps, t_out);
    if x[0] == 0.0 {
        return 0.0;
    }
    x.iter().zip(e).map(|(a, b)| a * b).sum::<f64>().max(0.0)
}

pub fn fit_energy(h: &Hourly, holdout_frac: f64) -> Option<EnergyModel> {
    let rows: Vec<(usize, Vec<f64>, f64)> = (0..h.n)
        .filter_map(|i| {
            let caps: Vec<f64> = h.rooms.iter().map(|r| r.cap[i]).collect();
            let e = h.energy_wh[i];
            (caps.iter().all(|c| c.is_finite()) && e.is_finite() && h.t_out[i].is_finite() && caps.iter().any(|c| *c > 0.0))
                .then(|| (i, energy_x(&caps, h.t_out[i]), e))
        })
        .collect();
    let fit = |sel: &dyn Fn(usize) -> bool| -> Option<(Vec<f64>, Vec<f64>, f64, f64)> {
        let (xs, ys): (Vec<Vec<f64>>, Vec<f64>) = rows.iter().filter(|r| sel(r.0)).map(|r| (r.1.clone(), r.2)).unzip();
        stats::ols_fit(&xs, &ys)
    };
    let (e, se, r2, rsd) = fit(&|_| true)?;
    let n_all = rows.len();
    let cut_hi = h.n as f64 * (1.0 - holdout_frac);
    let cut_lo = h.n as f64 * holdout_frac;
    let mut hold = Vec::new();
    for (name, train, test) in [
        (
            "last 30% held out",
            Box::new(move |i: usize| (i as f64) < cut_hi) as Box<dyn Fn(usize) -> bool>,
            Box::new(move |i: usize| (i as f64) >= cut_hi) as Box<dyn Fn(usize) -> bool>,
        ),
        ("first 30% held out", Box::new(move |i: usize| (i as f64) >= cut_lo), Box::new(move |i: usize| (i as f64) < cut_lo)),
    ] {
        if let Some((b, _, _, _)) = fit(&*train) {
            let (mut sse, mut sst, mut ys) = (0.0, 0.0, Vec::new());
            for r in rows.iter().filter(|r| test(r.0)) {
                ys.push(r.2);
            }
            let ym = stats::mean(&ys);
            let mut err = Vec::new();
            for r in rows.iter().filter(|r| test(r.0)) {
                let yh: f64 = r.1.iter().zip(&b).map(|(a, c)| a * c).sum();
                sse += (r.2 - yh).powi(2);
                sst += (r.2 - ym).powi(2);
                err.push(r.2 - yh);
            }
            hold.push((name.to_string(), if sst > 0.0 { 1.0 - sse / sst } else { f64::NAN }, stats::rmse(&err)));
        }
    }
    // correlation with the plain sum of requests (all hours with data)
    let (mut xs, mut ys) = (Vec::new(), Vec::new());
    for i in 0..h.n {
        let sc = h.sum_cap(i);
        if sc.is_finite() && h.energy_wh[i].is_finite() {
            xs.push(sc);
            ys.push(h.energy_wh[i]);
        }
    }
    let (_, _, r2c, _) = stats::linfit(&xs, &ys);
    let mut months: std::collections::BTreeMap<String, f64> = Default::default();
    for i in 0..h.n {
        if h.energy_wh[i].is_finite() {
            let c = ha_thermal_core::time::kst_civil(h.ts(i));
            *months.entry(format!("{:04}-{:02}", c.year, c.month)).or_default() += h.energy_wh[i] / 1000.0;
        }
    }
    Some(EnergyModel { e, se, r2, rmse_wh: rsd, n: n_all, holdout: hold, corr_sum_cap: r2c.max(0.0).sqrt(), monthly_kwh_actual: months.into_iter().collect() })
}

pub fn fit_rooms(h: &Hourly, holdout_frac: f64, energy: &EnergyModel) -> Vec<RoomModel> {
    let n = h.n;
    let cut_hi = (n as f64 * (1.0 - holdout_frac)) as usize;
    let cut_lo = (n as f64 * holdout_frac) as usize;
    let mut out = Vec::new();
    for r in 0..h.rooms.len() {
        let Some((c, se, r2, nn)) = fit_room(h, r, &|_| true) else { continue };
        let mut val = Vec::new();
        if let Some((c1, ..)) = fit_room(h, r, &|i| i < cut_hi) {
            val.push(validate(h, r, &c1, &|i| i >= cut_hi, "last 30% held out"));
        }
        if let Some((c2, ..)) = fit_room(h, r, &|i| i >= cut_lo) {
            val.push(validate(h, r, &c2, &|i| i < cut_lo, "first 30% held out"));
        }
        let (d, d_r2) = fit_moisture(h, r, &|_| true).map(|(d, r2, _)| (d, r2)).unwrap_or((vec![0.0, 0.1, -0.5], f64::NAN));
        let d_val = fit_moisture(h, r, &|i| i < cut_hi)
            .map(|(dd, _, _)| {
                let mut e = Vec::new();
                for i in cut_hi..n.saturating_sub(1) {
                    if let Some((x, y)) = moisture_row(h, r, i) {
                        e.push(y - x.iter().zip(&dd).map(|(a, b)| a * b).sum::<f64>());
                    }
                }
                stats::rmse(&e)
            })
            .unwrap_or(f64::NAN);
        // free-running equilibrium at 30 C outdoor (also 30 C over the last hours), 0.5 kW/m2 sun,
        // daily-mean internal pattern, others at the same temperature
        let free = -(c[0] + (c[2] + c[8]) * 30.0 + c[3] * 0.5) / c[1];
        // kWh per C-hour: extra request fraction to hold 1 C lower, times energy per request unit
        let dfd_t = if c[4] < 0.0 { c[1] / c[4] } else { f64::NAN };
        let wh_per_cap = energy.e[1] + energy.e[2] * 4.0 + 2.0 * energy.e[3] * h.rooms[r].cap_full * 0.5 / 100.0;
        out.push(RoomModel {
            room: h.rooms[r].id.clone(),
            name: h.rooms[r].name.clone(),
            se,
            r2,
            n: nn,
            validation: val,
            d,
            d_r2,
            d_validation_rmse: d_val,
            cap_full: h.rooms[r].cap_full,
            has_wind_free: h.rooms[r].has_wind_free,
            pulldown_c_per_h: -c[4],
            ua_out_per_h: c[2],
            solar_c_per_h_per_kw: c[3],
            free_running_at_30: free,
            kwh_per_c_hour_at_30: dfd_t * h.rooms[r].cap_full * wh_per_cap / 1000.0,
            c,
        });
    }
    out
}

/// The family's actual aircon use: request runs with <= 1 h gaps merged.
pub fn episodes(h: &Hourly) -> Vec<Episode> {
    let mut out = Vec::new();
    for (r, rm) in h.rooms.iter().enumerate() {
        let mut i = 0;
        while i < h.n {
            if rm.cap[i] > 0.0 {
                let s = i;
                let mut e = i + 1;
                loop {
                    while e < h.n && rm.cap[e] > 0.0 {
                        e += 1;
                    }
                    if e + 1 < h.n && rm.cap[e + 1] > 0.0 {
                        e += 1;
                        continue;
                    }
                    break;
                }
                // setpoint: temperature held while the request is partial (not pulling down)
                let held: Vec<f64> = (s + 1..e).filter(|&k| rm.frac[k] > 0.02 && rm.frac[k] < 0.95 && rm.temp[k].is_finite()).map(|k| rm.temp[k]).collect();
                let (sp, from_hold) = if held.len() >= 2 {
                    (stats::median(&held), true)
                } else {
                    let v: Vec<f64> = (s..e).map(|k| rm.temp[k]).filter(|x| x.is_finite()).collect();
                    (stats::quantile(&v, 0.0), false)
                };
                let sp = if sp.is_finite() { sp.round().clamp(18.0, 30.0) } else { 26.0 };
                out.push(Episode { room: r, start: s, end: e, sp, inferred_from_hold: from_hold });
                i = e;
            } else {
                i += 1;
            }
        }
    }
    out
}

/// RH from a moisture state (used by the simulator).
pub fn rh_of(t: f64, w: f64) -> f64 {
    rh_from_ratio(t, w)
}
