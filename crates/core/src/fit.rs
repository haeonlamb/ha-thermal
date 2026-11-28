//! `fit`: maximum-likelihood grey-box model identification per room, deadband-rule profile
//! likelihood, model selection (AIC/BIC), out-of-sample validation and derived physics.

use crate::config::Config;
use crate::extract::{Dataset, MODE_HEAT};
use crate::kalman::{self, FitData, Step, Use};
use crate::model::{self, Channels, DiscCache, Input, ModelKind, P, Params};
use crate::optim::{self, CmaOpts};
use crate::rng::Rng;
use crate::stats;
use crate::thermostat::{self, Rule};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FitResult {
    pub room: String,
    pub kind: ModelKind,
    pub rule: Rule,
    pub params: Params,
    pub loglik: f64,
    pub n_obs: usize,
    pub k: usize,
    pub aic: f64,
    pub bic: f64,
    pub evals: usize,
    /// free parameter names and their standard errors / 95% CI (physical units)
    pub se: Vec<(String, f64, f64, [f64; 2])>,
    pub theta: Vec<f64>,
    pub cov_theta: Vec<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Validation {
    pub room: String,
    pub kind: ModelKind,
    pub fold: String,
    pub horizons_h: Vec<f64>,
    pub rmse_model: Vec<f64>,
    pub rmse_persistence: Vec<f64>,
    pub n: Vec<usize>,
    pub channel: String,
    pub ljung_box: stats::LjungBox,
    pub test_loglik_per_obs: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Derived {
    pub room: String,
    pub tau_fast_h: f64,
    pub tau_slow_h: f64,
    pub tau_ci: [[f64; 2]; 2],
    /// loss rate to outdoor at 3 m/s wind (1/h) and to the building core (1/h)
    pub k_out_3ms: f64,
    pub k_core: f64,
    /// free-float cooling rate at Tin-Tout = 20 K, Tin 21 (C/h) with core coupling included
    pub free_cool_rate_c_per_h: f64,
    /// lag: minutes from loop open (equilibrium start) to +0.2 C and +1 C air rise at To=0
    pub lag_02_min: f64,
    pub lag_1c_min: f64,
    pub lag_1c_ci: [f64; 2],
    /// mean heat-up rate (C/h) over the first 2 h of continuous heating
    pub heatup_rate_2h: f64,
    pub heatup_rate_ci: [f64; 2],
    /// max sustainable air temp with loop permanently open as a + b*To
    pub tmax_intercept: f64,
    pub tmax_slope: f64,
    /// balance points (outdoor C below which the room cannot hold the target), alone and with all rooms heating
    pub balance_point: Vec<(f64, f64, [f64; 2], f64)>,
    /// steady-state required duty (0..1) at To = -10, -5, 0, 5, 10 for 21 C
    pub duty_21: Vec<(f64, f64)>,
    pub free_float_eq_at_0c: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FitReport {
    pub rule_profile: Vec<(String, f64, Vec<(String, f64)>)>,
    pub rule: Rule,
    pub selection: Vec<FitResult>,
    pub best: Vec<FitResult>,
    pub validation: Vec<Validation>,
    pub derived: Vec<Derived>,
    pub synthetic_check: Option<SyntheticCheck>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyntheticCheck {
    pub truth: Vec<(String, f64)>,
    pub estimate: Vec<(String, f64, f64)>,
    pub max_rel_err_dynamic: f64,
}

/// Build the 5-min model data for every room for a given controller rule.
pub fn prepare(ds: &Dataset, cfg: &Config, rule: Rule) -> Vec<FitData> {
    let k = (cfg.model_dt_s / ds.grid.dt).max(1) as usize;
    let nsteps = ds.grid.n / k;
    let us: Vec<Vec<f64>> = ds.rooms.iter().map(|r| thermostat::emulate(rule, &r.y_heater, &r.sp, &r.mode)).collect();
    // thermostat-scale temperature per room for coupling (fine - median offset, else heater)
    let scale: Vec<Vec<f64>> = ds
        .rooms
        .iter()
        .map(|r| {
            let diffs: Vec<f64> =
                (0..ds.grid.n).filter(|&i| r.y_fine[i].is_finite() && r.y_heater[i].is_finite()).map(|i| r.y_fine[i] - r.y_heater[i]).collect();
            let off = stats::median(&diffs);
            (0..ds.grid.n).map(|i| if r.y_fine[i].is_finite() && off.is_finite() { r.y_fine[i] - off } else { r.y_heater[i] }).collect()
        })
        .collect();
    let mean_block = |v: &[f64], b: usize| -> f64 {
        let s = &v[b * k..((b + 1) * k).min(v.len())];
        stats::mean(s)
    };
    ds.rooms
        .iter()
        .enumerate()
        .map(|(ri, r)| {
            let ch = Channels { fine: r.y_fine.iter().any(|x| x.is_finite()), aux: r.y_aux.iter().any(|x| x.is_finite()) };
            let mut steps = Vec::with_capacity(nsteps);
            let mut t = Vec::with_capacity(nsteps);
            for b in 0..nsteps.saturating_sub(1) {
                let end = (b + 1) * k; // observation index at step end
                let u = mean_block(&us[ri], b);
                let mut n_other = 0.0;
                let mut toth = Vec::new();
                for (oj, uo) in us.iter().enumerate() {
                    if oj != ri {
                        n_other += mean_block(uo, b);
                        let tv = mean_block(&scale[oj], b);
                        if tv.is_finite() {
                            toth.push(tv);
                        }
                    }
                }
                let ac = mean_block(&r.ac_on, b);
                let inp = Input {
                    u: if u.is_finite() { u } else { 0.0 },
                    t_out: mean_block(&ds.out.t_out, b),
                    wind: mean_block(&ds.out.wind_ms, b).max(0.0),
                    solar: mean_block(&ds.out.ghi, b) / 1000.0,
                    n_other,
                    t_oth: stats::mean(&toth),
                };
                let inp = Input {
                    t_out: if inp.t_out.is_finite() { inp.t_out } else { 5.0 },
                    wind: if inp.wind.is_finite() { inp.wind } else { 3.0 },
                    solar: if inp.solar.is_finite() { inp.solar } else { 0.0 },
                    ..inp
                };
                steps.push(Step { inp, y_fine: r.y_fine[end], y_h: r.y_heater[end], y_aux: r.y_aux[end], extra_q: if ac > 0.05 { 4.0 } else { 0.0 } });
                t.push(ds.grid.t(end));
            }
            FitData { room: r.id.clone(), dt_h: (k as i64 * ds.grid.dt) as f64 / 3600.0, t, steps, ch }
        })
        .collect()
}

fn init_params(kind: ModelKind, d: &FitData) -> Params {
    let mut p = Params::defaults(kind);
    let diffs: Vec<f64> = d.steps.iter().filter(|s| s.y_fine.is_finite() && s.y_h.is_finite()).map(|s| s.y_fine - s.y_h).collect();
    if !diffs.is_empty() {
        p.set(P::BFine, stats::median(&diffs));
    }
    let ad: Vec<f64> = d.steps.iter().filter(|s| s.y_aux.is_finite() && s.y_h.is_finite()).map(|s| s.y_aux - s.y_h).collect();
    if !ad.is_empty() {
        p.set(P::BAux, stats::median(&ad));
    }
    if kind.nstate() == 1 {
        p.set(P::H, 0.5);
    }
    p
}

/// Weakly-informative priors (MAP estimation). Log-normal on rates, normal on the core
/// temperature; measurement parameters are left flat. Scales are wide (factor ~3 at 1 sd).
pub fn neg_log_prior(p: &Params, free: &[P]) -> f64 {
    let mut s = 0.0;
    let ln = |x: f64, med: f64, sd: f64| {
        let z = (x.max(1e-12).ln() - med.ln()) / sd;
        0.5 * z * z
    };
    for &k in free {
        let x = p.get(k);
        s += match k {
            P::Kfa => ln(x, 1.0, 1.2),
            P::Rho => ln(x, 0.3, 1.2),
            P::H => ln(x, 2.0, 1.2),
            P::Ko => ln(x, 0.02, 1.2),
            P::Kw => ln(x, 0.03, 1.5),
            P::Gs => ln(x, 0.5, 1.5),
            P::Kb => ln(x, 0.05, 1.2),
            P::Beta => ln(x, 0.2, 1.0),
            P::Kc => ln(x, 0.05, 1.5),
            P::Tcore => 0.5 * ((x - 21.0) / 3.0).powi(2),
            // the ceiling/wall offset drifts slowly (~0.2 C per day): keeps the random walk from
            // absorbing the fast thermal response that identifies the heating gain
            P::SigB => ln(x, 0.1, 1.0),
            P::TauB => ln(x, 3.0, 1.5),
            _ => 0.0,
        };
    }
    s
}

pub fn negloglik(p: &Params, d: &FitData, mask: Option<&[Use]>) -> (f64, usize) {
    let mut cache = DiscCache::new(d.dt_h, true);
    let o = kalman::filter(p, d, &mut cache, mask, false);
    if !o.loglik.is_finite() {
        return (1e12, o.n_obs);
    }
    (-o.loglik, o.n_obs)
}

pub fn fit_room(d: &FitData, kind: ModelKind, rule: Rule, seed: u64, mask: Option<&[Use]>, budget: usize, with_se: bool) -> FitResult {
    fit_room_init(d, kind, rule, seed, mask, budget, with_se, None)
}

/// Initial values for `kind` taken from another fitted model (warm start); parameters the
/// source does not have keep their defaults.
pub fn warm(kind: ModelKind, from: &Params, d: &FitData) -> Params {
    let mut p = init_params(kind, d);
    let src_free = Params::free(from.kind, d.ch);
    for k in Params::free(kind, d.ch) {
        if src_free.contains(&k) && (kind.nstate() == from.kind.nstate() || crate::model::is_meas(k)) {
            p.set(k, from.get(k));
        }
    }
    p
}

pub fn fit_room_init(
    d: &FitData,
    kind: ModelKind,
    rule: Rule,
    seed: u64,
    mask: Option<&[Use]>,
    budget: usize,
    with_se: bool,
    init: Option<&Params>,
) -> FitResult {
    let base = match init {
        Some(p) => warm(kind, p, d),
        None => init_params(kind, d),
    };
    let free = Params::free(kind, d.ch);
    let th0 = base.to_theta(&free);
    let obj = |th: &[f64]| -> f64 {
        let p = Params::from_theta(kind, &base, &free, th);
        let (nll, _) = negloglik(&p, d, mask);
        nll + neg_log_prior(&p, &free) + 0.01 * th.iter().map(|x| x * x).sum::<f64>()
    };
    let o = CmaOpts { sigma0: 1.0, max_evals: budget, seed, ..Default::default() };
    let r = optim::cmaes_restarts(&obj, &th0, &o, 2);
    let nm = optim::nelder_mead(&obj, &r.x, 0.2, budget / 3, 1e-10);
    let (xb, evals) = if nm.f < r.f { (nm.x, r.evals + nm.evals) } else { (r.x, r.evals + nm.evals) };
    let params = Params::from_theta(kind, &base, &free, &xb);
    let (nll, nobs) = negloglik(&params, d, mask);
    let kpar = free.len();
    let mut se = Vec::new();
    let mut cov_theta = Vec::new();
    if with_se {
        let h = optim::hessian(&obj, &xb, 1e-3);
        let n = h.r;
        // regularise: floor eigenvalues
        let (ev, vecs) = crate::linalg::sym_eigen(&h);
        let mut cov = crate::linalg::Mat::zeros(n, n);
        for k in 0..n {
            let l = ev[k].max(1e-6);
            for i in 0..n {
                for j in 0..n {
                    cov[(i, j)] += vecs[(i, k)] * vecs[(j, k)] / l;
                }
            }
        }
        cov_theta = cov.d.clone();
        for (i, &p) in free.iter().enumerate() {
            let sd_th = cov[(i, i)].max(0.0).sqrt();
            let mut lo = xb.clone();
            lo[i] -= 1.96 * sd_th;
            let mut hi = xb.clone();
            hi[i] += 1.96 * sd_th;
            let plo = Params::from_theta(kind, &base, &free, &lo).get(p);
            let phi = Params::from_theta(kind, &base, &free, &hi).get(p);
            se.push((model::SPECS[p as usize].name.to_string(), params.get(p), params.dx_dtheta(p).abs() * sd_th, [plo.min(phi), plo.max(phi)]));
        }
    }
    FitResult {
        room: d.room.clone(),
        kind,
        rule,
        params,
        loglik: -nll,
        n_obs: nobs,
        k: kpar,
        aic: 2.0 * nll + 2.0 * kpar as f64,
        bic: 2.0 * nll + kpar as f64 * (nobs.max(1) as f64).ln(),
        evals,
        se,
        theta: xb,
        cov_theta,
    }
}

/// k-step-ahead validation on the masked-out part with parameters fitted on the rest.
pub fn validate(fr: &FitResult, d: &FitData, test: &[bool], fold: &str) -> Validation {
    let mut cache = DiscCache::new(d.dt_h, true);
    let mask: Vec<Use> = test.iter().map(|_| Use::Update).collect();
    let o = kalman::filter(&fr.params, d, &mut cache, Some(&mask), true);
    let horizons = [12usize, 72, 144];
    let use_fine = d.ch.fine;
    let mut rm = Vec::new();
    let mut rp = Vec::new();
    let mut ns = Vec::new();
    for &h in &horizons {
        let mut em = Vec::new();
        let mut ep = Vec::new();
        for k in (0..d.steps.len()).step_by(6) {
            if !test[k] || k + h >= d.steps.len() || !test[k + h] {
                continue;
            }
            let Some(xp) = kalman::predict_ahead(&fr.params, d, &mut cache, o.x[k], k, h) else { continue };
            let s0 = &d.steps[k];
            let s1 = &d.steps[k + h];
            if use_fine {
                if s1.y_fine.is_finite() && s0.y_fine.is_finite() && s1.extra_q == 0.0 {
                    em.push(xp[0] + xp[2] - s1.y_fine);
                    ep.push(s0.y_fine - s1.y_fine);
                }
            } else if s1.y_h.is_finite() && s0.y_h.is_finite() {
                em.push(xp[0] - s1.y_h);
                ep.push(s0.y_h - s1.y_h);
            }
        }
        rm.push(stats::rmse(&em));
        rp.push(stats::rmse(&ep));
        ns.push(em.len());
    }
    let innov: Vec<f64> = (0..d.steps.len()).filter(|&k| test[k]).map(|k| if use_fine { o.innov_fine[k] } else { o.resid_h[k] }).collect();
    let lb = stats::ljung_box(&innov, 12, 0);
    // test log-likelihood per observation
    let tmask: Vec<Use> = test.iter().map(|&t| if t { Use::Fit } else { Use::Update }).collect();
    let mut c2 = DiscCache::new(d.dt_h, true);
    let o2 = kalman::filter(&fr.params, d, &mut c2, Some(&tmask), false);
    Validation {
        room: d.room.clone(),
        kind: fr.kind,
        fold: fold.into(),
        horizons_h: horizons.iter().map(|&h| h as f64 * d.dt_h).collect(),
        rmse_model: rm,
        rmse_persistence: rp,
        n: ns,
        channel: if use_fine { "fine (0.1C)".into() } else { "heater (1C)".into() },
        ljung_box: lb,
        test_loglik_per_obs: o2.loglik / o2.n_obs.max(1) as f64,
    }
}

/// Physics summaries with Monte-Carlo uncertainty from the parameter covariance.
pub fn derive(fr: &FitResult, d: &FitData, n_rooms: usize, seed: u64) -> Derived {
    derive_parts(&fr.room, &fr.params, &fr.theta, &fr.cov_theta, d.ch, n_rooms, seed)
}

pub fn derive_parts(room: &str, params: &Params, theta: &[f64], cov_theta: &[f64], ch: Channels, n_rooms: usize, seed: u64) -> Derived {
    struct Fr<'a> {
        room: &'a str,
        theta: &'a [f64],
    }
    let fr = Fr { room, theta };
    let kind = params.kind;
    let free = Params::free(kind, ch);
    let base = params.clone();
    let n = free.len();
    let chol = if cov_theta.len() == n * n && theta.len() == n { crate::linalg::Mat { r: n, c: n, d: cov_theta.to_vec() }.cholesky() } else { None };
    let mut rng = Rng::new(seed);
    let mut draws = vec![params.clone()];
    if let Some(l) = &chol {
        for _ in 0..200 {
            let z: Vec<f64> = (0..n).map(|_| rng.normal()).collect();
            let th: Vec<f64> = (0..n).map(|i| fr.theta[i] + (0..=i).map(|j| l[(i, j)] * z[j]).sum::<f64>()).collect();
            draws.push(Params::from_theta(kind, &base, &free, &th));
        }
    }
    let calc = |p: &Params| -> (Vec<f64>, f64, f64, f64, Vec<f64>) {
        let tc = model::time_constants(p, 3.0);
        let (l02, l1, rate) = heatup(p, 0.0, 0.0);
        let bps: Vec<f64> = [20.0, 21.0, 22.0].iter().map(|&t| balance_point(p, t, 0.0)).collect();
        (tc, l02, l1, rate, bps)
    };
    let main = calc(params);
    let mut tau_f = Vec::new();
    let mut tau_s = Vec::new();
    let mut lag1 = Vec::new();
    let mut rates = Vec::new();
    let mut bp = vec![Vec::new(); 3];
    for p in draws.iter().skip(1) {
        let c = calc(p);
        tau_f.push(c.0[0]);
        tau_s.push(*c.0.last().unwrap());
        lag1.push(c.2);
        rates.push(c.3);
        for (i, b) in c.4.iter().enumerate() {
            bp[i].push(*b);
        }
    }
    let ci = |v: &[f64]| [stats::quantile(v, 0.025), stats::quantile(v, 0.975)];
    let p = params;
    let ko3 = p.get(P::Ko) * (1.0 + p.get(P::Kw) * 3.0);
    let inp0 = Input { u: 1.0, t_out: 0.0, wind: 3.0, solar: 0.0, n_other: 0.0, t_oth: 21.0 };
    let inp1 = Input { t_out: 1.0, ..inp0 };
    let s0 = model::steady_state(p, &inp0)[0];
    let s1 = model::steady_state(p, &inp1)[0];
    let all = (n_rooms.saturating_sub(1)) as f64;
    let balance_point = [20.0, 21.0, 22.0].iter().enumerate().map(|(i, &t)| (t, main.4[i], ci(&bp[i]), balance_point(p, t, all))).collect();
    let duty_21 = [-10.0, -5.0, 0.0, 5.0, 10.0].iter().map(|&to| (to, required_duty(p, 21.0, to, 3.0))).collect();
    let ff = model::steady_state(p, &Input { u: 0.0, ..inp0 })[0];
    Derived {
        room: fr.room.to_string(),
        tau_fast_h: main.0[0],
        tau_slow_h: *main.0.last().unwrap(),
        tau_ci: [ci(&tau_f), ci(&tau_s)],
        k_out_3ms: ko3,
        k_core: p.get(P::Kb) + p.get(P::Kc),
        free_cool_rate_c_per_h: ko3 * 20.0,
        lag_02_min: main.1,
        lag_1c_min: main.2,
        lag_1c_ci: ci(&lag1),
        heatup_rate_2h: main.3,
        heatup_rate_ci: ci(&rates),
        tmax_intercept: s0,
        tmax_slope: s1 - s0,
        balance_point,
        duty_21,
        free_float_eq_at_0c: ff,
    }
}

/// Start from the free-float equilibrium at To, open the loop and integrate.
/// Returns (minutes to +0.2 C, minutes to +1 C, mean rate over 2 h in C/h).
pub fn heatup(p: &Params, t_out: f64, n_other: f64) -> (f64, f64, f64) {
    let base = Input { u: 0.0, t_out, wind: 3.0, solar: 0.0, n_other, t_oth: 21.0 };
    let mut x = model::steady_state(p, &base);
    // put the free-float equilibrium at a realistic 20 C if the model's is unrealistic
    let x0 = x[0];
    let on = Input { u: 1.0, ..base };
    let d = model::discretize(p, 3.0, 1.0 / 60.0, false);
    let f = p.forcing(&on);
    let mut t02 = f64::NAN;
    let mut t1 = f64::NAN;
    let mut at2h = f64::NAN;
    for m in 1..=720 {
        x = model::step_mean(&d, p.n(), &x, &f);
        if t02.is_nan() && x[0] - x0 >= 0.2 {
            t02 = m as f64;
        }
        if t1.is_nan() && x[0] - x0 >= 1.0 {
            t1 = m as f64;
        }
        if m == 120 {
            at2h = (x[0] - x0) / 2.0;
        }
    }
    (t02, t1, at2h)
}

/// Outdoor temperature at which the steady state with the loop permanently open equals `target`.
pub fn balance_point(p: &Params, target: f64, n_other: f64) -> f64 {
    let mk = |to: f64| Input { u: 1.0, t_out: to, wind: 3.0, solar: 0.0, n_other, t_oth: target };
    let a = model::steady_state(p, &mk(0.0))[0];
    let b = model::steady_state(p, &mk(1.0))[0] - a;
    if b.abs() < 1e-9 {
        return f64::NEG_INFINITY;
    }
    ((target - a) / b).max(-200.0)
}

/// Steady-state duty (fraction of time the loop must be open) to hold `target` at `t_out`.
pub fn required_duty(p: &Params, target: f64, t_out: f64, wind: f64) -> f64 {
    let mk = |u: f64| Input { u, t_out, wind, solar: 0.0, n_other: 0.0, t_oth: target };
    let a = model::steady_state(p, &mk(0.0))[0];
    let b = model::steady_state(p, &mk(1.0))[0] - a;
    if b <= 1e-9 {
        return f64::NAN;
    }
    ((target - a) / b).clamp(0.0, 1.5)
}

pub fn run(ds: &Dataset, cfg: &Config, budget: usize) -> anyhow::Result<FitReport> {
    let seed = cfg.seed;
    // 1. deadband rule: profile likelihood with the 2R2C+wind+solar model over all rooms
    let rules = Rule::candidates();
    let prof: Vec<(Rule, Vec<FitResult>)> = rules
        .par_iter()
        .map(|&rule| {
            let fds = prepare(ds, cfg, rule);
            let fits: Vec<FitResult> = fds.par_iter().map(|d| fit_room(d, ModelKind::R2C2WS, rule, seed, None, budget, false)).collect();
            (rule, fits)
        })
        .collect();
    let rule_profile: Vec<(String, f64, Vec<(String, f64)>)> =
        prof.iter().map(|(r, f)| (r.name(), f.iter().map(|x| x.loglik).sum(), f.iter().map(|x| (x.room.clone(), x.loglik)).collect())).collect();
    let rule = prof
        .iter()
        .max_by(|a, b| {
            let la: f64 = a.1.iter().map(|x| x.loglik).sum();
            let lb: f64 = b.1.iter().map(|x| x.loglik).sum();
            la.partial_cmp(&lb).unwrap()
        })
        .map(|x| x.0)
        .unwrap_or(Rule::LT_GE);
    eprintln!("[fit] selected controller rule {}", rule.name());
    let fds = prepare(ds, cfg, rule);
    // 2. model selection (all data): two starts per (room, kind) - default and warm start from
    //    the profile-stage solution - then a nesting pass so that a richer model is never
    //    reported with a lower likelihood than the model it contains.
    let prof_best: Vec<Params> = prof.iter().find(|(r, _)| *r == rule).map(|(_, f)| f.iter().map(|x| x.params.clone()).collect()).unwrap_or_default();
    let jobs: Vec<(usize, ModelKind, usize)> =
        (0..fds.len()).flat_map(|i| ModelKind::all().into_iter().flat_map(move |k| (0..2).map(move |s| (i, k, s)))).collect();
    let all_fits: Vec<FitResult> = jobs
        .par_iter()
        .map(|&(i, k, st)| {
            let init = if st == 1 { prof_best.get(i) } else { None };
            fit_room_init(&fds[i], k, rule, seed + st as u64, None, budget, false, init)
        })
        .collect();
    let chains: [&[ModelKind]; 2] =
        [&[ModelKind::R1C1, ModelKind::R1C1WS], &[ModelKind::R2C2, ModelKind::R2C2W, ModelKind::R2C2WS, ModelKind::R2C2WSB, ModelKind::R2C2WSBC]];
    let selection: Vec<FitResult> = (0..fds.len())
        .into_par_iter()
        .flat_map(|i| {
            let d = &fds[i];
            let mut best_of: Vec<FitResult> = ModelKind::all()
                .into_iter()
                .map(|k| all_fits.iter().filter(|f| f.room == d.room && f.kind == k).max_by(|a, b| a.loglik.partial_cmp(&b.loglik).unwrap()).unwrap().clone())
                .collect();
            for chain in chains {
                for w2 in chain.windows(2) {
                    let lo = best_of.iter().position(|f| f.kind == w2[0]).unwrap();
                    let hi = best_of.iter().position(|f| f.kind == w2[1]).unwrap();
                    if best_of[hi].loglik < best_of[lo].loglik - 0.5 {
                        let src = best_of[lo].params.clone();
                        let refit = fit_room_init(d, w2[1], rule, seed + 7, None, budget, false, Some(&src));
                        if refit.loglik > best_of[hi].loglik {
                            best_of[hi] = refit;
                        }
                    }
                }
            }
            // standard errors for every selected fit (Hessian at the optimum)
            best_of
                .into_iter()
                .map(|f| {
                    let p = f.params.clone();
                    let mut r = fit_room_init(d, f.kind, rule, seed + 11, None, budget / 4, true, Some(&p));
                    if r.loglik < f.loglik {
                        let (se, th, cov) = (r.se.clone(), r.theta.clone(), r.cov_theta.clone());
                        r = f;
                        r.se = se;
                        r.theta = th;
                        r.cov_theta = cov;
                    }
                    r
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let mut best = Vec::new();
    for d in &fds {
        let b = selection.iter().filter(|f| f.room == d.room).min_by(|a, b| a.bic.partial_cmp(&b.bic).unwrap()).unwrap().clone();
        eprintln!("[fit] {}: best by BIC {} (loglik {:.1})", d.room, b.kind.name(), b.loglik);
        best.push(b);
    }
    // 3. out-of-sample validation: two chronological folds, warm-started from the full-data fit
    let vkinds = [ModelKind::R1C1, ModelKind::R2C2, ModelKind::R2C2W, ModelKind::R2C2WS];
    let vjobs: Vec<(usize, ModelKind, usize)> = (0..fds.len())
        .flat_map(|i| {
            let bk = best[i].kind;
            let mut ks: Vec<ModelKind> = vkinds.to_vec();
            if !ks.contains(&bk) {
                ks.push(bk);
            }
            ks.into_iter().flat_map(move |k| (0..2).map(move |f| (i, k, f)))
        })
        .collect();
    let validation: Vec<Validation> = vjobs
        .par_iter()
        .map(|&(i, k, fold)| {
            let d = &fds[i];
            let n = d.steps.len();
            let cut = (n as f64 * 0.7) as usize;
            let test: Vec<bool> = (0..n).map(|j| if fold == 0 { j >= cut } else { j < n - cut }).collect();
            let mask: Vec<Use> = test.iter().map(|&t| if t { Use::Skip } else { Use::Fit }).collect();
            let init = selection.iter().find(|f| f.room == d.room && f.kind == k).map(|f| f.params.clone());
            let fr = fit_room_init(d, k, rule, seed + 17, Some(&mask), budget / 2, false, init.as_ref());
            validate(&fr, d, &test, if fold == 0 { "last 30% held out" } else { "first 30% held out" })
        })
        .collect();
    // 4. derived physics
    let derived: Vec<Derived> = best.iter().zip(&fds).map(|(b, d)| derive(b, d, fds.len(), seed)).collect();
    Ok(FitReport { rule_profile, rule, selection, best, validation, derived, synthetic_check: Some(synthetic_check(seed, budget)) })
}

/// Simulate a room with known parameters through the full measurement chain (thermostat
/// hysteresis, 1 C rounding, 0.1 C sensor with offset), fit it and compare.
pub fn synthetic_check(seed: u64, budget: usize) -> SyntheticCheck {
    let (d, truth) = synthetic_room(seed, 8.0, true);
    let fr = fit_room(&d, ModelKind::R2C2W, Rule::LT_GT, seed, None, budget, false);
    let names = [P::Kfa, P::Rho, P::H, P::Ko, P::Kw, P::Kb, P::Tcore, P::BFine];
    let mut est = Vec::new();
    let mut max_rel: f64 = 0.0;
    for p in names {
        let t = truth.get(p);
        let e = fr.params.get(p);
        let rel = if t.abs() > 1e-9 { (e - t).abs() / t.abs() } else { (e - t).abs() };
        if matches!(p, P::Kfa | P::H | P::Ko) {
            max_rel = max_rel.max(rel);
        }
        est.push((model::SPECS[p as usize].name.to_string(), e, rel));
    }
    SyntheticCheck {
        truth: names.iter().map(|&p| (model::SPECS[p as usize].name.to_string(), truth.get(p))).collect(),
        estimate: est,
        max_rel_err_dynamic: max_rel,
    }
}

/// Synthetic data generator used by the recovery test.
pub fn synthetic_room(seed: u64, days: f64, with_fine: bool) -> (FitData, Params) {
    let mut p = Params::defaults(ModelKind::R2C2W);
    p.set(P::Kfa, 1.2);
    p.set(P::Rho, 0.25);
    p.set(P::H, 4.0);
    p.set(P::Ko, 0.02);
    p.set(P::Kw, 0.05);
    p.set(P::Kb, 0.03);
    p.set(P::Tcore, 22.0);
    p.set(P::SigA, 0.05);
    p.set(P::SigF, 0.1);
    p.set(P::BFine, 1.5);
    p.set(P::SigFine, 0.08);
    p.set(P::SigH, 0.15);
    let mut rng = Rng::new(seed);
    let dt_min = 1.0;
    let n_min = (days * 1440.0) as usize;
    let d1 = model::discretize(&p, 0.0, dt_min / 60.0, true);
    let mut x = [20.0, 21.0];
    let rule = Rule::LT_GT;
    let mut on = false;
    let mut steps = Vec::new();
    let mut t = Vec::new();
    let mut u_acc = 0.0;
    let mut out_acc = 0.0;
    let mut w_acc = 0.0;
    let mut cache = DiscCache::new(dt_min / 60.0, true);
    let qa = d1.q[0][0].sqrt();
    let qf = d1.q[1][1].sqrt();
    let mut y_h_prev = 20.0;
    for m in 0..n_min {
        let hour = (m as f64 / 60.0) % 24.0;
        let day = m / 1440;
        let t_out = 2.0 + 5.0 * ((hour - 15.0) / 24.0 * 2.0 * std::f64::consts::PI).cos() - day as f64 * 0.6;
        let wind = 3.0 + 2.5 * ((m as f64 / 600.0).sin()).abs();
        // setpoint schedule exciting the loop: 22 in the morning and evening, 18 otherwise
        let sp = if (6.0..9.0).contains(&hour) || (18.0..23.0).contains(&hour) { 22.0 } else { 18.0 };
        let y_h = (x[0] + p.get(P::SigH) * rng.normal()).round();
        on = rule.step(on, y_h, sp);
        let u = if on { 1.0 } else { 0.0 };
        let inp = Input { u, t_out, wind, solar: 0.0, n_other: 0.0, t_oth: 21.0 };
        let disc = cache.get(&p, wind).clone();
        let f = p.forcing(&inp);
        let mut xn = model::step_mean(&disc, 2, &x, &f);
        xn[0] += qa * rng.normal();
        xn[1] += qf * rng.normal();
        x = xn;
        u_acc += u;
        out_acc += t_out;
        w_acc += wind;
        y_h_prev = y_h;
        if (m + 1) % 5 == 0 {
            let y_fine = if with_fine { ((x[0] + p.get(P::BFine) + p.get(P::SigFine) * rng.normal()) * 10.0).round() / 10.0 } else { f64::NAN };
            let yh = (x[0] + p.get(P::SigH) * rng.normal()).round();
            steps.push(Step {
                inp: Input { u: u_acc / 5.0, t_out: out_acc / 5.0, wind: w_acc / 5.0, solar: 0.0, n_other: 0.0, t_oth: 21.0 },
                y_fine,
                y_h: yh,
                y_aux: f64::NAN,
                extra_q: 0.0,
            });
            t.push(m as i64 * 60);
            u_acc = 0.0;
            out_acc = 0.0;
            w_acc = 0.0;
        }
    }
    let _ = y_h_prev;
    let _ = MODE_HEAT;
    (FitData { room: "synthetic".into(), dt_h: 5.0 / 60.0, t, steps, ch: Channels { fine: with_fine, aux: false } }, p)
}
