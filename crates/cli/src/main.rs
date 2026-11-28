#![allow(clippy::too_many_arguments, clippy::type_complexity)]
use anyhow::Result;
use clap::{Parser, Subcommand};
mod db;
mod report;
mod report_md;
mod svg;

use ha_thermal_core::policy::heating::HaParams;
use ha_thermal_sim::{
    capacity, comfort,
    config::Config,
    events, extract, fit, household, optimize,
    scenarios::{self, PolicyKind},
    sim,
};

use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "ha-thermal",
    version,
    about = "Floor-heating physics, response times, capacity, closed-loop simulation and controller optimisation from a Home Assistant recorder snapshot"
)]
struct Cli {
    /// JSON config overriding the defaults (paths, rooms, assumptions)
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Recorder snapshot to use (read-only)
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    /// Apply the command guard to simulated intents (production behaviour)
    #[arg(long, global = true)]
    enforce_guard: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Load, clean and resample recorder data into data/cache/*.csv
    Extract,
    /// Setpoint-change response times, heating cycles, regressions
    Events,
    /// Grey-box model identification, selection and validation
    Fit {
        #[arg(long, default_value_t = 8000)]
        budget: usize,
    },
    /// Heating capacity, balance points, cooling capacity
    Capacity,
    /// Closed-loop simulation of baseline / fixed / HA controller variants
    Simulate {
        #[arg(long, default_value_t = 30)]
        mc: usize,
    },
    /// Optimise the HA controller parameters (writes out/optimized_params.json)
    Optimize {
        #[arg(long, default_value_t = 900)]
        budget: usize,
        #[arg(long, default_value_t = 10)]
        mc: usize,
        #[arg(long, default_value_t = 6)]
        learn_mc: usize,
        #[arg(long, default_value_t = 8)]
        weeks: usize,
    },
    /// Write report/REPORT.md (+ SVG figures)
    Report,
    /// Summer cooling: model fit from long-term statistics, cost (tariff), policy simulation,
    /// Pareto frontier -> out/cooling.json
    Cooling {
        #[arg(long, default_value_t = 30)]
        mc: usize,
    },
    /// extract -> events -> fit -> capacity -> optimize -> simulate -> report on a (fresh) snapshot
    Relearn {
        #[arg(long, default_value_t = 8000)]
        budget: usize,
    },
}

/// `--enforce-guard` (read once at start; the CLI is single-purpose, so a process flag is fine).
static GUARDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn ha_kind(p: Box<HaParams>, label: String) -> PolicyKind {
    if GUARDED.load(std::sync::atomic::Ordering::Relaxed) { PolicyKind::HaGuarded(p, label) } else { PolicyKind::Ha(p, label) }
}

fn write_json<T: serde::Serialize>(cfg: &Config, name: &str, v: &T) -> Result<()> {
    std::fs::create_dir_all(&cfg.out_dir)?;
    let p = cfg.out_dir.join(name);
    std::fs::write(&p, serde_json::to_string_pretty(v)?)?;
    eprintln!("[out] {}", p.display());
    Ok(())
}

fn cmd_extract(cfg: &Config) -> Result<()> {
    let db = db::Db::open(&cfg.db_path)?;
    let ds = extract::extract(&db, cfg)?;
    extract::save(&ds, cfg)?;
    write_json(cfg, "extract_report.json", &ds.report)?;
    eprintln!("[extract] {} minutes, {} rooms -> {}", ds.grid.n, ds.rooms.len(), cfg.cache_dir().display());
    Ok(())
}

fn rule_of(cfg: &Config) -> ha_thermal_sim::thermostat::Rule {
    scenarios::load_models(cfg).map(|m| m.rule).unwrap_or(ha_thermal_sim::thermostat::Rule::LT_GT)
}

fn cmd_events(cfg: &Config) -> Result<()> {
    let ds = extract::load(cfg)?;
    let r = events::run(&ds, cfg, rule_of(cfg));
    write_json(cfg, "events.json", &r)?;
    Ok(())
}

fn cmd_fit(cfg: &Config, budget: usize) -> Result<()> {
    let ds = extract::load(cfg)?;
    let t = std::time::Instant::now();
    let r = fit::run(&ds, cfg, budget)?;
    write_json(cfg, "fit.json", &r)?;
    write_json(cfg, "models.json", &scenarios::store_models(&r, &ds))?;
    eprintln!("[fit] done in {:.0?}", t.elapsed());
    Ok(())
}

fn cmd_capacity(cfg: &Config) -> Result<()> {
    let ds = extract::load(cfg)?;
    let m = scenarios::load_models(cfg).ok();
    let db = db::Db::open(&cfg.db_path).ok();
    let r = capacity::run(db.as_ref().map(|d| d as &dyn ha_thermal_core::source::HistorySource), &ds, cfg, m.as_ref(), rule_of(cfg))?;
    write_json(cfg, "capacity.json", &r)?;
    Ok(())
}

fn load_tuned(cfg: &Config) -> Option<HaParams> {
    let s = std::fs::read_to_string(cfg.out_dir.join("optimize.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&s).ok()?;
    serde_json::from_value(v.get("best")?.clone()).ok()
}

/// Extra parameter sets to compare: every `<data_dir>/params/*.json` (a HeatingParams JSON).
fn load_param_sets(cfg: &Config) -> Vec<(String, HaParams)> {
    let mut v = Vec::new();
    if let Ok(rd) = std::fs::read_dir(cfg.data_dir.join("params")) {
        let mut paths: Vec<_> = rd.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
        paths.sort();
        for p in paths {
            if let Ok(s) = std::fs::read_to_string(&p)
                && let Ok(h) = serde_json::from_str::<HaParams>(&s)
            {
                v.push((p.file_stem().unwrap().to_string_lossy().to_string(), h));
            }
        }
    }
    v
}

/// Generic defaults for this site's rooms (sleep rooms = rooms with a sleeper).
fn generic_params(cfg: &Config) -> HaParams {
    let rooms: Vec<(String, bool)> = cfg.rooms.iter().map(|r| (r.id.clone(), r.sleeper.is_some())).collect();
    HaParams::generic(&rooms)
}

fn cmd_simulate(cfg: &Config, n_mc: usize) -> Result<()> {
    let ds = extract::load(cfg)?;
    let models = scenarios::load_models(cfg)?;
    let comfort = comfort::load_profile(cfg);
    let hist = household::from_history(&ds, cfg);
    let seed_nights: Vec<household::Night> = hist.nights.clone();
    let seed_t0 = hist.t0;
    let nominal: Vec<(household::Scenario, u64)> = scenarios::nominal_scenarios(&ds, cfg).into_iter().map(|s| (s, cfg.seed)).collect();
    let mc = scenarios::mc_scenarios(&ds, cfg, n_mc, cfg.seed ^ 0x5EED);
    let mut pols: Vec<(String, PolicyKind)> = vec![
        ("baseline".into(), PolicyKind::Baseline),
        ("fixed".into(), PolicyKind::Fixed),
        ("generic".into(), ha_kind(Box::new(generic_params(cfg)), "generic defaults (untuned)".into())),
    ];
    let extra_sets = load_param_sets(cfg);
    for (name, p) in &extra_sets {
        pols.push((name.clone(), ha_kind(Box::new(p.clone()), format!("parameter set '{name}'"))));
    }
    if let Some(t) = load_tuned(cfg) {
        pols.push(("ha_tuned".into(), ha_kind(Box::new(t), "HA tuned by ha-thermal".into())));
    }
    let mut nominal_res = Vec::new();
    for (_, k) in &pols {
        nominal_res.extend(scenarios::run_set(cfg, &models, &comfort, k, &nominal, &seed_nights, seed_t0, false));
    }
    let mut mc_sum = Vec::new();
    for (id, k) in &pols {
        if id == "baseline" {
            // replay is only defined on recorded data
            let hist_only: Vec<_> = mc.iter().filter(|(s, _)| s.hist_sp.is_some()).cloned().collect();
            let rs = scenarios::run_set(cfg, &models, &comfort, k, &hist_only, &seed_nights, seed_t0, true);
            mc_sum.push(scenarios::summarize_mc(id, "MC (history+noise only)", &rs));
            continue;
        }
        let rs = scenarios::run_set(cfg, &models, &comfort, k, &mc, &seed_nights, seed_t0, true);
        mc_sum.push(scenarios::summarize_mc(id, "MC (history+noise, synthetic fortnights, cold shifts, parameter draws)", &rs));
    }
    // sleep-detection / rule variants
    let base = load_tuned(cfg).unwrap_or_else(|| generic_params(cfg));
    let generated = extra_sets.first().map(|x| x.1.clone());
    let mut var_sum = Vec::new();
    for (label, p) in scenarios::variants(&base, generated.as_ref()) {
        let rs = scenarios::run_set(cfg, &models, &comfort, &ha_kind(Box::new(p), label.clone()), &mc, &seed_nights, seed_t0, true);
        var_sum.push(scenarios::summarize_mc(&label, "MC", &rs));
    }
    // simulator validation: replay observed setpoints, compare with observed readings
    let plant = models.plant();
    let mut pol = sim::Replay::new(cfg.rooms.len());
    let (_, tr) = sim::simulate(cfg, &plant, &comfort, &hist, &mut pol, &sim::SimOpts { react: false, burn_in_min: 0, record_trace: true });
    let mut validation = Vec::new();
    if let Some(tr) = &tr {
        for (r, rd) in ds.rooms.iter().enumerate() {
            let e: Vec<f64> = (360..ds.grid.n).filter(|&i| rd.y_heater[i].is_finite()).map(|i| tr.ta[r][i] as f64 - rd.y_heater[i]).collect();
            let sim_u: f64 = tr.u[r].iter().map(|v| *v as f64).sum::<f64>() / 60.0;
            let emu = ha_thermal_sim::thermostat::emulate(models.rule, &rd.y_heater, &rd.sp, &rd.mode);
            let obs_u: f64 = emu.iter().sum::<f64>() / 60.0;
            validation.push((rd.id.clone(), ha_thermal_sim::stats::rmse(&e), ha_thermal_sim::stats::mean(&e), sim_u - obs_u));
        }
        report::save_trace(cfg, "baseline_replay", tr)?;
    }
    // trace of the learned controller on history for the report
    let mut p2 = scenarios::make_policy(&ha_kind(Box::new(base.clone()), "trace".into()), cfg, &comfort, &hist, &seed_nights, seed_t0);
    let (_, tr2) = sim::simulate(cfg, &plant, &comfort, &hist, p2.as_mut(), &sim::SimOpts { react: true, burn_in_min: 0, record_trace: true });
    if let Some(t) = &tr2 {
        report::save_trace(cfg, "ha_history", t)?;
    }
    let mut cold = nominal[1].0.clone();
    cold.name = "cold".into();
    let mut p3 = scenarios::make_policy(&ha_kind(Box::new(base.clone()), "trace".into()), cfg, &comfort, &cold, &seed_nights, seed_t0);
    let (_, tr3) = sim::simulate(cfg, &plant, &comfort, &cold, p3.as_mut(), &sim::SimOpts { react: true, burn_in_min: 0, record_trace: true });
    if let Some(t) = &tr3 {
        report::save_trace(cfg, "ha_cold", t)?;
    }
    // inertness check: persons whose trust gates every room, marked untrusted
    let mut inert_runs = Vec::new();
    for pid in &base.global_trust_persons {
        let mut h = hist.clone();
        h.untrusted.push(pid.clone());
        let rs = scenarios::run_set(
            cfg,
            &models,
            &comfort,
            &ha_kind(Box::new(base.clone()), format!("{pid} untrusted")),
            &[(h, cfg.seed)],
            &seed_nights,
            seed_t0,
            false,
        );
        inert_runs.push((pid.clone(), rs));
    }
    let mut findings = Vec::new();
    // rule review from the deterministic runs of the generated controller
    let ref_label = extra_sets.first().map(|x| format!("parameter set '{}'", x.0)).unwrap_or_default();
    if let Some(v1) = nominal_res.iter().find(|r| r.policy == ref_label && r.scenario.starts_with("history")) {
        findings.push(format!(
            "Reference set on the recorded period: {:.1} commands/day, up to {} commands to one room within 30 min (away preset and the controller keep separate rate limits), {} visible-swing events (activity flicker toggles awake<->idle targets 1 C apart), {} nights with >2 commands while asleep.",
            v1.commands_per_day,
            v1.max_cmds_room_30min,
            v1.violations_by_type.iter().find(|t| t.0 == "swing").map(|t| t.1).unwrap_or(0),
            v1.violations_by_type.iter().find(|t| t.0 == "night_cmd").map(|t| t.1).unwrap_or(0)
        ));
    }
    if let Some(v1) = nominal_res.iter().find(|r| r.policy == ref_label && r.scenario.starts_with("cold snap")) {
        findings.push(format!(
            "Reference set in the -10 C cold snap: {} noticeable events ({}). Main mechanisms: whole-house away (setpoint 10) lets rooms cool for 10+ h and the first-arrival restore is not predictive (slow arrival); 1 C/30 min stepping after long setbacks delays comfort at wake.",
            v1.violations,
            v1.violations_by_type.iter().filter(|t| t.1 > 0).map(|t| format!("{} {}", t.0, t.1)).collect::<Vec<_>>().join(", ")
        ));
    }
    if let Some(base_v) = var_sum.get(1) {
        for v in var_sum.iter().skip(2) {
            findings.push(format!(
                "Variant '{}': noticeable events mean {:.2} -> {:.2}, p95/week {:.2} -> {:.2}, commands/day p95 {:.1} -> {:.1}, kWh/day {:.1} -> {:.1} (vs '{}').",
                v.policy, base_v.violations_mean, v.violations_mean, base_v.violations_per_week_p95, v.violations_per_week_p95,
                base_v.cmds_per_day_p95, v.cmds_per_day_p95, base_v.kwh_mean, v.kwh_mean, base_v.policy
            ));
        }
    }
    if let Some(v1) = nominal_res
        .iter()
        .filter(|r| r.policy == ref_label)
        .min_by(|a, b| a.min_gap_between_rooms_s.partial_cmp(&b.min_gap_between_rooms_s).unwrap_or(std::cmp::Ordering::Equal))
        && v1.min_gap_between_rooms_s < 10.0
    {
        findings.push(format!(
            "Bus spacing: the controller loop (mode single, up to ~3 min for 5 rooms) and the away entry/exit automations run independently, so two heating commands can hit the bus {:.0} s apart ({}). Fix: route every heating command through one queued script (e.g. script.heating_bus_send: mode queued, one climate call + 15 s delay) so the >=10 s spacing holds globally.",
            v1.min_gap_between_rooms_s, v1.scenario
        ));
    }
    findings.push("A room put into wall-pad away (외출) by a person is never taken out by the controller (temperature commands are rejected in away); it is held and reported as 'away' in the UI.".to_string());
    for (pid, rs) in &inert_runs {
        if let Some(r) = rs.first() {
            findings.push(format!(
                "With {pid}'s presence untrusted, every room gated on it stays 'unknown' -> {} commands in {:.1} days (the controller does nothing while signals are uncertain).",
                r.rooms.iter().map(|m| m.commands).sum::<usize>(),
                r.days
            ));
        }
    }
    let rep = scenarios::SimulationReport {
        nominal: nominal_res,
        mc: mc_sum,
        variants: var_sum,
        validation,
        comfort: comfort.clone(),
        evidence: comfort::evidence_bands(),
        findings,
    };
    write_json(cfg, "simulation.json", &rep)?;
    Ok(())
}

fn cmd_optimize(cfg: &Config, budget: usize, n_mc: usize, learn_mc: usize, weeks: usize) -> Result<()> {
    let ds = extract::load(cfg)?;
    let models = scenarios::load_models(cfg)?;
    let comfort = comfort::load_profile(cfg);
    let hist = household::from_history(&ds, cfg);
    let ctx = optimize::Ctx { cfg, models: &models, comfort: &comfort, seed_nights: hist.nights.clone(), seed_t0: hist.t0 };
    let mut start = load_param_sets(cfg).into_iter().find(|x| x.0 == "start").map(|x| x.1).unwrap_or_else(|| generic_params(cfg));
    // bug fix adopted as a constraint: away entry/exit share the per-room 30-min command budget
    start.share_rate_limit = true;
    // comfort targets from the profile (A stays the behavioural agent's / evidence target)
    for c in &comfort {
        if let Some(rp) = start.rooms.get_mut(&c.room) {
            rp.awake = c.awake;
        }
    }
    // principled start (generator rules, no idle setback, sleep setback limited to 1 C so a night
    // needs at most two commands, 30-min target dwell, away only when mild)
    for (id, rp) in start.rooms.iter_mut() {
        rp.idle = rp.awake;
        if let Some(c) = comfort.iter().find(|c| &c.room == id) {
            rp.deep = match c.sleep_band {
                Some((_, hi)) => hi.min(rp.awake - 1.0),
                None => rp.awake,
            };
        }
    }
    start.target_dwell_min = 30.0;
    start.away_min_outdoor = Some(5.0);
    let t = std::time::Instant::now();
    // 1) global: CMA-ES  2) discrete local search from the better of (CMA result, start)
    // 3) sleep-learning grid with those parameters  4) local search again
    let (b1, s0, sb1, h1, e1, _, _, mc0) = optimize::stage_b(&ds, &ctx, &start, budget / 2, n_mc);
    eprintln!("[optimize] stage B done ({:.0?})", t.elapsed());
    // multi-start local search: CMA result, principled start, and the previous run's optimum
    // (warm start for monthly relearning) - keep the best
    let mut starts = vec![if sb1.objective < s0.objective { b1.clone() } else { start.clone() }, start.clone()];
    if let Some(prev) = load_tuned(cfg) {
        starts.push(prev);
    }
    let mut c1: Option<(HaParams, f64)> = None;
    let mut h2 = Vec::new();
    let mut e2 = 0;
    for st in &starts {
        let (c, sc, h, e, _, _) = optimize::stage_c(&ds, &ctx, st, 25, n_mc);
        h2.extend(h);
        e2 += e;
        if c1.as_ref().is_none_or(|b| sc.objective < b.1) {
            c1 = Some((c, sc.objective));
        }
    }
    let c1 = c1.unwrap().0;
    eprintln!("[optimize] stage C1 done ({:.0?})", t.elapsed());
    let (grid, choice) = optimize::stage_a(&ds, &ctx, &c1, learn_mc, weeks);
    eprintln!("[optimize] stage A ({:.0?}): {}", t.elapsed(), choice.label);
    let mut c1a = c1.clone();
    c1a.sleep_detect = choice.detect;
    if let Some(l) = c1a.learning.as_mut() {
        l.window_nights = choice.window_nights;
        l.wake_q = choice.wake_q;
        l.bed_q = choice.bed_q;
        let keys: Vec<String> = l.prior.keys().cloned().collect();
        for k in keys {
            l.prior_weight.insert(k, choice.prior_weight);
        }
    }
    let (best, sb, h3, e3, nom_b, mc_b) = optimize::stage_c(&ds, &ctx, &c1a, 25, n_mc);
    eprintln!("[optimize] stage C2 done ({:.0?})", t.elapsed());
    let mut hist_obj = h1;
    hist_obj.extend(h2);
    hist_obj.extend(h3);
    let evals = e1 + e2 + e3;
    let out = optimize::OptOutput {
        learning_grid: grid,
        learning_choice: choice,
        start: start.clone(),
        best: best.clone(),
        objective_start: s0.objective,
        objective_best: sb.objective,
        feasible: sb.nominal_violations == 0 && sb.mc_violations_week_p95 <= 1.0,
        cma_history: hist_obj,
        evals,
        nominal_best: nom_b,
        mc_best: mc_b,
        mc_start: mc0,
    };
    write_json(cfg, "optimize.json", &out)?;
    let gj = optimize::generator_json(&best, &out, serde_json::json!({"score_start": s0, "score_best": sb}));
    write_json(cfg, "optimized_params.json", &gj)?;
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let mut cfg = Config::load(cli.config.as_deref())?;
    if let Some(db) = &cli.db {
        cfg.db_path = db.clone();
    }
    cfg.validate()?;
    GUARDED.store(cli.enforce_guard, std::sync::atomic::Ordering::Relaxed);
    cfg.ensure_dirs()?;
    match cli.cmd {
        Cmd::Extract => cmd_extract(&cfg)?,
        Cmd::Events => cmd_events(&cfg)?,
        Cmd::Fit { budget } => cmd_fit(&cfg, budget)?,
        Cmd::Capacity => cmd_capacity(&cfg)?,
        Cmd::Simulate { mc } => cmd_simulate(&cfg, mc)?,
        Cmd::Optimize { budget, mc, learn_mc, weeks } => cmd_optimize(&cfg, budget, mc, learn_mc, weeks)?,
        Cmd::Report => report::write(&cfg)?,
        Cmd::Cooling { mc } => {
            let db = db::Db::open(&cfg.db_path)?;
            let v = ha_thermal_sim::cooling::run_cli(&cfg, &db, mc)?;
            write_json(&cfg, "cooling.json", &v)?;
        }
        Cmd::Relearn { budget } => {
            cmd_extract(&cfg)?;
            cmd_fit(&cfg, budget)?;
            cmd_events(&cfg)?;
            cmd_capacity(&cfg)?;
            cmd_optimize(&cfg, 900, 10, 6, 8)?;
            cmd_simulate(&cfg, 30)?;
            report::write(&cfg)?;
        }
    }
    Ok(())
}
