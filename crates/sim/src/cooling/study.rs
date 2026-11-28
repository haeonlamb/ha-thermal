//! Orchestration of the cooling study: data -> models -> episodes -> policy variants x
//! Monte-Carlo -> tariff cost -> Pareto frontier, knee and the chosen "적정선" -> per-room
//! trade-offs -> JSON for the service / UI.

use super::plant::{Draw, Noticeable, PmvTable, SimOut, Variant, World};
use super::{data, model};
use ha_thermal_core::config::Config;
use ha_thermal_core::cooling::CoolingParams;
use ha_thermal_core::cooling::site::CoolingSiteCfg;
use ha_thermal_core::guard::CoolPermission;
use ha_thermal_core::source::HistorySource;
use ha_thermal_core::{stats, time};
use rayon::prelude::*;
use serde_json::json;

const SUMMER: [u32; 2] = [7, 8];

struct Eval {
    v: Variant,
    typical: SimOut,
    mc: Vec<SimOut>,
}

fn variants(nr: usize, has_sleep: bool) -> Vec<Variant> {
    let mut out = vec![Variant { label: OFF_LABEL.into(), perm: vec![CoolPermission::Off; nr], params: CoolingParams::default(), baseline: true }];
    let assist = vec![CoolPermission::Assist; nr];
    let offsets: &[f64] = if has_sleep { &[0.0, 1.0, 2.0] } else { &[0.0] };
    for &off in offsets {
        for mr in [true, false] {
            if off == 0.0 && !mr {
                continue;
            }
            for drift in [false, true] {
                for dry in [false, true] {
                    for wf in [false, true] {
                        if off == 0.0 && wf {
                            continue;
                        }
                        let p = CoolingParams {
                            sleep_early_offset: off,
                            sleep_deep_offset: off,
                            morning_return: mr,
                            drift,
                            dry_mode: dry,
                            wind_free_night: wf,
                            ..Default::default()
                        };
                        let mut parts = Vec::new();
                        if off > 0.0 {
                            parts.push(format!("잘 때 {off:.0}° 높게, {}", if mr { "일어나기 전 되돌림" } else { "일어난 뒤 되돌림" }));
                        }
                        if drift {
                            parts.push("깨어 있을 때 1° 올려 아끼기".into());
                        }
                        if dry {
                            parts.push("습하면 제습".into());
                        }
                        if wf {
                            parts.push("잘 때 무풍".into());
                        }
                        out.push(Variant { label: mode_label("보조", &parts), perm: assist.clone(), params: p, baseline: false });
                    }
                }
            }
        }
    }
    out
}

/// Label of the house-wide baseline: the family keeps using the aircons as before.
const OFF_LABEL: &str = "끔 (가족이 쓰는 그대로)";

/// "보조: 잘 때 1° 높게 · 습하면 제습" - the mode, then what the variant does in plain words.
fn mode_label(mode: &str, parts: &[String]) -> String {
    if parts.is_empty() { mode.to_string() } else { format!("{mode}: {}", parts.join(" · ")) }
}

/// What a variant does without its mode prefix (the settings cards already show the mode);
/// empty for the baseline and for a mode without extras.
fn variant_detail(label: &str) -> &str {
    label.split_once(": ").map_or("", |(_, d)| d)
}

/// AUTO variants built on top of the best ASSIST parameters (AUTO = assist + power decisions).
fn auto_variants(nr: usize, base: &CoolingParams, base_label: &str) -> Vec<Variant> {
    let auto = vec![CoolPermission::Auto; nr];
    let mut out = Vec::new();
    for empty in [20.0, 30.0, 60.0, 90.0] {
        for (pre, bed) in [(false, false), (true, false), (true, true)] {
            let mut p = base.clone();
            p.off_after_empty_min = empty;
            p.precool = pre;
            p.bed_precool = bed;
            let mut parts = vec![format!("빈 방은 {empty:.0}분 뒤 끔")];
            if pre {
                parts.push("귀가 전 미리 냉방".into());
            }
            if bed {
                parts.push("자기 전 미리 냉방".into());
            }
            let base_detail = variant_detail(base_label);
            if !base_detail.is_empty() {
                parts.push(base_detail.to_string());
            }
            out.push(Variant { label: mode_label("자동", &parts), perm: auto.clone(), params: p, baseline: false });
        }
    }
    out
}

