//! Checks of the cooling study on the real site (`ha-thermal cooling --mc 30` output). Needs
//! private data: run with `HA_THERMAL_PRIVATE=<dir> cargo test -- --ignored` (dir/out/cooling.json).

fn study() -> serde_json::Value {
    let p = std::path::PathBuf::from(std::env::var("HA_THERMAL_PRIVATE").expect("HA_THERMAL_PRIVATE must point to the private data")).join("out/cooling.json");
    serde_json::from_str(&std::fs::read_to_string(&p).expect("out/cooling.json readable")).expect("out/cooling.json is JSON")
}

#[test]
#[ignore = "needs private household data"]
fn real_summer_study_is_sound() {
    let d = study();
    assert_eq!(d["guard_rejects"], 0, "a policy intent was rejected by the guard");
    // closed loop: Jul and Aug within 10 % of the meter
    for m in d["energy_model"]["closed_loop_validation"]["months"].as_array().unwrap() {
        let month = m["month"].as_str().unwrap();
        if month.ends_with("-07") || month.ends_with("-08") {
            let (a, s) = (m["actual_kwh"].as_f64().unwrap(), m["sim_kwh"].as_f64().unwrap());
            assert!((s - a).abs() / a < 0.10, "{month}: sim {s} vs meter {a}");
        }
    }
    assert!(d["energy_model"]["holdout_r2"].as_f64().unwrap() > 0.8);
    let house = d["pareto"]["house"].as_array().unwrap();
    let base = house.iter().find(|p| p["mode"] == "off").unwrap();
    let assist = house.iter().find(|p| p["label"] == d["pareto"]["chosen_assist"]["label"]).unwrap();
    assert_eq!(assist["noticeable_typical"], 0, "noticeable event on a typical day");
    assert!(assist["noticeable"].as_f64().unwrap() <= 1.0);
    assert!(assist["discomfort"].as_f64().unwrap() <= base["discomfort"].as_f64().unwrap() * 1.02 + 0.02);
    assert!(assist["cost_month"].as_f64().unwrap() < base["cost_month"].as_f64().unwrap());
    assert_eq!(d["noticeable_breakdown"]["best_assist"]["unexpected_power"], 0);
    for m in ["jul", "aug"] {
        let s = &d["summary"][m];
        let (lo, hi) = (s["ci"][0].as_f64().unwrap(), s["ci"][1].as_f64().unwrap());
        assert!(lo <= s["won_saved"].as_f64().unwrap() && s["won_saved"].as_f64().unwrap() <= hi);
    }
}
