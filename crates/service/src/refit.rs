//! Monthly self-refit.
//!
//! 1. History of every analysed entity is fetched over the WebSocket recorder API
//!    (`history/history_during_period`, `recorder/statistics_during_period`) into memory.
//! 2. The same extraction as the CLI builds the 1-min grid (`core::extract`).
//! 3. Per room the current model structure is re-fitted (warm start) on the first 70 % and
//!    both the current and the new parameters are scored on the held-out last 30 % (1 h / 6 h
//!    k-step RMSE + test log-likelihood). The new parameters are accepted only if they improve
//!    the hold-out error by `min_improvement` and do not lower the test likelihood.
//! 4. If any room changed, the controller parameters are re-optimised by local search within
//!    the comfort bands (hard noticeable-event constraints) and accepted only if the objective
//!    improves without more noticeable events.
//!
//! 5. After a month with cooling data (the month that just ended is one of the site's cooling
//!    months and the site has an aircon) the cooling study is re-run.
//!
//! Everything runs on a small low-priority thread pool (never rayon's global pool); every
//! accepted version is kept for rollback.

use crate::app::Shared;
use crate::ha::iso;
use ha_thermal_core::comfort::RoomComfort;
use ha_thermal_core::config::Config;
use ha_thermal_core::fit::{self, FitResult};
use ha_thermal_core::kalman::Use;
use ha_thermal_core::policy::heating::HeatingParams;
use ha_thermal_core::source::{MemHistory, StatRow, StateRow};
use ha_thermal_sim::scenarios::{StoredModel, StoredModels};
use ha_thermal_sim::{extract, household, optimize};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Refit result of one room.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomRefit {
    /// Room id.
    pub room: String,
    /// The new parameters were accepted.
    pub accepted: bool,
    /// Hold-out error of the current parameters (mean of 1 h and 6 h RMSE, °C).
    pub rmse_old: f64,
    /// Hold-out error of the new parameters (°C).
    pub rmse_new: f64,
    /// Hold-out log-likelihood per observation, current parameters.
    pub ll_old: f64,
    /// Hold-out log-likelihood per observation, new parameters.
    pub ll_new: f64,
    /// Hold-out prediction pairs.
    pub n_test: usize,
    /// Remark (e.g. too little data).
    pub note: String,
}

/// Result of a refit job.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Outcome {
    /// When it ran (unix seconds).
    pub ts: i64,
    /// It completed.
    pub ok: bool,
    /// Summary.
    pub note: String,
    /// Per-room results.
    pub rooms: Vec<RoomRefit>,
    /// New models if any room was accepted.
    pub models: Option<StoredModels>,
    /// New controller parameters if the re-optimisation improved.
    pub params: Option<HeatingParams>,
    /// Re-optimisation summary.
    pub opt: Value,
    /// New cooling study, if run.
    pub cooling: Option<Value>,
    /// Hold-out validation of the new fits.
    pub validation: Vec<fit::Validation>,
}

/// Entities whose state history the analysis needs.
pub fn history_entities(cfg: &Config) -> (Vec<String>, Vec<String>) {
    let mut with_attrs = vec![cfg.weather_entity.clone()];
    let mut plain = Vec::new();
    for r in &cfg.rooms {
        with_attrs.push(r.heater.clone());
        for e in [&r.fine_sensor, &r.aux_sensor, &r.humidity_sensor, &r.aircon].into_iter().flatten() {
            plain.push(e.clone());
        }
        plain.extend(r.activity.iter().map(|a| a.entity.clone()));
    }
    for p in &cfg.persons {
        for e in [&p.person_entity, &p.presence_entity] {
            if !e.is_empty() {
                plain.push(e.clone());
            }
        }
    }
    if !cfg.outdoor_unit_sensor.is_empty() {
        plain.push(cfg.outdoor_unit_sensor.clone());
    }
    plain.sort();
    plain.dedup();
    (with_attrs, plain)
}

/// Statistic ids for the cooling analysis.
pub fn statistic_ids(cfg: &Config) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    for r in &cfg.rooms {
        for e in [&r.fine_sensor, &r.aux_sensor, &r.humidity_sensor, &r.cooling_request_stat, &r.eva_in_stat].into_iter().flatten() {
            v.push(e.clone());
        }
    }
    for e in [&cfg.outdoor_unit_stat, &cfg.aircon_energy_stat] {
        if !e.is_empty() {
            v.push(e.clone());
        }
    }
    // any sensor ids mentioned in the cooling block (plug energy, baseline estimate ...)
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) if (s.starts_with("sensor.") || s.starts_with("input_number.")) && !s.contains(' ') => out.push(s.clone()),
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            Value::Object(o) => o.values().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    walk(&cfg.cooling, &mut v);
    v.sort();
    v.dedup();
    v
}