fn month_plugs(h: &data::Hourly) -> [f64; 12] {
    let mut m = [0.0; 12];
    for i in 0..h.n {
        m[h.month(i) as usize - 1] += h.plugs_kwh[i];
    }
    m
}

struct Costs {
    /// per month (index = month-1): bill (KRW) of the household total
    bill: [f64; 12],
}

fn costs(o: &SimOut, cc: &CoolingSiteCfg, plugs: &[f64; 12], room_only: Option<(usize, &SimOut)>) -> Costs {
    let mut bill = [0.0; 12];
    for m in 0..12 {
        if plugs[m] <= 0.0 && o.kwh_month[m] <= 0.0 {
            continue;
        }
        // per-room variant: house = baseline house energy + this room's change
        let ac = match room_only {
            Some((r, base)) => base.kwh_month[m] - base.rooms[r].kwh_month[m] + o.rooms[r].kwh_month[m],
            None => o.kwh_month[m],
        };
        bill[m] = cc.tariff.cost_smooth(plugs[m] + cc.untracked_baseline_kwh + ac, m as u32 + 1);
    }
    Costs { bill }
}

fn summer_mean(b: &[f64; 12]) -> f64 {
    stats::mean(&SUMMER.iter().map(|m| b[*m as usize - 1]).collect::<Vec<_>>())
}

fn per_month(o: &SimOut) -> f64 {
    o.days / 30.44
}

