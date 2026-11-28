//! `optimize`: tune the heating controller (`ha_thermal_core::policy::heating`) on the fitted
//! physics.
//!
//! Stage A (sleep-time learning): grid over the learner's rolling-window length, wake/bed
//!   quantiles, the per-room prior weight and the sleep-detection variant, on 8-week synthetic
//!   households (day-to-day variability, misdetections, learning lag from the historical seed).
//!   Choice = lexicographic (p95 noticeable violations, mean violations, energy).
//! Stage B (setpoints/leads/compensation): CMA-ES on a continuous relaxation, values rounded to
//!   the generator's helper steps. Noticeable-discomfort events are HARD constraints (any
//!   violation in the nominal scenarios or a p95 above the budget in the Monte-Carlo set makes a
//!   candidate infeasible, implemented as a dominating penalty); among feasible candidates the
//!   energy proxy is minimised, then soft comfort and bus traffic.
//!
//! Safety invariants are not part of any search space: the target dwell, whole-house away only
//! when mild, the away-exit settle time, the quiet hours, the per-room budget, the bus spacing
//! and the season lock come from `ha_thermal_core::safety`; every start point is raised to those
//! floors (`HeatingParams::enforce_safety`) and no move changes them.

use crate::comfort::RoomComfort;
use crate::config::Config;
use crate::extract::Dataset;
use crate::household::{self, Night, Perturb, Scenario};
use crate::optim::{self, CmaOpts};
use crate::scenarios::{self, McSummary, PolicyKind, StoredModels};
use crate::sim::SimResult;
use crate::stats;
use ha_thermal_core::policy::heating::{HaParams, Learning, SleepDetect};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LearningCandidate {
    pub label: String,
    pub window_nights: usize,
    pub bed_q: f64,
    pub wake_q: f64,
    /// weight of the per-room bed/wake priors
    pub prior_weight: f64,
    pub detect: SleepDetect,
    pub summary: McSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OptOutput {
    pub learning_grid: Vec<LearningCandidate>,
    pub learning_choice: LearningCandidate,
    pub start: HaParams,
    pub best: HaParams,
    pub objective_start: f64,
    pub objective_best: f64,
    pub feasible: bool,
    pub cma_history: Vec<f64>,
    pub evals: usize,
    pub nominal_best: Vec<SimResult>,
    pub mc_best: McSummary,
    pub mc_start: McSummary,
}

pub struct Ctx<'a> {
    pub cfg: &'a Config,
    pub models: &'a StoredModels,
    pub comfort: &'a [RoomComfort],
    pub seed_nights: Vec<Night>,
    pub seed_t0: i64,
}

fn learning_set(ds: &Dataset, cfg: &Config, n: usize, weeks: usize, seed: u64) -> Vec<(Scenario, u64)> {
    let pert = Perturb::realistic();
    let sleepers = household::default_sleepers(cfg);
    let start_day = crate::time::kst_day_index(ds.grid.t0 + ds.grid.n as i64 * 60) + 1;
    (0..n)
        .map(|k| {
            let s = seed.wrapping_add(1_000 + k as u64 * 104_729);
            let mut sc = household::synthetic(
                cfg,
                &format!("8-week learning #{k}"),
                start_day,
                weeks * 7,
                (&ds.out.t_out, &ds.out.wind_ms, &ds.out.ghi.iter().map(|g| g / 1000.0).collect::<Vec<_>>()),
                &sleepers,
                &pert,
                s,
            );
            if k % 2 == 1 {
                household::shift_weather(&mut sc, household::WeatherShift { mean_to: None, add: -6.0, wind_mult: 1.3, wind_add: 0.0, solar_mult: 1.0 });
            }
            (sc, s)
        })
        .collect()
}

