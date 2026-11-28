//! Scenario sets and policy comparison (`simulate` command) on top of the simulator.

use crate::adapter::CoreHeating;
use crate::comfort::{self, RoomComfort};
use crate::config::Config;
use crate::extract::Dataset;
use crate::fit::FitReport;
use crate::household::{self, Perturb, Scenario, WeatherShift};
use crate::model::{Channels, Params};
use crate::rng::Rng;
use crate::sim::{self, FixedSchedule, Plant, Policy, Replay, SimOpts, SimResult};
use crate::stats;
use crate::thermostat::Rule;
use ha_thermal_core::policy::heating::{HaParams, SleepDetect};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

/// Fitted model as stored in out/models.json (consumed by simulate/optimize).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredModel {
    pub room: String,
    pub params: Params,
    pub channels: Channels,
    pub theta: Vec<f64>,
    pub cov_theta: Vec<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredModels {
    pub rule: Rule,
    pub models: Vec<StoredModel>,
}

pub fn store_models(fr: &FitReport, ds: &Dataset) -> StoredModels {
    StoredModels {
        rule: fr.rule,
        models: fr
            .best
            .iter()
            .map(|b| {
                let rd = ds.room(&b.room).unwrap();
                StoredModel {
                    room: b.room.clone(),
                    params: b.params.clone(),
                    channels: Channels { fine: rd.y_fine.iter().any(|x| x.is_finite()), aux: rd.y_aux.iter().any(|x| x.is_finite()) },
                    theta: b.theta.clone(),
                    cov_theta: b.cov_theta.clone(),
                }
            })
            .collect(),
    }
}

impl StoredModels {
    pub fn plant(&self) -> Plant {
        sim::plant_from_fit(self.models.iter().map(|m| m.params.clone()).collect(), self.rule)
    }

    /// Plant with parameters drawn from the (Laplace) posterior.
    pub fn plant_draw(&self, seed: u64) -> Plant {
        let mut rng = Rng::new(seed);
        let models = self
            .models
            .iter()
            .map(|m| {
                let free = Params::free(m.params.kind, m.channels);
                let n = free.len();
                if m.cov_theta.len() != n * n || m.theta.len() != n {
                    return m.params.clone();
                }
                let cov = crate::linalg::Mat { r: n, c: n, d: m.cov_theta.clone() };
                let Some(l) = cov.cholesky() else { return m.params.clone() };
                // moderate draws (truncated at +-1.5 sd): the Laplace approximation in the bounded
                // logistic coordinates has heavy tails for the prior-dominated directions
                let z: Vec<f64> = (0..n).map(|_| rng.normal().clamp(-1.5, 1.5)).collect();
                let th: Vec<f64> = (0..n)
                    .map(|i| {
                        // directions the data do not identify (sd > 1.5 in logistic coordinates)
                        // stay at the MAP value instead of sampling the flat box
                        if m.cov_theta[i * n + i] > 2.25 { m.theta[i] } else { m.theta[i] + (0..=i).map(|j| l[(i, j)] * z[j]).sum::<f64>() }
                    })
                    .collect();
                // only perturb the dynamic parameters
                let drawn = Params::from_theta(m.params.kind, &m.params, &free, &th);
                let mut p = m.params.clone();
                for k in free {
                    if !crate::model::is_meas(k) {
                        p.set(k, drawn.get(k));
                    }
                }
                p
            })
            .collect();
        sim::plant_from_fit(models, self.rule)
    }
}