fn ts_of(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => crate::ha::parse_iso(s),
        _ => None,
    }
}

/// Parse a history/history_during_period result (compressed or full rows) into MemHistory.
pub fn add_history(mem: &mut MemHistory, res: &Value) {
    let Some(o) = res.as_object() else { return };
    for (eid, rows) in o {
        let Some(arr) = rows.as_array() else { continue };
        let mut out = Vec::with_capacity(arr.len());
        let mut last_attrs: Option<String> = None;
        for r in arr {
            let state = r.get("s").or_else(|| r.get("state")).and_then(|v| v.as_str()).unwrap_or("").to_string();
            let ts = r
                .get("lu")
                .and_then(ts_of)
                .or_else(|| r.get("lc").and_then(ts_of))
                .or_else(|| r.get("last_updated").and_then(ts_of))
                .or_else(|| r.get("last_changed").and_then(ts_of));
            let Some(ts) = ts else { continue };
            let a = r.get("a").or_else(|| r.get("attributes"));
            let attrs = match a {
                Some(Value::Object(m)) if !m.is_empty() => Some(Value::Object(m.clone()).to_string()),
                _ => last_attrs.clone(),
            };
            if attrs.is_some() {
                last_attrs = attrs.clone();
            }
            out.push(StateRow { ts, state, attrs });
        }
        mem.states.entry(eid.clone()).or_default().extend(out);
    }
}

/// Parse a recorder/statistics_during_period result into MemHistory.
pub fn add_statistics(mem: &mut MemHistory, res: &Value) {
    let Some(o) = res.as_object() else { return };
    for (id, rows) in o {
        let Some(arr) = rows.as_array() else { continue };
        let f = |r: &Value, k: &str| r.get(k).and_then(|v| v.as_f64()).unwrap_or(f64::NAN);
        let v: Vec<StatRow> = arr
            .iter()
            .filter_map(|r| {
                let s = r.get("start").and_then(ts_of)?;
                // newer HA: milliseconds
                let s = if s > 1e11 { s / 1000.0 } else { s };
                Some(StatRow { start_ts: s as i64, mean: f(r, "mean"), min: f(r, "min"), max: f(r, "max"), state: f(r, "state"), sum: f(r, "sum") })
            })
            .collect();
        mem.stats.entry(id.clone()).or_default().extend(v);
    }
}

/// Fetch the analysis history over the WebSocket API.
pub async fn fetch(sh: &Shared, days: u32, stats_days: u32) -> anyhow::Result<MemHistory> {
    let now = sh.now();
    let start = now - days as f64 * 86_400.0;
    let (wa, plain) = history_entities(&sh.cfg);
    let mut mem = MemHistory::default();
    for chunk in wa.chunks(3) {
        let r = sh.ha.history(chunk, &iso(start), &iso(now), true).await?;
        add_history(&mut mem, &r);
    }
    for chunk in plain.chunks(12) {
        let r = sh.ha.history(chunk, &iso(start), &iso(now), false).await?;
        add_history(&mut mem, &r);
    }
    if stats_days > 0 {
        let ids = statistic_ids(&sh.cfg);
        let s0 = now - stats_days as f64 * 86_400.0;
        for chunk in ids.chunks(10) {
            if let Ok(r) = sh.ha.statistics(chunk, &iso(s0), &iso(now)).await {
                add_statistics(&mut mem, &r);
            }
        }
    }
    for v in mem.states.values_mut() {
        v.sort_by(|a, b| a.ts.total_cmp(&b.ts));
    }
    mem.range = (start, now);
    Ok(mem)
}

/// Monte-Carlo noise allowance when comparing the p95 of noticeable events per week.
pub const MC_P95_TOLERANCE_PER_WEEK: f64 = 0.25;

fn score(v: &fit::Validation) -> f64 {
    let x: Vec<f64> = v.rmse_model.iter().take(2).copied().filter(|x| x.is_finite()).collect();
    if x.is_empty() { f64::NAN } else { x.iter().sum::<f64>() / x.len() as f64 }
}

fn pool(threads: usize) -> Result<rayon::ThreadPool, rayon::ThreadPoolBuildError> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .thread_name(|i| format!("refit-{i}"))
        .start_handler(|_| {
            #[cfg(target_os = "linux")]
            // SAFETY: setpriority on the calling thread (Linux: who = 0 -> calling thread).
            unsafe {
                libc::setpriority(libc::PRIO_PROCESS, 0, 19);
            }
        })
        .build()
}