pub fn stage_a(ds: &Dataset, ctx: &Ctx, base: &HaParams, n_mc: usize, weeks: usize) -> (Vec<LearningCandidate>, LearningCandidate) {
    let set = learning_set(ds, ctx.cfg, n_mc, weeks, ctx.cfg.seed);
    let mut cands = Vec::new();
    for detect in [SleepDetect::Activity, SleepDetect::Hybrid, SleepDetect::Window] {
        for window in [7usize, 14, 21, 28] {
            for wake_q in [0.2, 0.35, 0.5] {
                for pw in [0.0, 0.15, 0.3, 0.5] {
                    cands.push((detect, window, 0.5, wake_q, pw));
                }
            }
        }
    }
    let results: Vec<LearningCandidate> = cands
        .par_iter()
        .map(|&(detect, window, bed_q, wake_q, pw)| {
            let mut p = base.clone();
            p.sleep_detect = detect;
            let l = p.learning.get_or_insert(Learning {
                window_nights: 14,
                bed_q: 0.5,
                wake_q: 0.5,
                prior_weight: BTreeMap::new(),
                prior: BTreeMap::new(),
                split_daytype: true,
                min_samples: 3,
            });
            l.window_nights = window;
            l.bed_q = bed_q;
            l.wake_q = wake_q;
            let keys: Vec<String> = l.prior.keys().cloned().collect();
            for k in keys {
                l.prior_weight.insert(k, pw);
            }
            let label = format!("{detect:?} N={window} wake_q={wake_q} prior_w={pw}");
            let kind = PolicyKind::Ha(Box::new(p), label.clone());
            let rs: Vec<SimResult> = set
                .iter()
                .map(|(sc, s)| {
                    let plant = ctx.models.plant_draw(*s);
                    let mut pol = scenarios::make_policy(&kind, ctx.cfg, ctx.comfort, sc, &ctx.seed_nights, ctx.seed_t0);
                    crate::sim::simulate(ctx.cfg, &plant, ctx.comfort, sc, pol.as_mut(), &Default::default()).0
                })
                .collect();
            LearningCandidate {
                label: label.clone(),
                window_nights: window,
                bed_q,
                wake_q,
                prior_weight: pw,
                detect,
                summary: scenarios::summarize_mc(&label, "8-week synthetic", &rs),
            }
        })
        .collect();
    let key = |c: &LearningCandidate| [c.summary.violations_per_week_p95, c.summary.violations_mean, c.summary.kwh_mean];
    let best = results.iter().min_by(|a, b| {
        let (ka, kb) = (key(a), key(b));
        ka[0].total_cmp(&kb[0]).then(ka[1].total_cmp(&kb[1])).then(ka[2].total_cmp(&kb[2]))
    });
    let best = best.cloned().unwrap_or_else(|| LearningCandidate {
        label: "start".into(),
        window_nights: base.learning.as_ref().map_or(14, |l| l.window_nights),
        bed_q: 0.5,
        wake_q: 0.5,
        prior_weight: 0.0,
        detect: base.sleep_detect,
        summary: Default::default(),
    });
    (results, best)
}

/// Comfort entry of a room (by id; the comfort list need not be in config order).
fn comfort_of<'a>(comfort: &'a [RoomComfort], room: &str) -> Option<&'a RoomComfort> {
    comfort.iter().find(|c| c.room == room)
}

/// The start point of a search: the given parameters raised to the safety floors.
fn safe_start(p: &HaParams) -> HaParams {
    let mut p = p.clone();
    p.enforce_safety();
    p
}

// ---- Stage B: decision vector <-> HaParams

/// Rooms in the optimiser's decision-vector order (the policy's command order).
pub fn rooms_of(p: &HaParams, cfg: &Config) -> Vec<String> {
    let mut v: Vec<String> = if p.order.is_empty() { cfg.rooms.iter().map(|r| r.id.clone()).collect() } else { p.order.clone() };
    v.retain(|r| p.rooms.contains_key(r) && cfg.room_index(r).is_some());
    v
}

/// Room whose evening bonus is a decision variable (needs activity, e.g. a study with a PC).
fn bonus_room(p: &HaParams) -> Option<String> {
    p.rooms.iter().find(|(_, r)| r.eve_bonus_needs_activity).map(|(k, _)| k.clone())
}

struct Space {
    lo: Vec<f64>,
    hi: Vec<f64>,
    rooms: Vec<String>,
}

