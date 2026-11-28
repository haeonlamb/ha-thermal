//! Parity tests on a real site. They need private data: run with
//! `HA_THERMAL_PRIVATE=<dir> cargo test -- --ignored`, where the directory holds:
//!   config.legacy.json / config.json   site configs (legacy-semantics / production)
//!   data/cache/*                       `ha-thermal extract` output of the recorder snapshot
//!   out/models.json, out/optimize.json fitted plant and tuned parameters
//!   data/params/a_faithful.json, b_learned.json, data/tuned_legacy.json
//!   golden_legacy.json                 outputs of the original (pre-refactor) policy_ha.rs
//!
//! 1. `legacy_policy_reproduces_original_study`: the production policy module, configured with
//!    the original study's semantics, reproduces every simulation result of the original code
//!    exactly (nominal scenarios + Monte-Carlo, three parameter sets).
//! 2. `production_policy_meets_noticeable_constraints`: the production configuration (per-room
//!    trust, robust learner, command guard enforced) has 0 noticeable events on the recorded
//!    period and the guard never rejects a policy intent; prints cold-snap and MC p95 numbers.

use ha_thermal_core::policy::heating::HaParams;
use ha_thermal_sim::{comfort, config::Config, extract, household, scenarios, sim::SimResult};
use std::path::PathBuf;

fn private() -> PathBuf {
    let p = PathBuf::from(std::env::var("HA_THERMAL_PRIVATE").expect("HA_THERMAL_PRIVATE must point to the private data"));
    assert!(p.join("golden_legacy.json").exists(), "{} has no golden_legacy.json", p.display());
    p
}

fn load_params(p: &std::path::Path) -> HaParams {
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

fn summary(r: &SimResult) -> serde_json::Value {
    serde_json::json!({
        "violations": r.violations,
        "by_type": r.violations_by_type,
        "cmds_per_day": r.commands_per_day,
        "kwh": r.kwh,
        "boiler_on_h": r.boiler_on_h,
        "commands": r.rooms.iter().map(|m| m.commands).collect::<Vec<_>>(),
        "max30": r.max_cmds_room_30min,
    })
}

#[test]
#[ignore = "needs private household data"]
fn legacy_policy_reproduces_original_study() {
    let root = private();
    let cfg = Config::load(Some(&root.join("config.legacy.json"))).unwrap();
    let ds = extract::load(&cfg).unwrap();
    let models = scenarios::load_models(&cfg).unwrap();
    let comfort = comfort::load_profile(&cfg);
    let hist = household::from_history(&ds, &cfg);
    let nominal: Vec<_> = scenarios::nominal_scenarios(&ds, &cfg).into_iter().map(|s| (s, cfg.seed)).collect();
    let mc = scenarios::mc_scenarios(&ds, &cfg, 6, cfg.seed ^ 0x5EED);
    let golden: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(root.join("golden_legacy.json")).unwrap()).unwrap();
    let sets = [
        ("faithful", load_params(&root.join("data/params/a_faithful.json"))),
        ("learned", load_params(&root.join("data/params/b_learned.json"))),
        ("tuned", load_params(&root.join("data/tuned_legacy.json"))),
    ];
    let mut mismatches = Vec::new();
    for (k, p) in sets {
        let kind = scenarios::PolicyKind::Ha(Box::new(p), k.into());
        let nom = scenarios::run_set(&cfg, &models, &comfort, &kind, &nominal, &hist.nights, hist.t0, false);
        let mcr = scenarios::run_set(&cfg, &models, &comfort, &kind, &mc, &hist.nights, hist.t0, true);
        for (set, rs) in [("nominal", &nom), ("mc", &mcr)] {
            for (i, r) in rs.iter().enumerate() {
                let g = &golden[k][set][i];
                let s = summary(r);
                for f in ["violations", "by_type", "commands", "max30"] {
                    if s[f] != g[f] {
                        mismatches.push(format!("{k}/{set}[{i}] {f}: new {} vs original {}", s[f], g[f]));
                    }
                }
                for f in ["cmds_per_day", "kwh", "boiler_on_h"] {
                    let (a, b) = (s[f].as_f64().unwrap(), g[f].as_f64().unwrap());
                    if (a - b).abs() > 1e-9 * b.abs().max(1.0) {
                        mismatches.push(format!("{k}/{set}[{i}] {f}: new {a} vs original {b}"));
                    }
                }
            }
        }
        eprintln!(
            "{k}: nominal violations {:?} (original {:?})",
            nom.iter().map(|r| r.violations).collect::<Vec<_>>(),
            golden[k]["nominal"].as_array().unwrap().iter().map(|g| g["violations"].as_u64().unwrap()).collect::<Vec<_>>()
        );
    }
    assert!(mismatches.is_empty(), "{} mismatches:\n{}", mismatches.len(), mismatches.join("\n"));
}

