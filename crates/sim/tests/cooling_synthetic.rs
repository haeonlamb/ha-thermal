//! Cooling study on a synthetic summer (generic example site, no private data): the fits recover
//! the generating parameters, the closed loop reproduces the metered energy, the command guard
//! never rejects a policy intent, ASSIST never switches a unit on or off and saves money without
//! making comfort worse than the family's own use.

use ha_thermal_core::config::Config;
use ha_thermal_core::cooling::comfort::{humidity_ratio, rh_from_ratio};
use ha_thermal_core::rng::Rng;
use ha_thermal_core::source::{MemHistory, StatRow};
use ha_thermal_core::time;
use ha_thermal_sim::cooling::{self, data, model};

struct Truth {
    c4: f64,
    e1: f64,
}

/// Two cooled rooms (example config: living, bedroom), June 1 - August 31.
fn synthetic(dir: &std::path::Path) -> (Config, MemHistory, Truth) {
    let cfg = Config { openmeteo_path: dir.join("om.json"), ..Default::default() };
    let t0 = time::parse_kst("2026-06-01 00:00").unwrap();
    let n = 92 * 24;
    let mut rng = Rng::new(7);
    let mut times = Vec::new();
    let (mut to, mut rh_o, mut sw) = (Vec::new(), Vec::new(), Vec::new());
    for i in 0..=n {
        let ts = t0 + i as i64 * 3600;
        let hod = time::kst_hour(ts);
        let season = ((i as f64 / 24.0 - 45.0) / 30.0).powi(2);
        let t = 30.0 - 4.0 * season + 4.0 * ((hod - 15.0) / 24.0 * std::f64::consts::TAU).cos() + rng.normal() * 0.8;
        times.push(ts as f64);
        to.push(t);
        rh_o.push((75.0 - 2.0 * (t - 28.0)).clamp(40.0, 98.0));
        sw.push(if (7.0..19.0).contains(&hod) { 700.0 * ((hod - 7.0) / 12.0 * std::f64::consts::PI).sin() } else { 0.0 });
    }
    std::fs::write(
        &cfg.openmeteo_path,
        serde_json::json!({"hourly": {"time": times, "temperature_2m": to, "relative_humidity_2m": rh_o, "shortwave_radiation": sw}}).to_string(),
    )
    .unwrap();
    let truth = Truth { c4: -1.8, e1: 35.0 };
    // per room: (cap_full, episode hours, setpoint)
    let rooms = [("living", 60.0, (18.0, 23.0), 26.0), ("bedroom", 17.0, (22.5, 31.0), 25.0)];
    let mut temp = [27.0, 27.0];
    let mut w = [humidity_ratio(27.0, 60.0); 2];
    let mut mh = MemHistory::default();
    let mut caps: Vec<Vec<f64>> = vec![vec![0.0; n]; 2];
    let mut sum = 0.0;
    let mut energy = Vec::new();
    for i in 0..n {
        let ts = t0 + i as i64 * 3600;
        let hod = time::kst_hour(ts);
        let a = if hod >= 12.0 { hod } else { hod + 24.0 };
        let mut sc = 0.0;
        for (r, (id, full, (on, off), sp)) in rooms.iter().enumerate() {
            let on_now = a >= *on && a < *off && rng.uniform() < 0.95;
            let g = 1.9 - 0.09 * temp[r] + 0.02 * to[i] + 0.25 * sw[i] / 1000.0 + 0.05 * (temp[1 - r] - temp[r]) + 0.04 * to[i];
            let f = if on_now && temp[r] > sp - 0.7 { ((g + 2.0 * (temp[r] - sp)) / -truth.c4).clamp(0.0, 1.0) } else { 0.0 };
            let t1 = temp[r] + g + truth.c4 * f + 0.15 * rng.normal();
            let wo = humidity_ratio(to[i], rh_o[i]);
            w[r] = (w[r] + 0.05 + 0.1 * (wo - w[r]) - 3.0 * f + 0.1 * rng.normal()).clamp(5.0, humidity_ratio(t1, 98.0));
            let cap = f * full;
            caps[r][i] = cap;
            sc += cap;
            let rh = rh_from_ratio(temp[r], w[r]);
            mh.stats.entry(format!("sensor.{id}_temperature")).or_default().push(StatRow {
                start_ts: ts,
                mean: temp[r],
                min: temp[r],
                max: temp[r],
                ..Default::default()
            });
            mh.stats.entry(format!("sensor.{id}_aircon_humidity")).or_default().push(StatRow {
                start_ts: ts,
                mean: rh,
                min: rh,
                max: rh,
                ..Default::default()
            });
            mh.stats.entry(format!("sensor.{id}_aircon_capacity_request")).or_default().push(StatRow {
                start_ts: ts,
                mean: cap,
                min: 0.0,
                max: if cap > 0.0 { *full } else { 0.0 },
                ..Default::default()
            });
            temp[r] = t1;
        }
        let e = if sc > 0.0 { 40.0 + truth.e1 * sc + 1.2 * sc * (to[i] - 26.0).max(0.0) - 2.0 * sc * sc / 100.0 + 20.0 * rng.normal() } else { 0.0 };
        sum += e.max(0.0);
        energy.push(e);
        mh.stats.entry(cfg.aircon_energy_stat.clone()).or_default().push(StatRow { start_ts: ts, sum, state: sum, ..Default::default() });
        let unit = to[i] + if sc > 0.0 { 3.0 } else { 2.0 };
        mh.stats.entry(cfg.outdoor_unit_stat.clone()).or_default().push(StatRow { start_ts: ts, mean: unit, ..Default::default() });
    }
    let _ = (caps, energy);
    (cfg, mh, truth)
}