pub fn load_models(cfg: &Config) -> anyhow::Result<StoredModels> {
    let s = std::fs::read_to_string(cfg.out_dir.join("models.json")).map_err(|e| anyhow::anyhow!("run `ha-thermal fit` first ({e})"))?;
    Ok(serde_json::from_str(&s)?)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McSummary {
    pub policy: String,
    pub scenario_set: String,
    pub n: usize,
    pub violations_mean: f64,
    pub violations_p95: f64,
    pub violations_max: f64,
    pub by_type_p95: Vec<(String, f64)>,
    pub cold_awake_dh_p95: f64,
    pub kwh_mean: f64,
    pub kwh_p95: f64,
    pub cmds_per_day_p95: f64,
    pub ttc_wake_p95: f64,
    pub reactions_p95: f64,
    pub violations_per_week_p95: f64,
}

pub fn summarize_mc(policy: &str, set: &str, rs: &[SimResult]) -> McSummary {
    let v: Vec<f64> = rs.iter().map(|r| r.violations as f64).collect();
    let vw: Vec<f64> = rs.iter().map(|r| r.violations as f64 / r.days.max(1e-9) * 7.0).collect();
    let types: Vec<String> = rs.first().map(|r| r.violations_by_type.iter().map(|t| t.0.clone()).collect()).unwrap_or_default();
    McSummary {
        policy: policy.into(),
        scenario_set: set.into(),
        n: rs.len(),
        violations_mean: stats::mean(&v),
        violations_p95: stats::quantile(&v, 0.95),
        violations_max: stats::quantile(&v, 1.0),
        by_type_p95: types
            .iter()
            .enumerate()
            .map(|(i, t)| (t.clone(), stats::quantile(&rs.iter().map(|r| r.violations_by_type[i].1 as f64).collect::<Vec<_>>(), 0.95)))
            .collect(),
        cold_awake_dh_p95: stats::quantile(&rs.iter().map(|r| r.cold_awake_dh).collect::<Vec<_>>(), 0.95),
        kwh_mean: stats::mean(&rs.iter().map(|r| r.kwh / r.days.max(1e-9)).collect::<Vec<_>>()),
        kwh_p95: stats::quantile(&rs.iter().map(|r| r.kwh / r.days.max(1e-9)).collect::<Vec<_>>(), 0.95),
        cmds_per_day_p95: stats::quantile(&rs.iter().map(|r| r.commands_per_day).collect::<Vec<_>>(), 0.95),
        ttc_wake_p95: stats::quantile(&rs.iter().map(|r| r.ttc_wake_p95).collect::<Vec<_>>(), 0.95),
        reactions_p95: stats::quantile(&rs.iter().map(|r| r.reactions as f64).collect::<Vec<_>>(), 0.95),
        violations_per_week_p95: stats::quantile(&vw, 0.95),
    }
}

/// Deterministic stress scenarios built from history.
pub fn nominal_scenarios(ds: &Dataset, cfg: &Config) -> Vec<Scenario> {
    let base = household::from_history(ds, cfg);
    let mut cold = base.clone();
    cold.name = "cold snap (mean -10C, wind +5 m/s)".into();
    household::shift_weather(&mut cold, WeatherShift { mean_to: Some(-10.0), add: 0.0, wind_mult: 1.0, wind_add: 5.0, solar_mult: 1.0 });
    let mut cold2 = base.clone();
    cold2.name = "severe cold (mean -15C, wind x2)".into();
    household::shift_weather(&mut cold2, WeatherShift { mean_to: Some(-15.0), add: 0.0, wind_mult: 2.0, wind_add: 0.0, solar_mult: 0.5 });
    let mut warm = base.clone();
    warm.name = "warm spell (mean +14C)".into();
    household::shift_weather(&mut warm, WeatherShift { mean_to: Some(14.0), add: 0.0, wind_mult: 1.0, wind_add: 0.0, solar_mult: 1.0 });
    vec![base, cold, cold2, warm]
}

/// Monte-Carlo scenario set: perturbed history + synthetic fortnights with realistic
/// behaviour noise, cold-shifted weather on half of them, and plant parameter draws.
pub fn mc_scenarios(ds: &Dataset, cfg: &Config, n: usize, seed: u64) -> Vec<(Scenario, u64)> {
    let pert = Perturb::realistic();
    let sleepers = household::default_sleepers(cfg);
    let start_day = crate::time::kst_day_index(ds.grid.t0) + 1;
    (0..n)
        .map(|k| {
            let s = seed.wrapping_add(k as u64 * 7_919);
            let mut sc = if k % 3 == 0 {
                let mut h = household::from_history(ds, cfg);
                household::perturb_history(cfg, &mut h, &pert, s);
                h.name = format!("history+noise #{k}");
                h
            } else {
                household::synthetic(
                    cfg,
                    &format!("synthetic 14 d #{k}"),
                    start_day,
                    14,
                    (&ds.out.t_out, &ds.out.wind_ms, &ds.out.ghi.iter().map(|g| g / 1000.0).collect::<Vec<_>>()),
                    &sleepers,
                    &pert,
                    s,
                )
            };
            if k % 2 == 1 {
                let mut rng = Rng::new(s ^ 99);
                let shift = -rng.range(3.0, 12.0);
                household::shift_weather(&mut sc, WeatherShift { mean_to: None, add: shift, wind_mult: 1.0 + rng.uniform(), wind_add: 0.0, solar_mult: 1.0 });
                sc.name.push_str(&format!(" cold{shift:.0}"));
            }
            (sc, s)
        })
        .collect()
}

pub fn ha_policy(p: &HaParams, label: &str, cfg: &Config, seed_nights: &[household::Night], seed_t0: i64, enforce_guard: bool) -> CoreHeating {
    let mut a = CoreHeating::new(p, label, cfg, seed_nights, seed_t0);
    a.enforce_guard = enforce_guard;
    a
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SimulationReport {
    pub nominal: Vec<SimResult>,
    pub mc: Vec<McSummary>,
    pub variants: Vec<McSummary>,
    pub validation: Vec<(String, f64, f64, f64)>,
    pub comfort: Vec<RoomComfort>,
    pub evidence: Vec<comfort::EvidenceBand>,
    pub findings: Vec<String>,
}

pub enum PolicyKind {
    Baseline,
    Fixed,
    Ha(Box<HaParams>, String),
    /// production behaviour: the command guard's verdict is applied to every intent
    HaGuarded(Box<HaParams>, String),
}

pub fn make_policy(k: &PolicyKind, cfg: &Config, comfort: &[RoomComfort], _sc: &Scenario, seed_nights: &[household::Night], seed_t0: i64) -> Box<dyn Policy> {
    match k {
        PolicyKind::Baseline => Box::new(Replay::new(cfg.rooms.len())),
        PolicyKind::Fixed => {
            Box::new(FixedSchedule::new(comfort.iter().map(|c| c.awake as i32).collect(), comfort.iter().map(|c| c.deep.unwrap_or(c.idle) as i32).collect()))
        }
        PolicyKind::Ha(p, l) => Box::new(ha_policy(p, l, cfg, seed_nights, seed_t0, false)),
        PolicyKind::HaGuarded(p, l) => Box::new(ha_policy(p, l, cfg, seed_nights, seed_t0, true)),
    }
}

/// Run one policy over a list of scenarios in parallel.
pub fn run_set(
    cfg: &Config,
    models: &StoredModels,
    comfort: &[RoomComfort],
    kind: &PolicyKind,
    set: &[(Scenario, u64)],
    seed_nights: &[household::Night],
    seed_t0: i64,
    param_draws: bool,
) -> Vec<SimResult> {
    set.par_iter()
        .map(|(sc, s)| {
            let plant = if param_draws { models.plant_draw(*s) } else { models.plant() };
            let mut pol = make_policy(kind, cfg, comfort, sc, seed_nights, seed_t0);
            let (r, _) = sim::simulate(cfg, &plant, comfort, sc, pol.as_mut(), &SimOpts::default());
            r
        })
        .collect()
}

/// Rule variants around `base`; `generated` = an optional reference parameter set (e.g. the
/// first generated YAML) listed first.
pub fn variants(base: &HaParams, generated: Option<&HaParams>) -> Vec<(String, HaParams)> {
    let mut v = Vec::new();
    if let Some(g) = generated {
        v.push(("reference parameter set (as first generated)".to_string(), g.clone()));
    }
    v.push(("reference: tuned/base".to_string(), base.clone()));
    for det in [SleepDetect::Activity, SleepDetect::Hybrid, SleepDetect::Window] {
        if det != base.sleep_detect {
            let mut p = base.clone();
            p.sleep_detect = det;
            v.push((format!("reference but sleep detection = {det:?}"), p));
        }
    }
    let mut f = base.clone();
    f.fix_quiet_deep = !f.fix_quiet_deep;
    v.push((format!("reference but quiet-hours deep fix = {}", f.fix_quiet_deep), f));
    let mut nl = base.clone();
    nl.lazy_margin = if base.lazy_margin == 0.0 { 1.0 } else { 0.0 };
    v.push((format!("reference but lazy margin = {}", nl.lazy_margin), nl));
    let mut rl = base.clone();
    rl.share_rate_limit = !rl.share_rate_limit;
    v.push((format!("reference but away shares 30-min budget = {}", rl.share_rate_limit), rl));
    let mut aw = base.clone();
    aw.away_min_outdoor = Some(0.0);
    v.push(("reference but away allowed when outdoor >= 0 C".to_string(), aw));
    let mut aw2 = base.clone();
    aw2.away_min_outdoor = None;
    v.push(("reference but away always allowed (as generated)".to_string(), aw2));
    let mut dw = base.clone();
    dw.target_dwell_min = if base.target_dwell_min > 0.0 { 0.0 } else { 30.0 };
    v.push((format!("reference but target dwell = {} min", dw.target_dwell_min), dw));
    let mut idle = base.clone();
    for r in idle.rooms.values_mut() {
        r.idle = r.awake - 1.0;
    }
    v.push(("reference but idle setback I = A-1 everywhere".to_string(), idle));
    let mut deep = base.clone();
    for r in deep.rooms.values_mut() {
        if r.sleep {
            r.deep = (r.awake - 2.0).max(18.0);
        }
    }
    v.push(("reference but deep sleep D = A-2".to_string(), deep));
    v
}