#[test]
#[ignore = "needs private household data"]
fn production_policy_meets_noticeable_constraints() {
    let root = private();
    let cfg = Config::load(Some(&root.join("config.json"))).unwrap();
    let ds = extract::load(&cfg).unwrap();
    let models = scenarios::load_models(&cfg).unwrap();
    let comfort = comfort::load_profile(&cfg);
    let hist = household::from_history(&ds, &cfg);
    let p = load_params(&root.join("data/tuned_legacy.json")).with_production_options();
    let kind = scenarios::PolicyKind::HaGuarded(Box::new(p), "production".into());
    let nominal: Vec<_> = scenarios::nominal_scenarios(&ds, &cfg).into_iter().map(|s| (s, cfg.seed)).collect();
    let nom = scenarios::run_set(&cfg, &models, &comfort, &kind, &nominal, &hist.nights, hist.t0, false);
    let mc = scenarios::mc_scenarios(&ds, &cfg, 30, cfg.seed ^ 0x5EED);
    let mcr = scenarios::run_set(&cfg, &models, &comfort, &kind, &mc, &hist.nights, hist.t0, true);
    let s = scenarios::summarize_mc("production", "MC", &mcr);
    for r in &nom {
        eprintln!(
            "{:<40} violations {:>3} {:?} cmds/day {:.1} guard rejects {}",
            r.scenario,
            r.violations,
            r.violations_by_type.iter().filter(|t| t.1 > 0).collect::<Vec<_>>(),
            r.commands_per_day,
            r.extra["guard_rejects"]
        );
    }
    eprintln!(
        "MC n={} violations mean {:.2} p95/week {:.2} cmds/day p95 {:.1} by type p95 {:?}",
        s.n, s.violations_mean, s.violations_per_week_p95, s.cmds_per_day_p95, s.by_type_p95
    );
    let out = serde_json::json!({"nominal": nom.iter().map(|r| serde_json::json!({"scenario": r.scenario, "violations": r.violations, "by_type": r.violations_by_type, "cmds_per_day": r.commands_per_day, "guard_rejects": r.extra["guard_rejects"], "max30": r.max_cmds_room_30min, "min_gap_s": r.min_gap_between_rooms_s})).collect::<Vec<_>>(), "mc": s});
    // the private data folder is only read; the report goes to the temp folder
    let report = std::env::temp_dir().join("parity_production.json");
    std::fs::write(&report, serde_json::to_string_pretty(&out).unwrap()).unwrap();
    eprintln!("report: {}", report.display());
    assert_eq!(nom[0].violations, 0, "noticeable events on the recorded period");
    for r in nom.iter().chain(mcr.iter()) {
        assert_eq!(r.extra["guard_rejects"].as_u64().unwrap(), 0, "guard rejected a policy intent in {}: {}", r.scenario, r.extra["guard_reject_reasons"]);
        assert!(r.max_cmds_room_30min <= 1, "two commands to one room within 30 min in {}", r.scenario);
        assert!(r.min_gap_between_rooms_s.is_nan() || r.min_gap_between_rooms_s >= 15.0, "bus spacing in {}", r.scenario);
        assert_eq!(r.rooms.iter().map(|m| m.commands_quiet_hours).sum::<usize>(), 0, "commands in quiet hours in {}", r.scenario);
    }
}