#[test]
fn synthetic_summer_fits_and_policy() {
    let dir = std::env::temp_dir().join(format!("ha-thermal-cooling-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (cfg, mh, truth) = synthetic(&dir);
    let cc = ha_thermal_core::cooling::site::CoolingSiteCfg::from_value(&cfg.cooling).unwrap();
    let h = data::load(&cfg, &cc, &mh).unwrap();
    assert_eq!(h.rooms.len(), 2);
    let em = model::fit_energy(&h, 0.3).unwrap();
    assert!(em.r2 > 0.9, "energy r2 {}", em.r2);
    assert!((em.e[1] - truth.e1).abs() / truth.e1 < 0.15, "e1 {} vs {}", em.e[1], truth.e1);
    let rooms = model::fit_rooms(&h, 0.3, &em);
    for m in &rooms {
        assert!((m.c[4] - truth.c4).abs() / truth.c4.abs() < 0.35, "{} pull-down {} vs {}", m.room, m.c[4], truth.c4);
    }
    let out = cooling::run_cli(&cfg, &mh, 3).unwrap();
    assert_eq!(out["guard_rejects"], 0, "guard rejected a policy intent");
    // the family's use replayed through the fitted model reproduces the meter (+-15 %)
    let v = &out["energy_model"]["closed_loop_validation"];
    let (a, s) = (v["total_actual_kwh"].as_f64().unwrap(), v["total_sim_kwh"].as_f64().unwrap());
    assert!((s - a).abs() / a < 0.15, "closed loop {s} vs metered {a}");
    // assist: never powers units, cheaper or equal, comfort not worse than the family's own use
    let house = out["pareto"]["house"].as_array().unwrap();
    let base = &house[0];
    let chosen = house.iter().find(|p| p["chosen"] == true).unwrap();
    assert!(chosen["cost_month"].as_f64().unwrap() <= base["cost_month"].as_f64().unwrap() + 1.0);
    assert!(chosen["discomfort"].as_f64().unwrap() <= base["discomfort"].as_f64().unwrap() * 1.02 + 0.02);
    assert_eq!(chosen["noticeable_typical"], 0);
    let nb = &out["noticeable_breakdown"]["best_assist"];
    assert_eq!(nb["unexpected_power"], 0, "assist switched a unit on/off");
    for r in ["living", "bedroom"] {
        let t = &out["tradeoff"][r];
        assert!(t["off"].is_object() && t["assist"].is_object(), "{t}");
    }
    assert!(out["tariff_defaults"]["values"]["rate_mid"].as_f64().unwrap() > 200.0);
    assert!(out["summary"]["jul"]["won_saved"].is_number());
    std::fs::remove_dir_all(&dir).ok();
}
