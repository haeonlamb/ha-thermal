//! `capacity`: heating capacity per room (empirical + model-based) and summer cooling capacity
//! from the long-term statistics.

use crate::config::Config;
use crate::extract::{Dataset, MODE_HEAT};
use crate::fit::Derived;
use crate::model::P;
use crate::scenarios::StoredModels;
use crate::series::Points;
use crate::stats::{self, OlsResult, Summary};
use crate::thermostat::{self, Rule};
use crate::weather;
use ha_thermal_core::source::HistorySource;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HeatupSample {
    pub room: String,
    pub kst: String,
    pub dt_in_out: f64,
    pub rate_c_per_h: f64,
    pub duration_min: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomCapacity {
    pub room: String,
    pub n_heating_runs: usize,
    pub empirical_rate: Summary,
    pub rate_vs_dt: Option<OlsResult>,
    pub max_rate_c_per_h: f64,
    pub empirical_duty: Vec<(f64, f64, f64)>,
    pub model: Option<Derived>,
    /// Heat-loss coefficient in W/K under the loop-power assumption (outdoor path, 3 m/s wind)
    pub ua_out_w_per_k: f64,
    pub ua_core_w_per_k: f64,
    pub loop_power_w: f64,
    pub rank_loss: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CoolingRoom {
    pub room: String,
    pub n_pulldowns: usize,
    pub pulldown_1h: Summary,
    pub pulldown_3h: Summary,
    pub pulldown_vs_tout: Option<OlsResult>,
    pub active_hours: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Cooling {
    pub rooms: Vec<CoolingRoom>,
    pub energy_vs_load: Option<OlsResult>,
    pub wh_per_c_pulled: Summary,
    pub unit_bias_running: Summary,
    pub unit_bias_idle: Summary,
    pub note: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapacityReport {
    pub rooms: Vec<RoomCapacity>,
    pub heatup_samples: Vec<HeatupSample>,
    pub cooling: Cooling,
}

pub fn run(src: Option<&dyn HistorySource>, ds: &Dataset, cfg: &Config, models: Option<&StoredModels>, rule: Rule) -> anyhow::Result<CapacityReport> {
    let g = ds.grid;
    let mut samples = Vec::new();
    let mut rooms = Vec::new();
    for (ri, r) in ds.rooms.iter().enumerate() {
        let u = thermostat::emulate(rule, &r.y_heater, &r.sp, &r.mode);
        // thermostat-scale fine signal
        let diffs: Vec<f64> = (0..g.n).filter(|&i| r.y_fine[i].is_finite() && r.y_heater[i].is_finite()).map(|i| r.y_fine[i] - r.y_heater[i]).collect();
        let off = stats::median(&diffs);
        let temp: Vec<f64> = (0..g.n).map(|i| if r.y_fine[i].is_finite() && off.is_finite() { r.y_fine[i] - off } else { r.y_heater[i] }).collect();
        let mut rates = Vec::new();
        let mut dts = Vec::new();
        let mut i = 1;
        while i < g.n {
            if u[i] == 1.0 && u[i - 1] == 0.0 {
                let s = i;
                let mut j = i;
                while j < g.n && u[j] == 1.0 {
                    j += 1;
                }
                let dur = j - s;
                if dur >= 30 {
                    // slope over [s+15, j] by OLS on minutes
                    let a = s + 15;
                    let xs: Vec<f64> = (a..j).map(|k| k as f64 / 60.0).collect();
                    let ys: Vec<f64> = temp[a..j].to_vec();
                    let (_, b, _, n) = stats::linfit(&xs, &ys);
                    let dt = temp[s] - ds.out.t_out[s];
                    if n >= 10 && b.is_finite() && dt.is_finite() && ds.rooms[ri].ac_on[s] < 0.5 {
                        rates.push(b);
                        dts.push(dt);
                        samples.push(HeatupSample {
                            room: r.id.clone(),
                            kst: crate::time::fmt_kst(g.t(s)),
                            dt_in_out: dt,
                            rate_c_per_h: b,
                            duration_min: dur as f64,
                        });
                    }
                }
                i = j;
            } else {
                i += 1;
            }
        }
        let reg = if rates.len() >= 4 { stats::ols(&["tin_minus_tout"], std::slice::from_ref(&dts), &rates, 1000, cfg.seed) } else { None };
        // empirical duty by 6 h block when the room was in heat mode
        let mut duty = Vec::new();
        for b in (0..g.n).step_by(360) {
            let e = (b + 360).min(g.n);
            let heat = (b..e).filter(|&k| r.mode[k] == MODE_HEAT).count();
            if heat > 300 {
                let d = (b..e).filter(|&k| u[k] == 1.0).count() as f64 / heat as f64;
                let sp = stats::mean(&r.sp[b..e]);
                duty.push((stats::mean(&ds.out.t_out[b..e]), d, sp));
            }
        }
        let best = models.and_then(|m| m.models.iter().find(|b| b.room == r.id));
        let model = best.map(|b| crate::fit::derive_parts(&b.room, &b.params, &b.theta, &b.cov_theta, b.channels, ds.rooms.len(), cfg.seed));
        let area = cfg.rooms.iter().find(|c| c.id == r.id).map(|c| c.floor_area_m2).unwrap_or(10.0);
        let p_loop = area * cfg.assumptions.loop_w_per_m2;
        let (ua_out, ua_core) = match best {
            Some(b) => {
                let p = &b.params;
                let h = p.get(P::H).max(1e-6);
                // C_f = P/h (J/K per C/h -> W*h/K); C_a = rho C_f for 2-state, else C_a = P/h
                let c_f_wh = p_loop / h;
                let c_a_wh = if p.n() == 2 { p.get(P::Rho) * c_f_wh } else { c_f_wh };
                let ko3 = p.get(P::Ko) * (1.0 + p.get(P::Kw) * 3.0);
                (ko3 * c_a_wh, (p.get(P::Kb) + p.get(P::Kc)) * c_a_wh)
            }
            None => (f64::NAN, f64::NAN),
        };
        rooms.push(RoomCapacity {
            room: r.id.clone(),
            n_heating_runs: rates.len(),
            empirical_rate: stats::summarize(&rates, cfg.seed),
            rate_vs_dt: reg,
            max_rate_c_per_h: stats::quantile(&rates, 1.0),
            empirical_duty: duty,
            model,
            ua_out_w_per_k: ua_out,
            ua_core_w_per_k: ua_core,
            loop_power_w: p_loop,
            rank_loss: 0,
        });
    }
    // rank by outdoor loss rate per unit area (model k_out)
    let mut order: Vec<usize> = (0..rooms.len()).collect();
    order.sort_by(|&a, &b| {
        let ka = rooms[a].model.as_ref().map(|m| m.k_out_3ms).unwrap_or(f64::NAN);
        let kb = rooms[b].model.as_ref().map(|m| m.k_out_3ms).unwrap_or(f64::NAN);
        kb.partial_cmp(&ka).unwrap_or(std::cmp::Ordering::Equal)
    });
    for (rank, &i) in order.iter().enumerate() {
        rooms[i].rank_loss = rank + 1;
    }
    let cooling = src
        .ok_or_else(|| anyhow::anyhow!("no history source"))
        .and_then(|db| cooling(db, cfg))
        .unwrap_or_else(|e| Cooling { note: format!("cooling analysis failed: {e}"), ..Default::default() });
    Ok(CapacityReport { rooms, heatup_samples: samples, cooling })
}

/// Summer cooling from hourly long-term statistics.
pub fn cooling(db: &dyn HistorySource, cfg: &Config) -> anyhow::Result<Cooling> {
    let om = weather::load_openmeteo(cfg);
    let unit = db.statistics(&cfg.outdoor_unit_stat)?;
    let energy = db.statistics(&cfg.aircon_energy_stat)?;
    let mut unit_pts = Points::default();
    for s in &unit {
        unit_pts.push(s.start_ts as f64 + 1800.0, s.mean);
    }
    let t_ref = |ts: f64| -> f64 {
        match &om {
            Some(o) => o.t.interp(ts, 7200.0),
            None => f64::NAN,
        }
    };
    let mut rooms = Vec::new();
    // hourly maps start_ts -> (active, mean temp)
    let mut active_by_hour: std::collections::BTreeMap<i64, Vec<(f64, f64)>> = Default::default();
    let mut pulled: std::collections::BTreeMap<i64, f64> = Default::default();
    for rc in &cfg.rooms {
        let (Some(req_id), Some(fine)) = (&rc.cooling_request_stat, &rc.fine_sensor) else { continue };
        let req = db.statistics(req_id)?;
        let temp = db.statistics(fine)?;
        let tmap: std::collections::HashMap<i64, f64> = temp.iter().map(|s| (s.start_ts, s.mean)).collect();
        let reqmap: std::collections::HashMap<i64, f64> = req.iter().map(|s| (s.start_ts, s.mean)).collect();
        let mut hours: Vec<i64> = reqmap.keys().copied().collect();
        hours.sort();
        let mut p1 = Vec::new();
        let mut p3 = Vec::new();
        let mut touts = Vec::new();
        let mut active_hours = 0;
        for &h in &hours {
            let a = reqmap.get(&h).copied().unwrap_or(0.0) > 0.5;
            if a {
                active_hours += 1;
                if let Some(t) = tmap.get(&h) {
                    active_by_hour.entry(h).or_default().push((t_ref(h as f64 + 1800.0), *t));
                }
            }
            let prev = reqmap.get(&(h - 3600)).copied().unwrap_or(0.0) > 0.5;
            if a && !prev {
                // pull-down episode starting in hour h; temperature before = mean of previous hour
                let (Some(t0), Some(t1)) = (tmap.get(&(h - 3600)), tmap.get(&(h + 3600))) else { continue };
                let run3 = (1..=3).all(|k| reqmap.get(&(h + k * 3600)).copied().unwrap_or(0.0) > 0.5);
                p1.push(t1 - t0);
                if t1 < t0 {
                    *pulled.entry(h).or_default() += t0 - t1;
                }
                touts.push(t_ref(h as f64 + 1800.0));
                if run3 && let Some(t3) = tmap.get(&(h + 3 * 3600)) {
                    p3.push(t3 - t0);
                }
            }
        }
        let reg = if p1.len() >= 5 { stats::ols(&["t_out"], std::slice::from_ref(&touts), &p1, 1000, cfg.seed) } else { None };
        rooms.push(CoolingRoom {
            room: rc.id.clone(),
            n_pulldowns: p1.len(),
            pulldown_1h: stats::summarize(&p1, cfg.seed),
            pulldown_3h: stats::summarize(&p3, cfg.seed),
            pulldown_vs_tout: reg,
            active_hours,
        });
    }
    // energy per hour vs load
    let mut e_hour = Vec::new();
    let mut load = Vec::new();
    let mut nact = Vec::new();
    let emap: std::collections::HashMap<i64, f64> = energy.iter().map(|s| (s.start_ts, s.sum)).collect();
    for (h, v) in &active_by_hour {
        let (Some(a), Some(b)) = (emap.get(h), emap.get(&(h + 3600))) else { continue };
        let e = b - a;
        if !(0.0..5000.0).contains(&e) {
            continue;
        }
        let l: f64 = v.iter().map(|(to, ti)| (to - ti).max(0.0)).sum();
        if l.is_finite() {
            e_hour.push(e);
            load.push(l);
            nact.push(v.len() as f64);
        }
    }
    let ereg = stats::ols(&["sum(Tout-Tin) over active units", "n_active_units"], &[load.clone(), nact], &e_hour, 1000, cfg.seed);
    // unit sensor bias summer (running vs idle)
    let mut bias_run = Vec::new();
    let mut bias_idle = Vec::new();
    for s in &unit {
        let r = t_ref(s.start_ts as f64 + 1800.0);
        if !r.is_finite() {
            continue;
        }
        if active_by_hour.contains_key(&s.start_ts) {
            bias_run.push(s.mean - r);
        } else {
            bias_idle.push(s.mean - r);
        }
    }
    // Wh per C pulled (all pull-down first hours pooled)
    let mut whpc = Vec::new();
    for (h, dt) in &pulled {
        let (Some(a), Some(b)) = (emap.get(h), emap.get(&(h + 3600))) else { continue };
        if *dt > 0.2 && (0.0..5000.0).contains(&(b - a)) {
            whpc.push((b - a) / dt);
        }
    }
    Ok(Cooling {
        rooms,
        energy_vs_load: ereg,
        wh_per_c_pulled: stats::summarize(&whpc, cfg.seed),
        unit_bias_running: stats::summarize(&bias_run, cfg.seed),
        unit_bias_idle: stats::summarize(&bias_idle, cfg.seed),
        note: "Hourly means only (long-term statistics). Outdoor = Open-Meteo ERA5 (the outdoor-unit sensor \
               reads high, especially while compressors run). Pull-down = change of the hourly mean room \
               temperature from the hour before a unit starts requesting capacity. Energy = hourly increments \
               of the configured outdoor-unit energy counter (units as reported)."
            .into(),
    })
}