pub fn run(cfg: &Config, src: &dyn HistorySource, mc: usize) -> anyhow::Result<serde_json::Value> {
    let t_start = std::time::Instant::now();
    let cc = CoolingSiteCfg::from_value(&cfg.cooling)?;
    let mc = if mc == 0 { cc.mc_runs } else { mc };
    let h = data::load(cfg, &cc, src)?;
    eprintln!("[cooling] {} hours from {} (outdoor-unit bias idle {:.1} / running {:.1} C)", h.n, time::fmt_kst(h.t0), h.unit_bias_idle, h.unit_bias_running);
    let em = model::fit_energy(&h, cc.holdout_frac).ok_or_else(|| anyhow::anyhow!("energy fit failed"))?;
    let rooms = model::fit_rooms(&h, cc.holdout_frac, &em);
    anyhow::ensure!(rooms.len() == h.rooms.len(), "a room model failed to fit");
    let eps = model::episodes(&h);
    let nr = h.rooms.len();
    let pmv = PmvTable::new(&cc.comfort);
    let sleep_est: Vec<Option<(f64, f64)>> = h
        .rooms
        .iter()
        .map(|r| {
            let p = cc
                .sleep_priors
                .get(&r.id)
                .map(|p| (p.bed.0, p.wake.0))
                .or_else(|| cfg.household.sleepers.iter().find(|s| s.room == r.id).map(|s| (s.bed_wd.0, s.wake_wd.0)))?;
            let bed = if p.0 < 12.0 { p.0 + 24.0 } else { p.0 };
            let wake = if p.1 < 12.0 { p.1 + 24.0 } else { p.1 };
            Some((bed, wake))
        })
        .collect();
    let muted: Vec<bool> = h.rooms.iter().map(|r| cc.muted_rooms.contains(&r.id)).collect();
    let offsets: Vec<f64> = h.rooms.iter().map(|r| cc.offset(&r.id)).collect();
    let world = World { h: &h, rooms: &rooms, energy: &em, episodes: &eps, cc: &cc, pmv: &pmv, sleep_est: sleep_est.clone(), muted, offsets };
    let plugs = month_plugs(&h);
    let draws: Vec<Draw> = (0..mc).map(|k| world.draw(cc.seed.wrapping_add(k as u64 * 7919), true)).collect();
    let typical = world.typical();
    let run_all = |vs: Vec<Variant>| -> Vec<Eval> {
        vs.into_par_iter()
            .map(|v| {
                let t = world.simulate(&v, &typical);
                let m: Vec<SimOut> = draws.iter().map(|d| world.simulate(&v, d)).collect();
                Eval { v, typical: t, mc: m }
            })
            .collect()
    };
    let vs = variants(nr, sleep_est.iter().any(|x| x.is_some()));
    eprintln!("[cooling] stage 1: {} assist variants x ({} MC + typical)", vs.len(), mc);
    let mut evals = run_all(vs);
    // stage 2: AUTO = the best assist (cheapest with comfort >= the family's and no noticeable
    // event on typical days) + power decisions
    {
        let b0 = &evals[0];
        let bc: Vec<f64> = b0.mc.iter().map(|o| summer_mean(&costs(o, &cc, &plugs, None).bill)).collect();
        let bd = stats::mean(&b0.mc.iter().map(|o| o.discomfort_per_day(None)).collect::<Vec<_>>());
        let _ = bc;
        let best = (1..evals.len())
            .filter(|&i| {
                evals[i].typical.noticeable(None) == 0
                    && stats::mean(&evals[i].mc.iter().map(|o| o.discomfort_per_day(None)).collect::<Vec<_>>()) <= bd * 1.02 + 0.02
            })
            .min_by(|&a, &b| {
                let ca = stats::mean(&evals[a].mc.iter().map(|o| summer_mean(&costs(o, &cc, &plugs, None).bill)).collect::<Vec<_>>());
                let cb = stats::mean(&evals[b].mc.iter().map(|o| summer_mean(&costs(o, &cc, &plugs, None).bill)).collect::<Vec<_>>());
                ca.partial_cmp(&cb).unwrap()
            })
            .unwrap_or(0);
        let (bp, bl) = (evals[best].v.params.clone(), evals[best].v.label.clone());
        let av = auto_variants(nr, &bp, if best == 0 { "" } else { &bl });
        eprintln!("[cooling] stage 2: {} auto variants on '{}'", av.len(), bl);
        evals.extend(run_all(av));
    }
    eprintln!("[cooling] house runs done ({:.0?})", t_start.elapsed());
    let base = &evals[0];
    let base_cost: Vec<Costs> = base.mc.iter().map(|o| costs(o, &cc, &plugs, None)).collect();
    // ---- house-level metrics per variant
    struct Pt {
        label: String,
        mode: &'static str,
        cost_month: f64,
        discomfort: f64,
        noticeable_month: f64,
        noticeable_typical: usize,
        guard_rejects: usize,
        saved: [Vec<f64>; 2],
        kwh_saved: [Vec<f64>; 2],
    }
    let mut pts = Vec::new();
    for e in &evals {
        let cs: Vec<Costs> = e.mc.iter().map(|o| costs(o, &cc, &plugs, None)).collect();
        let mut saved = [Vec::new(), Vec::new()];
        let mut kwh_saved = [Vec::new(), Vec::new()];
        for (k, c) in cs.iter().enumerate() {
            for (j, m) in SUMMER.iter().enumerate() {
                let mi = *m as usize - 1;
                saved[j].push(base_cost[k].bill[mi] - c.bill[mi]);
                kwh_saved[j].push(base.mc[k].kwh_month[mi] - e.mc[k].kwh_month[mi]);
            }
        }
        pts.push(Pt {
            label: e.v.label.clone(),
            mode: if e.v.baseline {
                "off"
            } else if e.v.perm[0] == CoolPermission::Auto {
                "auto"
            } else {
                "assist"
            },
            cost_month: stats::mean(&cs.iter().map(|c| summer_mean(&c.bill)).collect::<Vec<_>>()),
            discomfort: stats::mean(&e.mc.iter().map(|o| o.discomfort_per_day(None)).collect::<Vec<_>>()),
            noticeable_month: stats::mean(&e.mc.iter().map(|o| o.noticeable(None) as f64 / per_month(o)).collect::<Vec<_>>()),
            noticeable_typical: e.typical.noticeable(None),
            guard_rejects: e.mc.iter().map(|o| o.guard_rejects).sum::<usize>() + e.typical.guard_rejects,
            saved,
            kwh_saved,
        });
    }
    // ---- Pareto frontier (cost vs discomfort) and knee
    let frontier = |idx: &[usize]| -> Vec<usize> {
        let mut f: Vec<usize> = idx
            .iter()
            .copied()
            .filter(|&a| {
                !idx.iter().any(|&b| {
                    b != a
                        && pts[b].cost_month <= pts[a].cost_month
                        && pts[b].discomfort <= pts[a].discomfort
                        && (pts[b].cost_month < pts[a].cost_month || pts[b].discomfort < pts[a].discomfort)
                })
            })
            .collect();
        f.sort_by(|a, b| pts[*a].cost_month.partial_cmp(&pts[*b].cost_month).unwrap());
        f
    };
    let all: Vec<usize> = (0..pts.len()).collect();
    let quiet: Vec<usize> = all.iter().copied().filter(|&i| pts[i].noticeable_typical == 0).collect();
    let front = frontier(&quiet);
    let knee = knee_point(&front, |i| (pts[i].cost_month, pts[i].discomfort));
    // 적정선: minimum cost with comfort no worse than the family's own use (+2 %) and no
    // noticeable event on typical days (<= 1 per month in the Monte-Carlo)
    let base_disc = pts[0].discomfort;
    let chosen = quiet
        .iter()
        .copied()
        .filter(|&i| pts[i].discomfort <= base_disc * 1.02 + 0.02 && pts[i].noticeable_month <= 1.0)
        .min_by(|a, b| pts[*a].cost_month.partial_cmp(&pts[*b].cost_month).unwrap())
        .unwrap_or(0);
    let best_of = |mode: &str| -> usize {
        quiet
            .iter()
            .copied()
            .filter(|&i| pts[i].mode == mode && pts[i].discomfort <= base_disc * 1.02 + 0.02 && pts[i].noticeable_month <= 1.0)
            .min_by(|a, b| pts[*a].cost_month.partial_cmp(&pts[*b].cost_month).unwrap())
            .or_else(|| {
                all.iter()
                    .copied()
                    .filter(|&i| pts[i].mode == mode)
                    .min_by(|a, b| (pts[*a].noticeable_month, pts[*a].cost_month).partial_cmp(&(pts[*b].noticeable_month, pts[*b].cost_month)).unwrap())
            })
            .unwrap_or(0)
    };
    let best_assist = best_of("assist");
    let best_auto = best_of("auto");
    eprintln!(
        "[cooling] chosen '{}' (assist '{}', auto '{}'), knee {:?}",
        pts[chosen].label,
        pts[best_assist].label,
        pts[best_auto].label,
        knee.map(|k| pts[k].label.clone())
    );
    // ---- per-room trade-offs and per-room Pareto (each variant applied to one room only)
    let room_sets: Vec<(usize, usize)> = (0..nr).flat_map(|r| (1..evals.len()).map(move |v| (r, v))).collect();
    let room_runs: Vec<(usize, usize, SimOut, Vec<SimOut>)> = room_sets
        .par_iter()
        .map(|&(r, vi)| {
            let mut v = evals[vi].v.clone();
            let p = v.perm[r];
            v.perm = vec![CoolPermission::Off; nr];
            v.perm[r] = p;
            let t = world.simulate(&v, &typical);
            let m: Vec<SimOut> = draws.iter().map(|d| world.simulate(&v, d)).collect();
            (r, vi, t, m)
        })
        .collect();
    eprintln!("[cooling] room runs done ({:.0?})", t_start.elapsed());
    let mut room_pareto = serde_json::Map::new();
    let mut tradeoff = serde_json::Map::new();
    let mut room_json = Vec::new();
    for r in 0..nr {
        let rid = h.rooms[r].id.clone();
        let base_room_cost = stats::mean(&base.mc.iter().map(|o| summer_mean(&costs(o, &cc, &plugs, None).bill)).collect::<Vec<_>>());
        let base_disc_r = stats::mean(&base.mc.iter().map(|o| o.discomfort_per_day(Some(r))).collect::<Vec<_>>());
        let mut list = vec![
            json!({"label": evals[0].v.label, "mode": "off", "cost_month": base_room_cost.round(), "dcost_month": 0.0, "discomfort": round3(base_disc_r), "noticeable": 0.0}),
        ];
        let mut per_variant: Vec<(usize, f64, f64, f64, usize)> = Vec::new();
        for (rr, vi, t, m) in room_runs.iter().filter(|x| x.0 == r) {
            let _ = rr;
            let c = stats::mean(&m.iter().zip(&base.mc).map(|(o, b)| summer_mean(&costs(o, &cc, &plugs, Some((r, b))).bill)).collect::<Vec<_>>());
            let d = stats::mean(&m.iter().map(|o| o.discomfort_per_day(Some(r))).collect::<Vec<_>>());
            let n = stats::mean(&m.iter().map(|o| o.noticeable(Some(r)) as f64 / per_month(o)).collect::<Vec<_>>());
            per_variant.push((*vi, c, d, n, t.noticeable(Some(r))));
        }
        let quiet_r: Vec<&(usize, f64, f64, f64, usize)> = per_variant.iter().filter(|x| x.4 == 0).collect();
        let pick = |mode: &str| -> Option<(usize, f64, f64, f64)> {
            let ok: Vec<_> = quiet_r.iter().filter(|x| pts[x.0].mode == mode && x.2 <= base_disc_r * 1.02 + 0.02 && x.3 <= 0.5).collect();
            ok.iter().min_by(|a, b| a.1.partial_cmp(&b.1).unwrap()).map(|x| (x.0, x.1, x.2, x.3))
        };
        // trade-off per mode: the house-level choice for that mode applied to this room, or the
        // room's own best if the house choice is noticeable here
        let mut tr = serde_json::Map::new();
        tr.insert("off".into(), json!({"dcost_month": 0.0, "comfort": round3(base_disc_r), "noticeable": 0.0, "variant": evals[0].v.label, "detail": ""}));
        for (mode, house_pick) in [("assist", best_assist), ("auto", best_auto)] {
            let row = per_variant.iter().find(|x| x.0 == house_pick).map(|x| (x.0, x.1, x.2, x.3));
            let row = match (row, pick(mode)) {
                (Some(r0), _) if r0.3 <= 0.5 && r0.2 <= base_disc_r * 1.02 + 0.02 => Some(r0),
                (_, Some(p)) => Some(p),
                (r0, None) => r0,
            };
            if let Some((vi, c, d, n)) = row {
                tr.insert(
                    mode.into(),
                    json!({"dcost_month": (c - base_room_cost).round(), "comfort": round3(d), "noticeable": round3(n), "variant": evals[vi].v.label, "detail": variant_detail(&evals[vi].v.label)}),
                );
            }
        }
        tradeoff.insert(rid.clone(), serde_json::Value::Object(tr));
        // per-room frontier
        let mut cand: Vec<(usize, f64, f64, f64)> = quiet_r.iter().map(|x| (x.0, x.1, x.2, x.3)).collect();
        cand.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap());
        let mut fr: Vec<(usize, f64, f64, f64)> = Vec::new();
        for c in cand {
            if fr.last().is_none_or(|l| c.2 < l.2 - 1e-9) {
                fr.push(c);
            }
        }
        let knee_r = knee_point(&(0..fr.len()).collect::<Vec<_>>(), |i| (fr[i].1, fr[i].2));
        for (k, (vi, c, d, n)) in fr.iter().enumerate() {
            let mut o = json!({"label": evals[*vi].v.label, "mode": pts[*vi].mode, "cost_month": c.round(), "dcost_month": (c - base_room_cost).round(), "discomfort": round3(*d), "noticeable": round3(*n)});
            if knee_r == Some(k) {
                o["knee"] = json!(true);
            }
            list.push(o);
        }
        room_pareto.insert(rid.clone(), serde_json::Value::Array(list));
        let m = &rooms[r];
        let last = m.validation.first();
        let eps_r: Vec<&model::Episode> = eps.iter().filter(|e| e.room == r).collect();
        room_json.push(json!({
            "room": rid,
            "name": h.rooms[r].name,
            "pulldown_c_per_h": round3(m.pulldown_c_per_h),
            "gain": {"ua_out": round3(m.ua_out_per_h), "solar": round3(m.solar_c_per_h_per_kw), "r2": round3(m.r2), "free_running_at_30c": round3(m.free_running_at_30)},
            "kwh_per_c_hour": round3(m.kwh_per_c_hour_at_30),
            "validation": {"rmse_c": last.map(|v| round3(v.rmse_24h)), "persistence_rmse_c": last.map(|v| round3(v.persistence_24h)), "r2": last.map(|v| round3(v.r2_1h)), "n": m.n, "folds": m.validation},
            "moisture": {"r2": round3(m.d_r2), "holdout_rmse_g_per_kg": round3(m.d_validation_rmse), "coef": m.d},
            "coefficients": m.c,
            "standard_errors": m.se,
            "cap_full": m.cap_full,
            "episodes": eps_r.len(),
            "on_hours": eps_r.iter().map(|e| e.end - e.start).sum::<usize>(),
            "setpoint_median": stats::median(&eps_r.iter().map(|e| e.sp).collect::<Vec<_>>()),
            "has_wind_free": m.has_wind_free,
            "muted": cc.muted_rooms.contains(&h.rooms[r].id),
        }));
    }
    // ---- summary (chosen vs the family's own use)
    let summ = |i: usize| -> serde_json::Value {
        let mut o = serde_json::Map::new();
        for (j, m) in SUMMER.iter().enumerate() {
            let s = &pts[i].saved[j];
            let k = &pts[i].kwh_saved[j];
            let name = if *m == 7 { "jul" } else { "aug" };
            o.insert(
                name.into(),
                json!({
                    "kwh_saved": round1(stats::mean(k)), "kwh_ci": [round1(stats::quantile(k, 0.05)), round1(stats::quantile(k, 0.95))],
                    "won_saved": stats::mean(s).round(), "ci": [stats::quantile(s, 0.05).round(), stats::quantile(s, 0.95).round()],
                    "baseline_kwh": round1(stats::mean(&base.mc.iter().map(|o| o.kwh_month[*m as usize - 1]).collect::<Vec<_>>())),
                    "baseline_bill": stats::mean(&base_cost.iter().map(|c| c.bill[*m as usize - 1]).collect::<Vec<_>>()).round(),
                }),
            );
        }
        o.insert("variant".into(), json!(pts[i].label));
        serde_json::Value::Object(o)
    };
    // the default per-room mode is ASSIST: the headline numbers are for the best assist set
    let mut summary = summ(best_assist);
    summary["mode"] = json!("assist");
    summary["per_mode"] = json!({"assist": summ(best_assist), "auto": summ(best_auto), "best_overall": summ(chosen)});
    let house: Vec<serde_json::Value> = pts
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let mut o = json!({"label": p.label, "mode": p.mode, "cost_month": p.cost_month.round(), "discomfort": round3(p.discomfort), "noticeable": round3(p.noticeable_month), "noticeable_typical": p.noticeable_typical, "on_frontier": front.contains(&i), "guard_rejects": p.guard_rejects});
            if knee == Some(i) {
                o["knee"] = json!(true);
            }
            if chosen == i {
                o["chosen"] = json!(true);
            }
            o
        })
        .collect();
    // ---- closed-loop validation: the family's use replayed through the model vs the meter
    let mut val = Vec::new();
    for (m, kwh) in &em.monthly_kwh_actual {
        let mi: usize = m[5..7].parse::<usize>().unwrap_or(1) - 1;
        val.push(json!({"month": m, "actual_kwh": round1(*kwh), "sim_kwh": round1(base.typical.kwh_month_metered[mi])}));
    }
    let total_act: f64 = em.monthly_kwh_actual.iter().map(|x| x.1).sum();
    let total_sim: f64 = base.typical.kwh_month_metered.iter().sum();
    let guard_rejects: usize = pts.iter().map(|p| p.guard_rejects).sum();
    let chosen_params = evals[chosen].v.params.clone();
    let tariff_month_kwh: Vec<f64> = SUMMER
        .iter()
        .map(|m| plugs[*m as usize - 1] + cc.untracked_baseline_kwh + stats::mean(&base.mc.iter().map(|o| o.kwh_month[*m as usize - 1]).collect::<Vec<_>>()))
        .collect();
    let noticeable_breakdown = |i: usize| -> Noticeable {
        let mut n = Noticeable::default();
        for o in &evals[i].mc {
            let t = World::total_noticeable(o);
            n.unexpected_power += t.unexpected_power;
            n.swing += t.swing;
            n.night_noise += t.night_noise;
            n.too_cold_sleep += t.too_cold_sleep;
            n.hot_sleep += t.hot_sleep;
            n.reactions += t.reactions;
        }
        n
    };
    let mut labels = serde_json::Map::new();
    for (k, v) in [
        ("name", "요금제"),
        ("tier1_kwh", "1단계 상한 (기타월, kWh)"),
        ("tier2_kwh", "2단계 상한 (기타월, kWh)"),
        ("summer_tier1_kwh", "1단계 상한 (7–8월, kWh)"),
        ("summer_tier2_kwh", "2단계 상한 (7–8월, kWh)"),
        ("base_low", "기본요금 1단계 (원)"),
        ("base_mid", "기본요금 2단계 (원)"),
        ("base_high", "기본요금 3단계 (원)"),
        ("rate_low", "전력량요금 1단계 (원/kWh)"),
        ("rate_mid", "전력량요금 2단계 (원/kWh)"),
        ("rate_high", "전력량요금 3단계 (원/kWh)"),
        ("climate_rate", "기후환경요금 (원/kWh)"),
        ("fuel_adj_rate", "연료비조정요금 (원/kWh)"),
        ("vat", "부가가치세율 (0.1 = 10%)"),
        ("fund", "전력산업기반기금 요율 (0.027 = 2.7%)"),
        ("superuser_kwh", "슈퍼유저 기준 (kWh, 7–8·12–2월)"),
        ("superuser_rate", "슈퍼유저 요금 (원/kWh)"),
        ("summer_months", "하계 월"),
        ("standby_w", "실외기 대기전력 (W, 추정값)"),
        ("untracked_kwh_month", "계량하지 않는 기기의 월 전력 (kWh, 추정)"),
    ] {
        labels.insert(k.into(), json!(v));
    }
    let tariff_defaults = json!({
        "values": cc.tariff.to_flat(cc.standby_w, cc.untracked_baseline_kwh),
        "labels": labels,
        "voltage": cc.voltage,
        "presets": {"low": ha_thermal_core::cooling::tariff::Tariff::default().to_flat(cc.standby_w, cc.untracked_baseline_kwh), "high": ha_thermal_core::cooling::tariff::Tariff::high_voltage().to_flat(cc.standby_w, cc.untracked_baseline_kwh)},
        "source": cc.tariff.source,
        "note": "아파트·주택은 대부분 저압(종합계약·호별계약)이에요. 관리비 고지서에 고압(단일계약)으로 나오면 고압을 고르세요. 연료비조정요금은 분기마다 바뀌어요(한국전력 전기요금표).",
    });
    eprintln!("[cooling] done in {:.0?}; guard rejects {guard_rejects}", t_start.elapsed());
    Ok(json!({
        "fitted": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
        "period": {"from": time::fmt_kst(h.t0), "to": time::fmt_kst(h.ts(h.n - 1)), "hours": h.n, "months": cc.months},
        "rooms": room_json,
        "energy_model": {
            "r2": round3(em.r2),
            "holdout_r2": em.holdout.first().map(|x| round3(x.1)),
            "holdout": em.holdout,
            "rmse_wh": em.rmse_wh.round(),
            "n": em.n,
            "coefficients": {"running_wh": em.e[0], "wh_per_request": em.e[1], "wh_per_request_per_k_above_26": em.e[2], "part_load_wh_per_request2_per_100": em.e[3]},
            "standard_errors": em.se,
            "corr_sum_capacity_request": round3(em.corr_sum_cap),
            "closed_loop_validation": {"months": val, "total_actual_kwh": round1(total_act), "total_sim_kwh": round1(total_sim)},
            "note": "실외기 전력을 실내기들이 요청한 냉방량, 바깥 온도(26° 초과분), 가동 여부로 계산해요. 실외기 계량기는 압축기가 도는 동안만 세기 때문에 대기전력과 실내기 팬 전력은 따로 더했어요.",
        },
        "tariff": {
            "name": cc.tariff.name,
            "voltage": cc.voltage,
            "month_kwh_baseline": round1(stats::mean(&tariff_month_kwh)),
            "month_kwh_baseline_jul_aug": tariff_month_kwh.iter().map(|x| round1(*x)).collect::<Vec<_>>(),
            "marginal_krw_per_kwh": tariff_month_kwh.iter().zip(SUMMER).map(|(k, m)| cc.tariff.marginal(*k, m).round()).collect::<Vec<_>>(),
            "plugs_kwh_month": plugs.iter().map(|x| round1(*x)).collect::<Vec<_>>(),
            "untracked_kwh_month": cc.untracked_baseline_kwh,
        },
        "tariff_defaults": tariff_defaults,
        "pareto": {
            "house": house,
            "rooms": room_pareto,
            "knee": knee.map(|k| json!({"label": pts[k].label, "cost_month": pts[k].cost_month.round()})),
            "chosen": {"label": pts[chosen].label, "cost_month": pts[chosen].cost_month.round(), "rule": "7·8월 요금이 가장 적은 방식. 단, 지금처럼 쓸 때보다 2% 넘게 불편하지 않고, 평소 날에는 가족이 느낄 변화가 없으며, 생활을 무작위로 바꿔 본 여름에도 한 달 1건 이하일 것"},
            "chosen_assist": {"label": pts[best_assist].label, "cost_month": pts[best_assist].cost_month.round()},
            "chosen_auto": {"label": pts[best_auto].label, "cost_month": pts[best_auto].cost_month.round()},
            "baseline": {"label": pts[0].label, "cost_month": pts[0].cost_month.round(), "discomfort": round3(pts[0].discomfort)},
        },
        "summary": summary,
        "tradeoff": tradeoff,
        "noticeable_breakdown": {"chosen": noticeable_breakdown(chosen), "best_assist": noticeable_breakdown(best_assist), "best_auto": noticeable_breakdown(best_auto), "runs": mc},
        "chosen_params": chosen_params,
        "assist_params": evals[best_assist].v.params,
        "auto_params": evals[best_auto].v.params,
        "guard_rejects": guard_rejects,
        "mc_runs": mc,
        "assumptions": [
            format!("outdoor-unit standby {} W and indoor fans {} W per running unit are not metered (the meter counts compressor time only) - assumed", cc.standby_w, cc.indoor_fan_w),
            format!("meter scale k = {} +- {:.0} % (no accuracy figure published for 0x8414)", cc.meter_k, cc.meter_k_sd * 100.0),
            format!("household total = tracked plugs + aircon + untracked {} kWh/month (input_number estimate)", cc.untracked_baseline_kwh),
            String::from("summer sleep times = configured priors (no summer presence/sleep history); MC draws around them"),
            format!("absences with the aircon left on: p = {} per daytime episode, {:.1} +- {:.1} h (assumption)", cc.p_leave_on, cc.leave_on_h.0, cc.leave_on_h.1),
            String::from("evening episode after 3 h without any aircon use = arrival after a 2-h house-wide absence (AUTO pre-cool evaluation)"),
            String::from("dry mode: 60 % capacity, 1.5x moisture removal, same energy per request as cool; wind-free: 45 % capacity, 5 % less energy (manufacturer range 0-10 %)"),
            format!("comfort judged in the occupied zone = ceiling intake - {:.1} C (per-room setting)", cc.intake_offset_default),
            String::from("awake comfort: PMV met 1.1 clo 0.5, |PMV| <= 0.5 (ISO 7730); sleep: 24.5-27 C humidity-adjusted band, draught penalty"),
            String::from("simulated person: undoes a policy raise after 20 min at PMV > 1 (awake) - counted as noticeable"),
        ],
        "limits": [
            "시간 평균 통계만 있음: 1시간보다 짧은 변화, 짧은 켜짐/꺼짐, 정확한 명령 시각은 관측되지 않음",
            "여름 설정온도 기록이 없음: 사용 구간마다 실내기가 유지한 온도로 사람의 설정을 추정",
            "켜져 있지만 목표에 도달해 용량 요청이 없는 상태가 1시간 넘으면 꺼짐과 구분되지 않음",
            "여름 재실·수면 기록이 없음: 재실은 기록된 에어컨 사용 구간, 수면 시간은 사전값 사용",
            "방 온도의 1시간 변화는 잘 맞히지 못함(시간 평균 센서, 창문 개방 등). 봄에는 하루 앞 예측이 '지금 온도 그대로'라는 단순 예측과 비슷",
            "실내기의 냉방 요청값은 가동 중 정격 요청이며 실제 압축기 부하가 아님",
            "전력량계의 절대 정확도는 검증되지 않음: 절감액은 같은 모델·계량기 기준의 상대값",
        ],
        "sources": ["한국전력 전기요금표 · 전기공급약관 별표1 (주택용 저압·고압, 2026-11-28 확인)", "ISO 7730 / ASHRAE 55 (PMV 쾌적 기준)"],
        "runtime_s": t_start.elapsed().as_secs_f64().round(),
    }))
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}
fn round3(x: f64) -> f64 {
    (x * 1000.0).round() / 1000.0
}

/// Knee of a frontier sorted by cost: max distance to the chord between its ends (normalised).
fn knee_point(idx: &[usize], xy: impl Fn(usize) -> (f64, f64)) -> Option<usize> {
    if idx.len() < 3 {
        return idx.first().copied();
    }
    let (x0, y0) = xy(idx[0]);
    let (x1, y1) = xy(*idx.last().unwrap());
    let (sx, sy) = ((x1 - x0).abs().max(1e-9), (y1 - y0).abs().max(1e-9));
    let mut best = None;
    let mut bd = -1.0;
    for &i in idx {
        let (x, y) = xy(i);
        let (u, v) = ((x - x0) / sx, (y - y0) / sy);
        let (ux, uy) = ((x1 - x0) / sx, (y1 - y0) / sy);
        let d = (u * uy - v * ux).abs() / (ux * ux + uy * uy).sqrt();
        if d > bd {
            bd = d;
            best = Some(i);
        }
    }
    best
}