/// Whether the refit should redo the cooling study: the month that just ended is a cooling
/// month of the site and the site has an aircon (otherwise there is no new cooling data).
pub fn cooling_due(cfg: &Config, now: i64) -> bool {
    let c = ha_thermal_core::time::kst_civil(now);
    let ended = if c.month == 1 { 12 } else { c.month - 1 };
    let months = ha_thermal_core::cooling::site::CoolingSiteCfg::from_value(&cfg.cooling).map(|c| c.months).unwrap_or_default();
    cfg.rooms.iter().any(|r| r.aircon.is_some()) && months.contains(&ended)
}

fn cooling_study(cfg: &Config, mem: &MemHistory) -> Option<Value> {
    match ha_thermal_sim::cooling::run_cli(cfg, mem, 10) {
        Ok(v) if !v.is_null() => Some(v),
        Ok(_) => None,
        Err(e) => {
            tracing::warn!("cooling refit: {e:#}");
            None
        }
    }
}

/// The CPU-heavy part (call from spawn_blocking): heating refit and, when due, the cooling
/// study, both on the low-priority pool.
pub fn compute(
    cfg: &Config,
    rc: &crate::settings::RefitCfg,
    mem: &MemHistory,
    models: &StoredModels,
    params: &HeatingParams,
    comfort: &[RoomComfort],
    now: i64,
) -> Outcome {
    let all = || {
        let mut o = compute_inner(cfg, rc, mem, models, params, comfort, now);
        if cooling_due(cfg, now) {
            o.cooling = cooling_study(cfg, mem);
        }
        o
    };
    match pool(rc.threads) {
        Ok(p) => p.install(all),
        Err(e) => {
            tracing::warn!("refit thread pool unavailable ({e}); running on the calling thread's pool");
            all()
        }
    }
}