/// Global decision variables after the per-room block: hold, comp_out_cold, comp_wind,
/// early_off, prewake_off, lead_cold_extra, onset_hold, eve_bonus.
const GLOBAL_LO: [f64; 8] = [1.0, -15.0, 10.0, -3.0, -3.0, 0.0, 0.0, 0.0];
const GLOBAL_HI: [f64; 8] = [8.0, 5.0, 50.0, 0.0, 0.0, 60.0, 60.0, 1.0];
/// Per-room decision variables: idle, deep, lead.
const PER_ROOM: usize = 3;

fn space(comfort: &[RoomComfort], rooms: Vec<String>) -> Space {
    let rooms: Vec<String> = rooms.into_iter().filter(|r| comfort_of(comfort, r).is_some()).collect();
    let mut lo = Vec::new();
    let mut hi = Vec::new();
    for c in rooms.iter().filter_map(|r| comfort_of(comfort, r)) {
        // idle: from band_lo - 1 to awake
        lo.push(c.band.0 - 1.0);
        hi.push(c.awake);
        // deep: sleep band (or idle range for living)
        let (sl, sh) = c.sleep_band.unwrap_or((c.band.0 - 2.0, c.band.0));
        lo.push(sl.max(18.0));
        hi.push((sh + 1.0).max(sl.max(18.0) + 1.0));
        // lead per +1C (min)
        lo.push(10.0);
        hi.push(180.0);
    }
    lo.extend(GLOBAL_LO);
    hi.extend(GLOBAL_HI);
    Space { lo, hi, rooms }
}

fn snap(v: f64, step: f64) -> f64 {
    (v / step).round() * step
}

fn decode(z: &[f64], sp: &Space, base: &HaParams) -> HaParams {
    let x: Vec<f64> = z.iter().enumerate().map(|(i, v)| sp.lo[i] + (sp.hi[i] - sp.lo[i]) / (1.0 + (-v).exp())).collect();
    let mut p = base.clone();
    let at = |i: usize| x.get(i).copied().unwrap_or(f64::NAN);
    for (k, r) in sp.rooms.iter().enumerate() {
        if let Some(rp) = p.rooms.get_mut(r) {
            rp.idle = snap(at(PER_ROOM * k), 1.0).min(rp.awake);
            rp.deep = snap(at(PER_ROOM * k + 1), 1.0).min(rp.awake);
            rp.lead = snap(at(PER_ROOM * k + 2), 5.0);
        }
    }
    let g = PER_ROOM * sp.rooms.len();
    p.hold_hours = snap(at(g), 0.5);
    p.comp_out_cold = snap(at(g + 1), 1.0);
    p.comp_wind_kmh = snap(at(g + 2), 1.0);
    p.sleep_early_offset = snap(at(g + 3), 1.0);
    p.prewake_offset = snap(at(g + 4), 1.0);
    p.lead_cold_extra_min = snap(at(g + 5), 5.0);
    p.onset_hold_min = snap(at(g + 6), 5.0);
    if let Some(b) = bonus_room(&p)
        && let Some(a) = p.rooms.get_mut(&b)
    {
        a.eve_bonus = snap(at(g + 7), 1.0);
    }
    p
}