fn compute_inner(
    cfg: &Config,
    rc: &crate::settings::RefitCfg,
    mem: &MemHistory,
    models: &StoredModels,
    params: &HeatingParams,
    comfort: &[RoomComfort],
    now: i64,
) -> Outcome {
    let mut out = Outcome { ts: now, ..Default::default() };
    let ds = match extract::extract(mem, cfg) {
        Ok(d) => d,
        Err(e) => {
            out.note = format!("extract failed: {e:#}");
            return out;
        }
    };
    if ds.grid.n < 3 * 1440 {
        out.note = format!("too little history ({:.1} d)", ds.grid.n as f64 / 1440.0);
        return out;
    }
    let fds = fit::prepare(&ds, cfg, models.rule);
    let mut new_models = models.clone();
    let mut changed = false;
    for d in &fds {
        let Some((mi, cur)) = models.models.iter().enumerate().find(|(_, m)| m.room == d.room) else { continue };
        let n = d.steps.len();
        let cut = (n as f64 * 0.7) as usize;
        let test: Vec<bool> = (0..n).map(|j| j >= cut).collect();
        let mask: Vec<Use> = test.iter().map(|&t| if t { Use::Skip } else { Use::Fit }).collect();
        let kind = cur.params.kind;
        let fr_new = fit::fit_room_init(d, kind, models.rule, cfg.seed, Some(&mask), rc.fit_budget, false, Some(&cur.params));
        let fr_old = FitResult {
            room: d.room.clone(),
            kind,
            rule: models.rule,
            params: cur.params.clone(),
            loglik: f64::NAN,
            n_obs: 0,
            k: 0,
            aic: f64::NAN,
            bic: f64::NAN,
            evals: 0,
            se: vec![],
            theta: cur.theta.clone(),
            cov_theta: cur.cov_theta.clone(),
        };
        let vo = fit::validate(&fr_old, d, &test, "refit hold-out (current)");
        let vn = fit::validate(&fr_new, d, &test, "refit hold-out (new)");
        let (so, snn) = (score(&vo), score(&vn));
        let accepted = snn.is_finite() && so.is_finite() && snn < so * (1.0 - rc.min_improvement) && vn.test_loglik_per_obs >= vo.test_loglik_per_obs - 1e-3;
        let mut note = String::new();
        if accepted {
            // standard errors at the accepted optimum (for parameter-uncertainty Monte-Carlo)
            let se = fit::fit_room_init(d, kind, models.rule, cfg.seed + 11, Some(&mask), rc.fit_budget / 4, true, Some(&fr_new.params));
            let (params, theta, cov) =
                if se.loglik >= fr_new.loglik { (se.params, se.theta, se.cov_theta) } else { (fr_new.params.clone(), se.theta, se.cov_theta) };
            if let Some(slot) = new_models.models.get_mut(mi) {
                *slot = StoredModel { room: d.room.clone(), params, channels: cur.channels, theta, cov_theta: cov };
            }
            changed = true;
        } else if !snn.is_finite() {
            note = "not enough hold-out data".into();
        }
        out.rooms.push(RoomRefit {
            room: d.room.clone(),
            accepted,
            rmse_old: so,
            rmse_new: snn,
            ll_old: vo.test_loglik_per_obs,
            ll_new: vn.test_loglik_per_obs,
            n_test: vn.n.first().copied().unwrap_or(0),
            note,
        });
        out.validation.push(vn);
    }
    if changed {
        out.models = Some(new_models.clone());
    }
    if rc.optimize {
        let hist = household::from_history(&ds, cfg);
        let ctx = optimize::Ctx { cfg, models: if changed { &new_models } else { models }, comfort, seed_nights: hist.nights.clone(), seed_t0: hist.t0 };
        let nominal: Vec<_> = ha_thermal_sim::scenarios::nominal_scenarios(&ds, cfg).into_iter().map(|s| (s, cfg.seed)).collect();
        let mc = ha_thermal_sim::scenarios::mc_scenarios(&ds, cfg, rc.opt_mc, cfg.seed ^ 0xB);
        let (s0, nom0, _) = optimize::evaluate(params, &ctx, &nominal, &mc);
        let (best, sb, _, evals, nom_b, _) = optimize::stage_c(&ds, &ctx, params, rc.opt_rounds, rc.opt_mc);
        // accept only a strict improvement: better objective, no more noticeable events on the
        // recorded period or in any nominal scenario, and no worse Monte-Carlo tail
        let hist_ok = nom_b.first().map(|r| r.violations) <= nom0.first().map(|r| r.violations);
        let better = sb.objective < s0.objective - 1e-6
            && sb.nominal_violations <= s0.nominal_violations
            && hist_ok
            && sb.mc_violations_week_p95 <= s0.mc_violations_week_p95 + MC_P95_TOLERANCE_PER_WEEK;
        out.opt = json!({"objective_start": s0.objective, "objective_best": sb.objective, "violations_start": s0.nominal_violations, "violations_best": sb.nominal_violations,
                          "mc_p95_week_start": s0.mc_violations_week_p95, "mc_p95_week_best": sb.mc_violations_week_p95, "evals": evals, "accepted": better});
        if better {
            out.params = Some(best);
        }
    }
    out.ok = true;
    out.note = format!(
        "{} of {} room models updated{}",
        out.rooms.iter().filter(|r| r.accepted).count(),
        out.rooms.len(),
        if out.params.is_some() { ", controller parameters re-tuned" } else { "" }
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_cooling_study_reruns_only_after_a_cooling_month() {
        let mut cfg = Config::default();
        let at = |s: &str| ha_thermal_core::time::parse_kst(s).unwrap_or_default();
        let with_aircon = cfg.rooms.iter().any(|r| r.aircon.is_some());
        assert_eq!(cooling_due(&cfg, at("2026-08-01 02:00")), with_aircon, "July just ended");
        assert!(!cooling_due(&cfg, at("2026-12-01 02:00")), "November has no cooling data");
        assert!(!cooling_due(&cfg, at("2026-05-01 02:00")), "April is not a cooling month");
        cfg.rooms.iter_mut().for_each(|r| r.aircon = None);
        assert!(!cooling_due(&cfg, at("2026-08-01 02:00")), "no aircon, no study");
    }
    #[test]
    fn parses_compressed_history_and_statistics() {
        let mut m = MemHistory::default();
        add_history(
            &mut m,
            &json!({"climate.a": [{"s": "heat", "a": {"temperature": 20}, "lu": 1795792800.5}, {"s": "heat", "a": {"temperature": 21}, "lu": 1795793000.0}],
                                     "light.b": [{"s": "on", "lu": 1795792800.0}, {"s": "off", "lu": 1795792900.0}]}),
        );
        assert_eq!(m.states["climate.a"].len(), 2);
        assert!(m.states["climate.a"][1].attrs.as_ref().unwrap().contains("21"));
        assert_eq!(m.states["light.b"][1].state, "off");
        add_statistics(&mut m, &json!({"sensor.x": [{"start": 1795792800000.0, "mean": 1.5, "sum": 3.0}]}));
        assert_eq!(m.stats["sensor.x"][0].start_ts, 1795792800);
    }
}