fn encode(p: &HaParams, sp: &Space) -> Vec<f64> {
    let mut x = Vec::new();
    for r in &sp.rooms {
        let rp = p.rooms.get(r);
        x.push(rp.map_or(f64::NAN, |rp| rp.idle));
        x.push(rp.map_or(f64::NAN, |rp| rp.deep));
        x.push(rp.map_or(f64::NAN, |rp| rp.lead));
    }
    x.extend([
        p.hold_hours,
        p.comp_out_cold,
        p.comp_wind_kmh,
        p.sleep_early_offset,
        p.prewake_offset,
        p.lead_cold_extra_min,
        p.onset_hold_min,
        bonus_room(p).and_then(|b| p.rooms.get(&b)).map(|a| a.eve_bonus).unwrap_or(1.0),
    ]);
    x.iter()
        .enumerate()
        .map(|(i, v)| {
            let t = ((v - sp.lo[i]) / (sp.hi[i] - sp.lo[i])).clamp(0.02, 0.98);
            let t = if t.is_finite() { t } else { 0.5 };
            (t / (1.0 - t)).ln()
        })
        .collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Score {
    pub objective: f64,
    pub nominal_violations: usize,
    pub mc_violations_week_p95: f64,
    pub kwh_per_day: f64,
    pub cold_dh_per_day: f64,
    pub cmds_per_day: f64,
}

pub fn evaluate(p: &HaParams, ctx: &Ctx, nominal: &[(Scenario, u64)], mc: &[(Scenario, u64)]) -> (Score, Vec<SimResult>, Vec<SimResult>) {
    let kind = PolicyKind::Ha(Box::new(p.clone()), "candidate".into());
    let run = |set: &[(Scenario, u64)], draws: bool| -> Vec<SimResult> {
        set.iter()
            .map(|(sc, s)| {
                let plant = if draws { ctx.models.plant_draw(*s) } else { ctx.models.plant() };
                let mut pol = scenarios::make_policy(&kind, ctx.cfg, ctx.comfort, sc, &ctx.seed_nights, ctx.seed_t0);
                crate::sim::simulate(ctx.cfg, &plant, ctx.comfort, sc, pol.as_mut(), &Default::default()).0
            })
            .collect()
    };
    let nom = run(nominal, false);
    let mcr = run(mc, true);
    let nv: usize = nom.iter().map(|r| r.violations).sum();
    let vw: Vec<f64> = mcr.iter().map(|r| r.violations as f64 / r.days.max(1e-9) * 7.0).collect();
    let vw95 = stats::quantile(&vw, 0.95);
    let all: Vec<&SimResult> = nom.iter().chain(mcr.iter()).collect();
    let days: f64 = all.iter().map(|r| r.days).sum();
    let kwh = all.iter().map(|r| r.kwh).sum::<f64>() / days;
    let cold = all.iter().map(|r| r.cold_awake_dh + r.sleep_dh).sum::<f64>() / days;
    let cmds = all.iter().map(|r| r.commands_per_day * r.days).sum::<f64>() / days;
    // hard constraints dominate (feasible iff nominal violations == 0 and MC p95 <= 1 per week)
    let infeas = nv as f64 + (vw95 - 1.0).max(0.0);
    let objective = 1000.0 * infeas + kwh + 3.0 * cold + 0.3 * cmds;
    (Score { objective, nominal_violations: nv, mc_violations_week_p95: vw95, kwh_per_day: kwh, cold_dh_per_day: cold, cmds_per_day: cmds }, nom, mcr)
}

pub fn stage_b(
    ds: &Dataset,
    ctx: &Ctx,
    start: &HaParams,
    budget: usize,
    n_mc: usize,
) -> (HaParams, Score, Score, Vec<f64>, usize, Vec<SimResult>, McSummary, McSummary) {
    let nominal: Vec<(Scenario, u64)> = scenarios::nominal_scenarios(ds, ctx.cfg).into_iter().map(|s| (s, ctx.cfg.seed)).collect();
    let mc = scenarios::mc_scenarios(ds, ctx.cfg, n_mc, ctx.cfg.seed ^ 0xB);
    let start = &safe_start(start);
    let sp = space(ctx.comfort, rooms_of(start, ctx.cfg));
    let z0 = encode(start, &sp);
    let (s0, _, mc0) = evaluate(start, ctx, &nominal, &mc);
    eprintln!(
        "[optimize] start objective {:.2} (nominal violations {}, mc p95/wk {:.2}, kWh/d {:.1})",
        s0.objective, s0.nominal_violations, s0.mc_violations_week_p95, s0.kwh_per_day
    );
    let obj = |z: &[f64]| -> f64 {
        let p = decode(z, &sp, start);
        evaluate(&p, ctx, &nominal, &mc).0.objective
    };
    let res = optim::cmaes(&obj, &z0, &CmaOpts { sigma0: 0.6, max_evals: budget, seed: ctx.cfg.seed, parallel: true, ..Default::default() });
    let (zb, fb) = if res.f < s0.objective { (res.x.clone(), res.f) } else { (z0.clone(), s0.objective) };
    let best = decode(&zb, &sp, start);
    let (sb, nom_b, mc_b) = evaluate(&best, ctx, &nominal, &mc);
    let _ = fb;
    eprintln!(
        "[optimize] best objective {:.2} (nominal violations {}, mc p95/wk {:.2}, kWh/d {:.1})",
        sb.objective, sb.nominal_violations, sb.mc_violations_week_p95, sb.kwh_per_day
    );
    (best, s0, sb, res.history, res.evals, nom_b, scenarios::summarize_mc("optimized", "MC", &mc_b), scenarios::summarize_mc("start", "MC", &mc0))
}

/// Summary JSON of the tuned parameters (names kept from the original YAML generator tables and
/// helper entity ids).
pub fn generator_json(p: &HaParams, out: &OptOutput, extra: serde_json::Value) -> serde_json::Value {
    let mut pj = serde_json::Map::new();
    for (r, rp) in &p.rooms {
        pj.insert(r.clone(), serde_json::json!({"A": rp.awake as i64, "I": rp.idle as i64, "D": rp.deep as i64, "L": rp.lead as i64, "sleep": rp.sleep}));
    }
    let early: serde_json::Map<String, serde_json::Value> =
        p.rooms.iter().filter(|(_, rp)| rp.sleep).map(|(r, rp)| (r.clone(), serde_json::json!(rp.early_h))).collect();
    let l = p.learning.clone();
    serde_json::json!({
        "_meta": {
            "generated_by": "ha-thermal optimize",
            "consumer": "ha-thermal-service (params import) / legacy YAML generator",
            "how_to_apply": "Replace P with `P`, EARLY_H with `EARLY_H`; set the input_number initials listed under `input_number`; implement the sleep-time learner per `sleep_learning` (replaces input_datetime target_bed/target_wake); apply `rule_changes`; re-run the generator.",
            "units": "heater thermostat scale (climate.<room>_heater), 1 C steps",
        },
        "P": pj,
        "EARLY_H": early,
        "EVE_BONUS": p.rooms.iter().filter(|(_, rp)| rp.eve_bonus > 0.0).map(|(r, rp)| (r.clone(), serde_json::json!(rp.eve_bonus as i64))).collect::<serde_json::Map<_, _>>(),
        "input_number": {
            "smart_heating_hold_hours": p.hold_hours,
            "smart_heating_comp_out_cold": p.comp_out_cold,
            "smart_heating_comp_wind_kmh": p.comp_wind_kmh,
            "smart_heating_sleep_early_offset": p.sleep_early_offset,
            "smart_heating_prewake_offset": p.prewake_offset,
        },
        "lead_min_formula": {
            "lead_min": "L + lead_cold_extra_min if outdoor < lead_cold_below_c",
            "lead_cold_extra_min": p.lead_cold_extra_min,
            "lead_cold_below_c": p.lead_cold_below,
        },
        "sleep_learning": l.map(|l| serde_json::json!({
            "detection": format!("{:?}", p.sleep_detect),
            "window_nights_per_daytype": l.window_nights,
            "split_weekday_weekend": l.split_daytype,
            "bed_estimate_quantile": l.bed_q,
            "wake_estimate_quantile": l.wake_q,
            "min_samples": l.min_samples,
            "prior": l.prior.iter().map(|(k, v)| (k.clone(), serde_json::json!({"bed": crate::time::fmt_hhmm(v.0 * 60.0), "wake": crate::time::fmt_hhmm(v.1 * 60.0), "weight": l.prior_weight.get(k).copied().unwrap_or(0.0)}))).collect::<serde_json::Map<_,_>>(),
            "onset_definition": "time of the last activity-off when the room first satisfies the sleep condition (present, inside window, quiet >= q_need)",
            "wake_definition": "first activity-on >= 2 h after onset between 04:00 and 13:00, excluding automation-triggered lights (context.parent_id set)",
            "seed": "historical detections 2026-11-17..27",
        })),
        "rule_changes": {
            "share_rate_limit_with_away": p.share_rate_limit,
            "away_min_outdoor_c": p.away_min_outdoor,
            "target_dwell_min": p.target_dwell_min,
            "fix_quiet_deep": p.fix_quiet_deep,
            "onset_hold_min": p.onset_hold_min,
            "lazy_margin": p.lazy_margin,
            "quiet_hours": [p.quiet_from, p.quiet_to],
            "controller_period_min": p.period_min,
        },
        "derivation": {
            "learning_choice": out.learning_choice.label,
            "objective_start": out.objective_start,
            "objective_best": out.objective_best,
            "feasible": out.feasible,
            "evals": out.evals,
            "mc_start": out.mc_start,
            "mc_best": out.mc_best,
        },
        "evidence": extra,
    })
}

/// Stage C: discrete local search on the generator's native grid (1 C, 15 min, 0.5 h ...).
/// Every round evaluates all single-parameter moves in parallel (common random numbers) and
/// accepts the best improving one; stops when no move improves.
pub fn stage_c(ds: &Dataset, ctx: &Ctx, start: &HaParams, max_rounds: usize, n_mc: usize) -> (HaParams, Score, Vec<f64>, usize, Vec<SimResult>, McSummary) {
    let nominal: Vec<(Scenario, u64)> = scenarios::nominal_scenarios(ds, ctx.cfg).into_iter().map(|s| (s, ctx.cfg.seed)).collect();
    let mc = scenarios::mc_scenarios(ds, ctx.cfg, n_mc, ctx.cfg.seed ^ 0xB);
    let mut cur = safe_start(start);
    let (mut cur_s, _, _) = evaluate(&cur, ctx, &nominal, &mc);
    let mut hist = vec![cur_s.objective];
    let mut evals = 1;
    for round in 0..max_rounds {
        let moves = neighbours(&cur, ctx.comfort, ctx.cfg);
        let scored: Vec<(HaParams, Score)> = moves
            .into_par_iter()
            .map(|p| {
                let s = evaluate(&p, ctx, &nominal, &mc).0;
                (p, s)
            })
            .collect();
        evals += scored.len();
        let Some((bp, bs)) = scored.into_iter().min_by(|a, b| a.1.objective.total_cmp(&b.1.objective)) else {
            break;
        };
        if bs.objective < cur_s.objective - 1e-9 {
            eprintln!(
                "[optimize] stage C round {round}: {:.1} -> {:.1} (nominal violations {}, mc p95/wk {:.2}, kWh/d {:.1})",
                cur_s.objective, bs.objective, bs.nominal_violations, bs.mc_violations_week_p95, bs.kwh_per_day
            );
            cur = bp;
            cur_s = bs;
            hist.push(cur_s.objective);
        } else {
            break;
        }
    }
    let (s, nom, mcr) = evaluate(&cur, ctx, &nominal, &mc);
    (cur, s, hist, evals, nom, scenarios::summarize_mc("optimized", "MC", &mcr))
}

/// `p` with one room parameter changed.
fn with_room(p: &HaParams, room: &str, f: impl Fn(&mut ha_thermal_core::policy::heating::HaRoom)) -> HaParams {
    let mut q = p.clone();
    if let Some(rp) = q.rooms.get_mut(room) {
        f(rp);
    }
    q
}

fn neighbours(p: &HaParams, comfort: &[RoomComfort], cfg: &Config) -> Vec<HaParams> {
    let mut out = Vec::new();
    for r in rooms_of(p, cfg) {
        let r = r.as_str();
        let (Some(c), Some(rp)) = (comfort_of(comfort, r), p.rooms.get(r)) else { continue };
        for d in [-1.0, 1.0] {
            let i = rp.idle + d;
            if i >= c.band.0 - 1.0 && i <= rp.awake {
                out.push(with_room(p, r, |x| x.idle = i));
            }
            let dd = rp.deep + d;
            let lo = c.sleep_band.map(|b| b.0).unwrap_or(c.band.0 - 2.0).max(18.0);
            if dd >= lo && dd <= rp.awake {
                out.push(with_room(p, r, |x| x.deep = dd));
            }
            let l = rp.lead + 15.0 * d;
            if (10.0..=180.0).contains(&l) && rp.sleep {
                out.push(with_room(p, r, |x| x.lead = l));
            }
        }
    }
    let mut push = |f: &dyn Fn(&mut HaParams) -> bool| {
        let mut q = p.clone();
        if f(&mut q) {
            out.push(q);
        }
    };
    for d in [-1.0, 1.0] {
        push(&|q| {
            q.hold_hours += 0.5 * d;
            (1.0..=8.0).contains(&q.hold_hours)
        });
        push(&|q| {
            q.comp_out_cold += 2.0 * d;
            (-15.0..=5.0).contains(&q.comp_out_cold)
        });
        push(&|q| {
            q.comp_wind_kmh += 5.0 * d;
            (10.0..=50.0).contains(&q.comp_wind_kmh)
        });
        push(&|q| {
            q.sleep_early_offset += d;
            (-3.0..=0.0).contains(&q.sleep_early_offset)
        });
        push(&|q| {
            q.prewake_offset += d;
            (-3.0..=0.0).contains(&q.prewake_offset)
        });
        push(&|q| {
            q.lead_cold_extra_min += 15.0 * d;
            (0.0..=60.0).contains(&q.lead_cold_extra_min)
        });
        push(&|q| {
            q.onset_hold_min += 15.0 * d;
            (0.0..=60.0).contains(&q.onset_hold_min)
        });
    }
    push(&|q| {
        q.fix_quiet_deep = !q.fix_quiet_deep;
        true
    });
    push(&|q| {
        if let Some(b) = bonus_room(q)
            && let Some(a) = q.rooms.get_mut(&b)
        {
            a.eve_bonus = 1.0 - a.eve_bonus.clamp(0.0, 1.0);
        }
        true
    });
    for det in [SleepDetect::Activity, SleepDetect::Hybrid, SleepDetect::Window] {
        if det != p.sleep_detect {
            push(&|q| {
                q.sleep_detect = det;
                true
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_safety_unchanged(p: &HaParams, start: &HaParams) {
        assert_eq!(p.target_dwell_min, start.target_dwell_min, "dwell is not a decision variable");
        assert_eq!(p.away_min_outdoor, start.away_min_outdoor, "away outdoor floor is not a decision variable");
        assert_eq!(p.away_exit_settle_min, start.away_exit_settle_min);
        assert_eq!((p.quiet_from, p.quiet_to), (start.quiet_from, start.quiet_to));
        assert_eq!((p.share_rate_limit, p.quiet_hours_apply_to_away), (true, true));
    }

    /// Regression: the optimiser moved the target dwell within 0..=90 min and could drop the
    /// whole-house-away outdoor floor; the decision vector also assumed exactly five rooms.
    #[test]
    fn safety_parameters_are_outside_the_search_space() {
        let cfg = Config::default();
        let comfort = crate::comfort::load_profile(&cfg);
        let rooms: Vec<(String, bool)> = cfg.rooms.iter().map(|r| (r.id.clone(), r.sleeper.is_some())).collect();
        let mut legacy = HaParams::generic(&rooms);
        legacy.target_dwell_min = 0.0;
        legacy.away_min_outdoor = None;
        let start = safe_start(&legacy);
        assert_eq!(start.target_dwell_min, ha_thermal_core::safety::MIN_TARGET_DWELL_MIN, "every search starts from the floors");
        let sp = space(&comfort, rooms_of(&start, &cfg));
        assert!(!sp.rooms.is_empty());
        assert_eq!(sp.lo.len(), PER_ROOM * sp.rooms.len() + GLOBAL_LO.len());
        let mut rng = crate::rng::Rng::new(3);
        for _ in 0..200 {
            let z: Vec<f64> = (0..sp.lo.len()).map(|_| 6.0 * rng.normal()).collect();
            assert_safety_unchanged(&decode(&z, &sp, &start), &start);
        }
        let moves = neighbours(&start, &comfort, &cfg);
        assert!(!moves.is_empty());
        for q in &moves {
            assert_safety_unchanged(q, &start);
        }
    }
}
