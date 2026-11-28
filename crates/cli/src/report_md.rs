//! REPORT.md (Korean) + SVG figures. Reads out/*.json tolerantly (NaN were written as null).

use crate::svg::{Chart, Kind, histogram};
use anyhow::Result;
use ha_thermal_sim::config::Config;
use ha_thermal_sim::extract;
use ha_thermal_sim::kalman;
use ha_thermal_sim::model::{DiscCache, P};
use ha_thermal_sim::time;
use serde_json::Value;
use std::fmt::Write as _;

fn rd(cfg: &Config, name: &str) -> Value {
    std::fs::read_to_string(cfg.out_dir.join(name)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(Value::Null)
}

fn f(v: &Value) -> f64 {
    v.as_f64().unwrap_or(f64::NAN)
}

fn n0(x: f64) -> String {
    if x.is_finite() { format!("{x:.0}") } else { "–".into() }
}
fn n1(x: f64) -> String {
    if x.is_finite() { format!("{x:.1}") } else { "–".into() }
}
fn n2(x: f64) -> String {
    if x.is_finite() { format!("{x:.2}") } else { "–".into() }
}
fn n3(x: f64) -> String {
    if x.is_finite() { format!("{x:.3}") } else { "–".into() }
}

fn ko(cfg: &Config, id: &str) -> String {
    cfg.rooms.iter().find(|r| r.id == id).map(|r| format!("{}({})", r.name_ko, id)).unwrap_or(id.into())
}

fn arr(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

/// Length of the extracted record in days.
fn record_days(ex: &Value) -> f64 {
    ex["n_minutes"].as_f64().unwrap_or(f64::NAN) / 1440.0
}

/// "lo–hi %" of a per-room fraction in the extract report (e.g. the loop-open share).
fn room_pct_range(ex: &Value, key: &str) -> String {
    let v: Vec<f64> = arr(&ex["rooms"]).iter().map(|r| 100.0 * f(&r[key])).filter(|x| x.is_finite()).collect();
    if v.is_empty() {
        return "–".into();
    }
    let lo = v.iter().copied().fold(f64::INFINITY, f64::min);
    let hi = v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    format!("{}–{} %", n0(lo), n0(hi))
}

/// Rooms of the configuration without a 0.1 °C sensor (heater thermometer only).
fn rooms_without_fine(cfg: &Config) -> Vec<String> {
    cfg.rooms.iter().filter(|r| r.fine_sensor.is_none()).map(|r| r.name_ko.clone()).collect()
}

fn save_svg(cfg: &Config, name: &str, c: &Chart) -> Result<String> {
    let dir = cfg.report_dir.join("figs");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join(name), c.render())?;
    Ok(format!("figs/{name}"))
}

fn summary_cell(s: &Value) -> String {
    let n = s["n"].as_u64().unwrap_or(0);
    if n == 0 {
        return "–".into();
    }
    format!(
        "{} [{}–{}] (n={}, 중앙값 95%CI {}–{})",
        n0(f(&s["median"])),
        n0(f(&s["p20"])),
        n0(f(&s["p80"])),
        n,
        n0(f(&s["median_ci"][0])),
        n0(f(&s["median_ci"][1]))
    )
}

pub fn write(cfg: &Config) -> Result<()> {
    std::fs::create_dir_all(cfg.report_dir.join("figs"))?;
    let ex = rd(cfg, "extract_report.json");
    let ev = rd(cfg, "events.json");
    let fit = rd(cfg, "fit.json");
    let cap = rd(cfg, "capacity.json");
    let sim = rd(cfg, "simulation.json");
    let opt = rd(cfg, "optimize.json");
    let genj = rd(cfg, "optimized_params.json");
    let mut md = String::new();
    let w = &mut md;

    // ------------------------------------------------------------------ figures
    let figs = figures(cfg, &ev, &fit, &cap, &sim)?;

    // ------------------------------------------------------------------ header + summary
    writeln!(w, "# 우리 집 온돌 난방 — 열모델·응답시간·용량·제어 시뮬레이션 보고서")?;
    writeln!(w)?;
    writeln!(
        w,
        "생성: `ha-thermal report` · 데이터: `{}` (기록 {} ~ {}, {}분, KST) · 모든 온도는 별도 표기가 없으면 **월패드 보일러 온도계(1 °C) 눈금**입니다.",
        ex["db"].as_str().unwrap_or("-"),
        ex["t_start"].as_str().unwrap_or("-"),
        ex["t_end"].as_str().unwrap_or("-"),
        ex["n_minutes"].as_u64().unwrap_or(0)
    )?;
    writeln!(w)?;
    writeln!(w, "## 0. 한눈에 보기")?;
    writeln!(w)?;
    summary(w, cfg, &ex, &ev, &fit, &cap, &sim, &opt)?;

    // ------------------------------------------------------------------ 1 data
    writeln!(w, "\n## 1. 데이터와 전처리\n")?;
    writeln!(
        w,
        "- 1분 격자로 재표본화(LOCF), HA 재시작 구간(recorder_runs 공백)은 결측 처리, `unavailable/unknown` 동안 설정온도/모드는 유지(난방 컨트롤러는 HA와 무관하게 계속 동작)."
    )?;
    writeln!(
        w,
        "- 외출 판정은 설정온도 10{}.",
        cfg.heater_preset_reliable_after.as_ref().map(|t| format!(" ({t} 이전 preset_mode 속성은 신뢰하지 않음)")).unwrap_or_default()
    )?;
    writeln!(
        w,
        "- 보일러 루프의 개폐(`hvac_action`) 이력이 레코더에 없으면 보일러 온도계 정수값과 설정온도로 **에뮬레이션**합니다(규칙은 3장 우도 프로파일로 선택). RS485 수동 감청(명령 송신 없음) 로그가 `sniff_dir`에 있으면 규칙을 검증합니다.\n"
    )?;
    writeln!(
        w,
        "| 방 | 보일러 온도계 유효 | 0.1 °C 센서 유효 | 0.1 °C 센서−온도계 중앙값 [p10, p90] | 난방모드 비율 | 외출 비율 | 난방요청(온도계<설정) 비율 |"
    )?;
    writeln!(w, "|---|---|---|---|---|---|---|")?;
    for r in arr(&ex["rooms"]) {
        writeln!(
            w,
            "| {} | {:.0}% | {:.0}% | {} [{}, {}] | {:.0}% | {:.0}% | {:.1}% |",
            ko(cfg, r["id"].as_str().unwrap_or("")),
            100.0 * f(&r["heater_valid_frac"]),
            100.0 * f(&r["fine_valid_frac"]),
            n1(f(&r["median_fine_minus_heater"])),
            n1(f(&r["p10_fine_minus_heater"])),
            n1(f(&r["p90_fine_minus_heater"])),
            100.0 * f(&r["frac_heat_mode"]),
            100.0 * f(&r["frac_away"]),
            100.0 * f(&r["frac_call_for_heat"])
        )?;
    }
    let o = &ex["outdoor"];
    writeln!(w, "\n**외기 재구성.** {}", o["method"].as_str().unwrap_or(""))?;
    writeln!(
        w,
        "- Met.no(`{}`) {}건 vs Open-Meteo ERA5 {}건: 차이 평균 {} °C, RMSE {} °C, R² {}. 기간 외기 {} ~ {} °C (평균 {}), 평균 풍속 {} m/s.",
        cfg.weather_entity,
        o["n_metno"],
        o["n_openmeteo"],
        n2(f(&o["metno_minus_om_mean"])),
        n2(f(&o["metno_minus_om_rmse"])),
        n3(f(&o["metno_om_r2"])),
        n1(f(&o["t_min"])),
        n1(f(&o["t_max"])),
        n1(f(&o["t_mean"])),
        n1(f(&o["wind_mean_ms"]))
    )?;
    let u = &o["unit"];
    writeln!(
        w,
        "- 에어컨 실외기 공기온도 센서: 실외기 정지 중에도 +{} °C, 가동 중 +{} °C(n={}) 높게 읽음. 보정모형 T_unit = {} + {}·EMA_{}h(T_out) (R² {}, 잔차 σ {} °C) — 결측 보간에만 사용.",
        n1(f(&u["median_bias_idle"])),
        n1(f(&u["median_bias_running"])),
        u["n_running"],
        n2(f(&u["a"])),
        n2(f(&u["b"])),
        n1(f(&u["tau_h"])),
        n2(f(&u["r2"])),
        n2(f(&u["resid_sd"]))
    )?;
    writeln!(
        w,
        "- 일사: NOAA 태양고도(직접 구현) × Haurwitz 청천일사 × Kasten–Czeplak 운량 감쇠, Open-Meteo 단파복사가 있으면 그 값을 사용(정시 평균값을 −30분 이동)."
    )?;
    if let Some(p) = figs.get("outdoor") {
        writeln!(w, "\n![외기]({p})")?;
    }

    // ------------------------------------------------------------------ 2 events
    events_section(w, cfg, &ev, &figs)?;
    // ------------------------------------------------------------------ 3 fit
    fit_section(w, cfg, &ex, &fit, &figs)?;
    // ------------------------------------------------------------------ 4 capacity
    capacity_section(w, cfg, &cap, &figs)?;
    // ------------------------------------------------------------------ 5 comfort
    comfort_section(w, cfg, &sim)?;
    // ------------------------------------------------------------------ 6 simulation
    simulation_section(w, cfg, &sim, &opt, &figs)?;
    // ------------------------------------------------------------------ 7 optimisation
    optimisation_section(w, cfg, &opt, &genj)?;
    // ------------------------------------------------------------------ 8/9/10
    tail_sections(w, cfg, &ex, &ev, &sim)?;
    // ------------------------------------------------------------------ 11 household notes
    // Household-specific notes (findings in words, the site's own runbook) live outside the
    // repository; an optional `<data_dir>/report_notes.md` is appended as written.
    if let Ok(notes) = std::fs::read_to_string(cfg.data_dir.join("report_notes.md")) {
        writeln!(w, "\n## 11. 이 집 메모\n\n{}", notes.trim_end())?;
    }
    std::fs::write(cfg.report_dir.join("REPORT.md"), md)?;
    eprintln!("[report] {}", cfg.report_dir.join("REPORT.md").display());
    Ok(())
}

fn sim_find<'a>(sim: &'a Value, policy_prefix: &str, scen_prefix: &str) -> Option<&'a Value> {
    sim["nominal"]
        .as_array()?
        .iter()
        .find(|r| r["policy"].as_str().unwrap_or("").starts_with(policy_prefix) && r["scenario"].as_str().unwrap_or("").starts_with(scen_prefix))
}

fn mc_find<'a>(sim: &'a Value, id: &str) -> Option<&'a Value> {
    sim["mc"].as_array()?.iter().find(|r| r["policy"].as_str() == Some(id))
}

#[allow(clippy::too_many_arguments)]
fn summary(w: &mut String, cfg: &Config, ex: &Value, ev: &Value, fit: &Value, cap: &Value, sim: &Value, opt: &Value) -> Result<()> {
    let all = arr(&ev["summary"]).into_iter().find(|s| s["group"] == "all rooms").unwrap_or(Value::Null);
    let free_float: Vec<f64> = arr(&cap["rooms"]).iter().map(|r| f(&r["model"]["free_float_eq_at_0c"])).filter(|x| x.is_finite()).collect();
    writeln!(w, "**결론 요약**\n")?;
    writeln!(
        w,
        "1. **난방이 필요한 시간**: 보일러 루프가 열린(온도계 < 설정) 시간은 방별 {}입니다. 외기 0 °C에서 난방 없이 수렴하는 실내온도는 방별 {} °C{}.",
        room_pct_range(ex, "frac_call_for_heat"),
        arr(&cap["rooms"])
            .iter()
            .map(|r| format!("{} {}", r["room"].as_str().unwrap_or(""), n1(f(&r["model"]["free_float_eq_at_0c"]))))
            .collect::<Vec<_>>()
            .join(", "),
        if !free_float.is_empty() && free_float.iter().all(|t| *t >= 18.0) {
            " — 모든 방이 난방 없이도 18 °C 이상을 유지하므로, 제어가 바꾸는 것은 주로 '보일러가 켜질지 말지의 문턱'입니다"
        } else {
            ""
        }
    )?;
    let regs = arr(&ev["regressions"]);
    let r2_max = regs.iter().map(|r| f(&r[1]["r2"])).filter(|x| x.is_finite()).fold(f64::NAN, f64::max);
    writeln!(
        w,
        "2. **응답시간**(수동 설정 상향 {}건): 열이 실제로 오르기 시작하는 지연 t1 중앙값 **{} 분**, 첫 +1 °C t2 중앙값 **{} 분** (p20–p80 {}–{}, Kaplan–Meier {} 분), 목표 도달 t3 **{} 분**, 오버슈트 중앙값 +{} °C. 회귀(외기·풍속·습도·일사·시간대·동시난방) 설명력 R² 최대 {}, 부트스트랩 CI가 0을 벗어난 계수 {}개(2장).",
        all["n_events"],
        n0(f(&all["t1"]["median"])),
        n0(f(&all["t2"]["median"])),
        n0(f(&all["t2"]["p20"])),
        n0(f(&all["t2"]["p80"])),
        n0(f(&all["t2_km"]["median"])),
        n0(f(&all["t3"]["median"])),
        n1(f(&all["overshoot"]["median"])),
        n2(r2_max),
        significant(&regs).len()
    )?;
    let best = arr(&fit["best"]);
    let all_two_state = !best.is_empty() && best.iter().all(|b| b["kind"].as_str().unwrap_or("").starts_with("R2C2"));
    writeln!(
        w,
        "3. **열모델**: 방별 최적 모형(BIC) = {}.{} 바닥 시정수(느린 모드) {} h.",
        best.iter().map(|b| format!("{} {}", b["room"].as_str().unwrap_or(""), kind_name(&b["kind"]))).collect::<Vec<_>>().join(", "),
        if all_two_state { " 모든 방에서 바닥(슬래브)+실내공기 2상태 모형이 선택됐습니다." } else { "" },
        arr(&fit["derived"]).iter().map(|d| format!("{} {}", d["room"].as_str().unwrap_or(""), n0(f(&d["tau_slow_h"])))).collect::<Vec<_>>().join(", ")
    )?;
    let balance: Vec<f64> = arr(&cap["rooms"]).iter().map(|r| f(&r["model"]["balance_point"][1][1])).filter(|x| x.is_finite()).collect();
    writeln!(
        w,
        "4. **용량**: 보일러 루프 연속 개방 시 2시간 평균 승온 {} °C/h; 21 °C 유지 한계 외기(밸런스 포인트) {}{}.",
        arr(&cap["rooms"])
            .iter()
            .map(|r| format!("{} {}", r["room"].as_str().unwrap_or(""), n2(f(&r["model"]["heatup_rate_2h"]))))
            .collect::<Vec<_>>()
            .join(", "),
        arr(&cap["rooms"])
            .iter()
            .map(|r| {
                let bp = f(&r["model"]["balance_point"][1][1]);
                format!("{} {}", r["room"].as_str().unwrap_or(""), if bp < -40.0 { "< −40 °C".to_string() } else { format!("{} °C", n0(bp)) })
            })
            .collect::<Vec<_>>()
            .join(", "),
        if !balance.is_empty() && balance.iter().all(|b| *b <= -15.0) {
            " — 모든 방이 −15 °C에서도 21 °C를 유지할 수 있어, 한계는 용량이 아니라 응답 속도입니다"
        } else {
            ""
        }
    )?;
    if let (Some(b), Some(h)) = (sim_find(sim, "baseline", "history"), sim_find(sim, "HA tuned", "history").or(sim_find(sim, "HA v1 + learned", "history"))) {
        writeln!(
            w,
            "5. **시뮬레이션(실측 {}일 재생)**: 기존 운전 대비 HA 컨트롤러 — 보일러 루프 시간 {} h → {} h, 추정 가스 {} → {} m³, 버스 명령 {}/일, 눈치챌 만한 불편 이벤트 {} → {} 건.",
            n1(record_days(ex)),
            n1(f(&b["boiler_on_h"])),
            n1(f(&h["boiler_on_h"])),
            n1(f(&b["gas_m3"])),
            n1(f(&h["gas_m3"])),
            n1(f(&h["commands_per_day"])),
            b["violations"],
            h["violations"]
        )?;
    }
    if let Some(m) = mc_find(sim, "ha_tuned").or(mc_find(sim, "ha_learned")) {
        writeln!(
            w,
            "6. **강건성(Monte-Carlo {}회: 실측 기간+잡음, 합성 2주, 외기 −3~−12 °C 이동, 모델 파라미터 사후분포 추출)**: 불편 이벤트 p95 {}건/주, 명령 p95 {}/일, 기상 후 쾌적 도달 p95 {} 분.",
            m["n"],
            n2(f(&m["violations_per_week_p95"])),
            n1(f(&m["cmds_per_day_p95"])),
            n0(f(&m["ttc_wake_p95"]))
        )?;
    }
    if !opt.is_null() {
        writeln!(
            w,
            "7. **최적화**: 수면시각 학습 = `{}`; 하드 제약(눈치챌 불편 0건, MC p95 ≤ 1건/주) {}. 결과는 `out/optimized_params.json`(애드온의 `params.json`).",
            opt["learning_choice"]["label"].as_str().unwrap_or("-"),
            if opt["feasible"].as_bool() == Some(true) { "만족" } else { "**미달 — 6·7장 참조**" }
        )?;
    }
    // rule review with evidence (Monte-Carlo variants around the tuned reference)
    let vars = arr(&sim["variants"]);
    let refv = vars.iter().find(|v| v["policy"].as_str().unwrap_or("").starts_with("reference: tuned"));
    if let Some(rv) = refv {
        writeln!(
            w,
            "8. **규칙 변형 비교(Monte-Carlo, 불편 이벤트 평균 / 주당 p95, 기준 = 최적화안 {} / {})**:",
            n2(f(&rv["violations_mean"])),
            n2(f(&rv["violations_per_week_p95"]))
        )?;
        let lines = [
            ("HA v1 as generated", "기존 자동화 규칙 그대로"),
            ("reference but idle setback", "활동↔비활동 1 °C 셋백(I=A−1)"),
            ("reference but deep sleep D = A-2", "수면 2 °C 셋백(D=A−2)"),
            ("reference but away always allowed", "집 비움 → 외출(10 °C) 항상 허용"),
            ("reference but sleep detection = Activity", "활동 기반 수면 감지"),
            ("reference but sleep detection = Hybrid", "혼합 수면 감지"),
        ];
        let ref_mean = f(&rv["violations_mean"]);
        for (key, text) in lines {
            if let Some(v) = vars.iter().find(|v| v["policy"].as_str().unwrap_or("").starts_with(key)) {
                let mean = f(&v["violations_mean"]);
                let verdict = if !(mean.is_finite() && ref_mean.is_finite()) {
                    ""
                } else if mean > ref_mean * 1.1 + 0.1 {
                    " → 기준보다 불편 많음"
                } else if mean < ref_mean * 0.9 - 0.1 {
                    " → 기준보다 불편 적음"
                } else {
                    " → 기준과 비슷(MC 잡음 수준)"
                };
                writeln!(
                    w,
                    "   - {}: 평균 {} / p95 {} 건/주, 명령 p95 {}/일{}",
                    text,
                    n2(mean),
                    n2(f(&v["violations_per_week_p95"])),
                    n1(f(&v["cmds_per_day_p95"])),
                    verdict
                )?;
            }
        }
        writeln!(
            w,
            "   - 외출 프리셋과 컨트롤러가 각자 30분 제한을 쓰면 한 방에 30분 내 2회 명령 가능 → **모든 명령이 방별 30분 예산을 공유**(서비스의 단일 명령 큐). 재실 신호를 신뢰할 수 없는 사람이 있으면 집 전체 외출은 하지 않음."
        )?;
    }
    let _ = cfg;
    writeln!(w)?;
    Ok(())
}

/// Univariate regressions whose bootstrap CI of the slope excludes 0, as "name (coef, R²)".
fn significant(regs: &[Value]) -> Vec<String> {
    regs.iter()
        .filter_map(|r| {
            let o = &r[1];
            let ci = &o["ci95"];
            if arr(ci).len() == 2 && (f(&ci[1][0]) > 0.0 || f(&ci[1][1]) < 0.0) {
                Some(format!("{} (계수 {}, R² {})", r[0].as_str().unwrap_or(""), n2(f(&o["beta"][1])), n2(f(&o["r2"]))))
            } else {
                None
            }
        })
        .collect()
}

fn opt_hold(cfg: &Config) -> String {
    std::fs::read_to_string(cfg.out_dir.join("optimized_params.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .map(|v| n1(f(&v["input_number"]["smart_heating_hold_hours"])))
        .unwrap_or_else(|| "3".into())
}

fn kind_name(v: &Value) -> String {
    match v.as_str().unwrap_or("") {
        "R1C1" => "1R1C",
        "R1C1WS" => "1R1C+풍속+일사",
        "R2C2" => "2R2C",
        "R2C2W" => "2R2C+풍속",
        "R2C2WS" => "2R2C+풍속+일사",
        "R2C2WSB" => "2R2C+풍속+일사+보일러공유",
        "R2C2WSBC" => "2R2C+풍속+일사+보일러+방간결합",
        x => x,
    }
    .to_string()
}

fn events_section(w: &mut String, cfg: &Config, ev: &Value, figs: &std::collections::HashMap<String, String>) -> Result<()> {
    writeln!(w, "\n## 2. 설정온도 변경 이벤트와 응답시간\n")?;
    writeln!(
        w,
        "정의: 3분 이내 연속 변경은 한 이벤트로 묶음. **t1** = 0.1 °C 센서의 꺾인직선(hinge) 회귀로 찾은 승온 시작(열적 지연), **t2** = 보일러 온도계가 5분 이상 유지되는 첫 +1 °C, **t3** = 새 설정온도 도달(5분 유지), 다음 변경 또는 8 h에서 우측 절단(Kaplan–Meier). 설정의 점검·테스트 구간(`maintenance`)은 제외. 값: 중앙값 [p20–p80] (n, 중앙값 부트스트랩 95% CI), 단위 분.\n"
    )?;
    writeln!(w, "| 그룹 | 이벤트 | t1 승온 시작 | t2 첫 +1 °C | t2 KM 중앙값 | t3 목표 도달 | 오버슈트(°C) |")?;
    writeln!(w, "|---|---|---|---|---|---|---|")?;
    for s in arr(&ev["summary"]) {
        writeln!(
            w,
            "| {} | {} | {} | {} | {} | {} | {} |",
            ko(cfg, s["group"].as_str().unwrap_or("")),
            s["n_events"],
            summary_cell(&s["t1"]),
            summary_cell(&s["t2"]),
            n0(f(&s["t2_km"]["median"])),
            summary_cell(&s["t3"]),
            n1(f(&s["overshoot"]["median"]))
        )?;
    }
    writeln!(w, "\n**하향(설정 낮춤/외출) 이벤트** — 실내가 −1 °C 내려가는 데 걸리는 시간(분): ")?;
    let (mut n_setback, mut n_dropped) = (0, 0);
    for s in arr(&ev["setback"]) {
        n_setback += s["n_events"].as_u64().unwrap_or(0);
        n_dropped += s["t2"]["n"].as_u64().unwrap_or(0);
        write!(w, "{}: {}건 중 {}건 관측, 중앙값 {}; ", ko(cfg, s["group"].as_str().unwrap_or("")), s["n_events"], s["t2"]["n"], n0(f(&s["t2"]["median"])))?;
    }
    if n_setback > 0 && 2 * n_dropped < n_setback {
        writeln!(w, "→ 절반 넘게 8시간 안에 1 °C도 떨어지지 않았습니다(절단). **설정 낮추기(셋백)로 얻는 절감이 작다**는 뜻입니다.\n")?;
    } else {
        writeln!(w)?;
    }
    writeln!(w, "**회귀 (비절단 상향 이벤트, 계수 [부트스트랩 95% CI], R²)**\n")?;
    writeln!(w, "| 모형 | n | 계수 | R² [95% CI] |")?;
    writeln!(w, "|---|---|---|---|")?;
    for r in arr(&ev["regressions"]) {
        let name = r[0].as_str().unwrap_or("");
        let o = &r[1];
        let coefs: Vec<String> = arr(&o["names"])
            .iter()
            .zip(arr(&o["beta"]))
            .zip(arr(&o["ci95"]))
            .skip(1)
            .map(|((n, b), c)| format!("{} {} [{}, {}]", n.as_str().unwrap_or(""), n2(f(&b)), n2(f(&c[0])), n2(f(&c[1]))))
            .collect();
        writeln!(w, "| {} | {} | {} | {} [{}, {}] |", name, o["n"], coefs.join("; "), n2(f(&o["r2"])), n2(f(&o["r2_ci95"][0])), n2(f(&o["r2_ci95"][1])))?;
    }
    let regs = arr(&ev["regressions"]);
    let sig = significant(&regs);
    let n_uni = regs.iter().filter(|r| !r[0].as_str().unwrap_or("").contains('+')).count();
    let ns: Vec<u64> = regs.iter().filter_map(|r| r[1]["n"].as_u64()).collect();
    let n_range = match (ns.iter().min(), ns.iter().max()) {
        (Some(lo), Some(hi)) if lo != hi => format!("{lo}–{hi}"),
        (Some(lo), _) => lo.to_string(),
        _ => "–".into(),
    };
    let verdict = if sig.is_empty() {
        "외기·풍속·일사·동시난방(공유 보일러) 효과는 **이 데이터로는 검출되지 않았습니다**".to_string()
    } else {
        format!("CI가 0을 벗어난 것은 {} — 단변량 {n_uni}개를 함께 봤으므로(본페로니 기준 α=0.05/{n_uni}) 우연일 가능성을 배제할 수 없습니다", sig.join(", "))
    };
    writeln!(w, "\n해석: 표본 n={n_range}. {verdict}. 예열 리드는 방별 상수(+한파 가산)로 두고, 극한 조건은 물리모형 시뮬레이션으로 보완합니다.\n")?;
    if let Some(p) = figs.get("events") {
        writeln!(w, "![응답시간 분포]({p})\n")?;
    }
    writeln!(
        w,
        "**난방 사이클·데드밴드.** 1분 에뮬레이션 기준 '유지' 구간(설정±1, 2시간 무변경) 루프 개방 비율: {}.",
        arr(&ev["cycles"]).iter().map(|c| format!("{} {}", c["room"].as_str().unwrap_or(""), n2(f(&c["duty_holding"])))).collect::<Vec<_>>().join(", ")
    )?;
    let sn = &ev["sniff"];
    let ntr = arr(&sn["transitions"]).len();
    if ntr == 0 {
        writeln!(
            w,
            "RS485 수동 감청 {:.1} h (명령 송신 없음): 대기↔난방 전환 **0건** — 감청 중 루프가 한 번도 열리지 않아 데드밴드를 직접 확인할 수 없었습니다. 데드밴드 규칙은 우도 프로파일(3장)로 선택했고, 감청 로그가 쌓이면 `relearn`이 자동으로 검증합니다.",
            f(&sn["hours"])
        )?;
    } else {
        let fmtv = |v: &Value| arr(v).iter().map(|x| n1(f(x))).collect::<Vec<_>>().join(", ");
        writeln!(
            w,
            "RS485 수동 감청 {:.1} h: 대기↔난방 전환 {}건 — 켜질 때 cur−tgt = [{}], 꺼질 때 cur−tgt = [{}], 켜짐 지속 [{}] 분.",
            f(&sn["hours"]),
            ntr,
            fmtv(&sn["on_at"]),
            fmtv(&sn["off_at"]),
            fmtv(&sn["on_durations_min"])
        )?;
    }
    Ok(())
}

fn fit_section(w: &mut String, cfg: &Config, ex: &Value, fit: &Value, figs: &std::collections::HashMap<String, String>) -> Result<()> {
    writeln!(w, "\n## 3. 그레이박스 열모델\n")?;
    writeln!(w, "모형(시간 단위 h, 보일러 온도계 눈금):\n")?;
    writeln!(
        w,
        "```\ndTa = k_fa(Tf−Ta) + k_o(1+kw·v)(To−Ta) + k_b(Tcore−Ta) + k_c(Toth−Ta) + g_s·S + w_a\ndTf = h·u·1/(1+β·n_other) − ρ·k_fa(Tf−Ta) + w_f\n관측: 0.1 °C 센서 y = Ta + b(t) + e,  b(t) = OU(평균 b_fine, 시정수 τ_b, 강도 σ_b)\n      보조 센서 y = Ta + b_aux + e\n      보일러 온도계 k ⇔ Ta + e ∈ [k−½, k+½)   (구간검열 우도, 가정밀도 갱신)\n```"
    )?;
    writeln!(
        w,
        "추정: 연속-이산 칼만필터 정확 이산화(행렬지수/고유분해 + Van Loan), 구간검열 관측은 절단정규분포 모멘트로 갱신(1/12 °C² 근사 대신 정확한 확률), 소량 이상치 혼합(0.3%). 약한 정보 사전분포(로그정규, 1 sd ≈ ×3)로 MAP 추정 — 루프가 열린 시간이 방별 {}이라 열린 시간이 짧을수록 일부 방향은 사전분포가 지배. 최적화: CMA-ES(IPOP 재시작 2회) + Nelder–Mead, 시드 고정; 표준오차는 수치 헤시안(라플라스 근사).\n",
        room_pct_range(ex, "frac_call_for_heat")
    )?;
    writeln!(w, "**보일러 루프 규칙(데드밴드) 우도 프로파일** (모형 2R2C+풍속+일사, {}개 방 합):\n", cfg.rooms.len())?;
    writeln!(w, "| 규칙 | 총 로그우도 | 방별 |\n|---|---|---|")?;
    for r in arr(&fit["rule_profile"]) {
        writeln!(
            w,
            "| {} | {} | {} |",
            r[0].as_str().unwrap_or(""),
            n1(f(&r[1])),
            arr(&r[2]).iter().map(|x| format!("{} {}", x[0].as_str().unwrap_or(""), n0(f(&x[1])))).collect::<Vec<_>>().join(", ")
        )?;
    }
    writeln!(
        w,
        "\n선택 규칙: 온도계 < 설정이면 루프 개방, 온도계 ≥ 설정 + {}이면 닫힘 (on_below={}, off_at={}) — 정수 온도계 1칸이 곧 데드밴드(실내 공기 기준 약 1 °C 진폭 + 바닥 축열에 의한 오버슈트).\n",
        fit["rule"]["off_at"], fit["rule"]["on_below"], fit["rule"]["off_at"]
    )?;
    writeln!(w, "**모형 선택 (전체 데이터, 낮을수록 좋음)**\n")?;
    writeln!(w, "| 방 | 모형 | k | logL | AIC | BIC |\n|---|---|---|---|---|---|")?;
    for s in arr(&fit["selection"]) {
        writeln!(
            w,
            "| {} | {} | {} | {} | {} | {} |",
            s["room"].as_str().unwrap_or(""),
            kind_name(&s["kind"]),
            s["k"],
            n1(f(&s["loglik"])),
            n1(f(&s["aic"])),
            n1(f(&s["bic"]))
        )?;
    }
    writeln!(w, "\n**선택 모형의 파라미터 (추정값 [95% CI])**\n")?;
    for b in arr(&fit["best"]) {
        let cells: Vec<String> =
            arr(&b["se"]).iter().map(|s| format!("{} {} [{}, {}]", s[0].as_str().unwrap_or(""), n3(f(&s[1])), n3(f(&s[3][0])), n3(f(&s[3][1])))).collect();
        writeln!(w, "- **{}** ({}): {}", ko(cfg, b["room"].as_str().unwrap_or("")), kind_name(&b["kind"]), cells.join(", "))?;
    }
    let coarse = rooms_without_fine(cfg);
    writeln!(
        w,
        "\n**표본외 검증** (시간순 30% 홀드아웃, 학습구간 파라미터로 필터링 후 개루프 예측; 0.1 °C 센서가 있는 방은 그 센서{}, RMSE °C; 괄호 = 지속성(persistence) 예측)\n",
        if coarse.is_empty() { String::new() } else { format!(", 없는 방({})은 정수 온도계 대비", coarse.join(", ")) }
    )?;
    writeln!(w, "| 방 | 모형 | 폴드 | 1 h | 6 h | 12 h | Ljung–Box Q(12) p | 잔차 ACF(1) |\n|---|---|---|---|---|---|---|---|")?;
    for v in arr(&fit["validation"]) {
        let kinds = ["R1C1", "R2C2", "R2C2WS"];
        let k = v["kind"].as_str().unwrap_or("");
        if !kinds.contains(&k) && !arr(&fit["best"]).iter().any(|b| b["room"] == v["room"] && b["kind"] == v["kind"]) {
            continue;
        }
        let rm = arr(&v["rmse_model"]);
        let rp = arr(&v["rmse_persistence"]);
        writeln!(
            w,
            "| {} | {} | {} | {} ({}) | {} ({}) | {} ({}) | {} | {} |",
            v["room"].as_str().unwrap_or(""),
            kind_name(&v["kind"]),
            v["fold"].as_str().unwrap_or(""),
            n2(f(&rm[0])),
            n2(f(&rp[0])),
            n2(f(&rm[1])),
            n2(f(&rp[1])),
            n2(f(&rm[2])),
            n2(f(&rp[2])),
            n3(f(&v["ljung_box"]["p_value"])),
            n2(f(&v["ljung_box"]["acf1"]))
        )?;
    }
    if let Some(sc) = fit.get("synthetic_check").filter(|v| !v.is_null()) {
        writeln!(
            w,
            "\n**합성데이터 복원 검증** (알려진 파라미터 → 히스테리시스 온도조절 → 1 °C 정수화 + 0.1 °C 센서 → 적합): {} — 동적 파라미터 최대 상대오차 {}%.",
            arr(&sc["estimate"])
                .iter()
                .map(|e| format!("{} {} (오차 {:.0}%)", e[0].as_str().unwrap_or(""), n3(f(&e[1])), 100.0 * f(&e[2])))
                .collect::<Vec<_>>()
                .join(", "),
            n0(100.0 * f(&sc["max_rel_err_dynamic"]))
        )?;
        writeln!(w, "같은 검증이 `cargo test`의 `tests/synthetic_recovery.rs`에 들어 있습니다.")?;
    }
    let mut keys: Vec<&String> = figs.keys().filter(|k| k.starts_with("fit_")).collect();
    keys.sort();
    for k in keys {
        writeln!(w, "\n![{k}]({})", figs[k])?;
    }
    Ok(())
}

fn capacity_section(w: &mut String, cfg: &Config, cap: &Value, figs: &std::collections::HashMap<String, String>) -> Result<()> {
    writeln!(w, "\n## 4. 난방 용량\n")?;
    writeln!(
        w,
        "| 방 | 시정수 빠름/느림 (h) | 루프 개방 후 +1 °C (분) [95% CI] | 2 h 평균 승온 (°C/h) | 외기 0 °C 무난방 평형 (°C) | 외기손실률 k_o@3 m/s (1/h) | 밸런스포인트 20/21/22 °C (단독) | 21 °C, 전 방 동시 | 필요 듀티 21 °C @ −10/0/10 °C | UA_out (W/K)* | 손실 순위 |"
    )?;
    writeln!(w, "|---|---|---|---|---|---|---|---|---|---|---|")?;
    for r in arr(&cap["rooms"]) {
        let m = &r["model"];
        let bp = arr(&m["balance_point"]);
        let fmtbp = |x: f64| if x < -40.0 { "<−40".to_string() } else { n0(x) };
        let duty = arr(&m["duty_21"]);
        let dsel: Vec<String> = duty.iter().filter(|d| [-10.0, 0.0, 10.0].contains(&f(&d[0]))).map(|d| n2(f(&d[1]))).collect();
        writeln!(
            w,
            "| {} | {}/{} | {} [{}, {}] | {} | {} | {} | {} | {} | {} | {} | {} |",
            ko(cfg, r["room"].as_str().unwrap_or("")),
            n2(f(&m["tau_fast_h"])),
            n0(f(&m["tau_slow_h"])),
            n0(f(&m["lag_1c_min"])),
            n0(f(&m["lag_1c_ci"][0])),
            n0(f(&m["lag_1c_ci"][1])),
            n2(f(&m["heatup_rate_2h"])),
            n1(f(&m["free_float_eq_at_0c"])),
            n3(f(&m["k_out_3ms"])),
            bp.iter().map(|b| fmtbp(f(&b[1]))).collect::<Vec<_>>().join("/"),
            bp.get(1).map(|b| fmtbp(f(&b[3]))).unwrap_or_default(),
            dsel.join("/"),
            n0(f(&r["ua_out_w_per_k"])),
            r["rank_loss"]
        )?;
    }
    writeln!(
        w,
        "\n\\* UA는 루프 방열량 가정({} W/m² × 가정 면적)에 비례하는 조건부 추정치입니다. 실측 heat-up(루프 30분 이상 연속 개방 구간의 0.1 °C 센서 기울기):",
        cfg.assumptions.loop_w_per_m2
    )?;
    for r in arr(&cap["rooms"]) {
        write!(
            w,
            " {} n={} 중앙값 {} °C/h (최대 {});",
            r["room"].as_str().unwrap_or(""),
            r["n_heating_runs"],
            n2(f(&r["empirical_rate"]["median"])),
            n2(f(&r["max_rate_c_per_h"]))
        )?;
    }
    writeln!(w)?;
    if let Some(p) = figs.get("capacity") {
        writeln!(w, "\n![용량]({p})")?;
    }
    if let Some(p) = figs.get("heatup") {
        writeln!(w, "\n![승온]({p})")?;
    }
    let c = &cap["cooling"];
    writeln!(w, "\n**냉방 용량(5–9월 장기 통계, 분석 전용)** — {}\n", c["note"].as_str().unwrap_or(""))?;
    writeln!(w, "| 방 | 가동 시간(h) | 풀다운 시작 수 | 1 h 변화 °C [p20–p80] | 3 h 변화 °C | 외기 의존 기울기 (°C/°C) [CI], R² |\n|---|---|---|---|---|---|")?;
    for r in arr(&c["rooms"]) {
        let reg = &r["pulldown_vs_tout"];
        writeln!(
            w,
            "| {} | {} | {} | {} [{}, {}] | {} | {} [{}, {}], {} |",
            ko(cfg, r["room"].as_str().unwrap_or("")),
            r["active_hours"],
            r["n_pulldowns"],
            n2(f(&r["pulldown_1h"]["median"])),
            n2(f(&r["pulldown_1h"]["p20"])),
            n2(f(&r["pulldown_1h"]["p80"])),
            n2(f(&r["pulldown_3h"]["median"])),
            n3(f(&reg["beta"][1])),
            n3(f(&reg["ci95"][1][0])),
            n3(f(&reg["ci95"][1][1])),
            n2(f(&reg["r2"]))
        )?;
    }
    let er = &c["energy_vs_load"];
    let unit_bias = f(&c["unit_bias_running"]["median"]);
    writeln!(
        w,
        "\n시간당 전력량(실외기 적산계, Wh) = {} + {}·Σ(외기−실내) + {}·가동대수 (R² {}, n={}); 1 °C 풀다운당 {} Wh(중앙값). 실외기 공기센서 편향(ERA5 대비): 가동 시 +{} °C, 정지 시 +{} °C{}.",
        n1(f(&er["beta"][0])),
        n2(f(&er["beta"][1])),
        n1(f(&er["beta"][2])),
        n2(f(&er["r2"])),
        er["n"],
        n0(f(&c["wh_per_c_pulled"]["median"])),
        n1(unit_bias),
        n1(f(&c["unit_bias_idle"]["median"])),
        if unit_bias > 1.0 { " — **냉방 시 외부온도로 쓰면 안 됨**" } else { "" }
    )?;
    Ok(())
}

fn comfort_section(w: &mut String, cfg: &Config, sim: &Value) -> Result<()> {
    writeln!(w, "\n## 5. 쾌적 기준\n")?;
    writeln!(w, "ISO 7730/ASHRAE 55 PMV(직접 구현, 상대습도 40 %, 기류 0.1 m/s)로 계산한 **재실 높이 공기온도**(°C):\n")?;
    writeln!(w, "| 조건 | 중립(PMV 0) | PMV −0.5 | PMV +0.5 |\n|---|---|---|---|")?;
    for e in arr(&sim["evidence"]) {
        writeln!(w, "| {} | {} | {} | {} |", e["case"].as_str().unwrap_or(""), n1(f(&e["neutral_air"])), n1(f(&e["lo_air"])), n1(f(&e["hi_air"])))?;
    }
    writeln!(
        w,
        "\n- 온돌은 바닥 복사로 평균복사온도가 올라가 같은 쾌적에서 공기온도를 ~1 °C 낮출 수 있음(위 표 1행 vs 3행). WHO(2018) 겨울 최저 18 °C. 수면: 침구 사용 시 침실 공기 16–19 °C에서 수면질 양호(Okamoto-Mizuno & Mizuno 2012), 온돌 수면자는 상단 선호 — 수면 대역은 이 범위를 기준으로 방별로 정합니다(아래 표). 기상 전 예열로 기상 시 활동 대역 하단에 도달."
    )?;
    writeln!(
        w,
        "- 보일러 온도계와 0.1 °C 센서는 설치 위치가 달라 읽는 값이 다릅니다(1장 표). 아래 대역은 `comfort_profile.json`(있으면, 온도계 눈금) 또는 기본값이며, 수동 설정은 '선호 신호'로만 ±1 °C 반영.\n"
    )?;
    writeln!(w, "| 방 | 활동 목표 | 활동 대역 | 비활동 | 깊은수면 | 수면 대역 | 출처 |\n|---|---|---|---|---|---|---|")?;
    for c in arr(&sim["comfort"]) {
        writeln!(
            w,
            "| {} | {} | {}–{} | {} | {} | {} | {} |",
            ko(cfg, c["room"].as_str().unwrap_or("")),
            n0(f(&c["awake"])),
            n0(f(&c["band"][0])),
            n0(f(&c["band"][1])),
            n0(f(&c["idle"])),
            n0(f(&c["deep"])),
            if c["sleep_band"].is_null() { "–".into() } else { format!("{}–{}", n0(f(&c["sleep_band"][0])), n0(f(&c["sleep_band"][1]))) },
            c["source"].as_str().unwrap_or("")
        )?;
    }
    Ok(())
}

fn simulation_section(w: &mut String, cfg: &Config, sim: &Value, opt: &Value, figs: &std::collections::HashMap<String, String>) -> Result<()> {
    writeln!(w, "\n## 6. 폐루프 시뮬레이션\n")?;
    writeln!(
        w,
        "1분 스텝: 적합된 방별 모형 + 공유 보일러 + 월패드 온도조절 규칙(3장, 정수 온도계, AR(1) 센서잡음) + RS485 감사 + 가족(재실·활동·수면) 시나리오 + 정책. **정책은 애드온이 실행하는 `ha_thermal_core::policy` 코드 그대로**입니다: 1 °C 스텝, 방당 30분 1회, 방 사이 15 s(+검증 20 s), 01:30–05:00 명령 금지, 수동조작 감지·유지(블록 경계까지, 최대 hold_hours, 수동 외출 6 h), 선호 점수(±1, 03:00 감쇠), 활동 기반 수면 감지(창·재실·조용 10/5분) + 단계(early/deep/prewake), 예열 리드(L + 외기<2 °C면 +15분), 한파/강풍 보정, 집 전체 비움 15분 → 외출 프리셋(방별 1회, 15 s), 귀가 → 기록된 방만 해제, 난방 시즌·외기≥18 °C 상향 금지, 게으른 규칙(온도계 ≤ max(설정,새값)+1일 때만), 재실 신뢰 게이트. 취침/기상 시각은 매일 밤 활동으로 감지해 최근 N회(평일/주말 분리)의 분위수로 학습하고 방별 사전값과 가중 평균.\n"
    )?;
    writeln!(
        w,
        "**'눈치챌 만한 불편' 정의(최적화의 하드 제약)**: ① 깨어 있는 사람이 쓰는 방이 활동대역 하한−1 °C 미만 20분 초과, ② 귀가 후 그 사람의 방/거실이 30분 내 대역 하한 미도달, ③ 기상 15분 후까지 대역 하한−0.5 °C 미도달, ④ 잠든 방이 수면대역 상한+0.5 °C를 30분 넘게 초과하고 그 직전 60분 안에 잠든 상태에서 보일러 루프가 열린 경우(난방이 만든 더위; 실제 기상 전 60분 예열 제외, 이웃 열로 원래 따뜻한 방은 제외), ⑤ 재실 중 2시간에 설정 변경 3회 이상(눈에 보이는 출렁임), ⑥ 한 밤에 자는 방으로 3회 이상 명령. 그 밖에 시뮬레이션 가족은 ①이 20분 지속되면 직접 2 °C 올림(반응 횟수 집계).\n"
    )?;
    writeln!(w, "**결정론적 시나리오 결과**\n")?;
    writeln!(
        w,
        "| 정책 | 시나리오 | 루프 h | 보일러 h | kWh* | 가스 m³* | 명령/일 | 30분 최대 | 방간 최소 s | 불편 계 | 유형별 | 깨어있는 추위 °C·h | 기상 후 쾌적 p95 분 | 가족 반응 | 따뜻할 때 상향 |"
    )?;
    writeln!(w, "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|")?;
    for r in arr(&sim["nominal"]) {
        let loop_h: f64 = arr(&r["rooms"]).iter().map(|m| f(&m["loop_on_h"])).sum();
        writeln!(
            w,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | **{}** | {} | {} | {} | {} | {} |",
            r["policy"].as_str().unwrap_or(""),
            r["scenario"].as_str().unwrap_or(""),
            n1(loop_h),
            n1(f(&r["boiler_on_h"])),
            n0(f(&r["kwh"])),
            n1(f(&r["gas_m3"])),
            n1(f(&r["commands_per_day"])),
            r["max_cmds_room_30min"],
            n0(f(&r["min_gap_between_rooms_s"])),
            r["violations"],
            arr(&r["violations_by_type"])
                .iter()
                .filter(|t| t[1].as_u64().unwrap_or(0) > 0)
                .map(|t| format!("{} {}", t[0].as_str().unwrap_or(""), t[1]))
                .collect::<Vec<_>>()
                .join(", "),
            n1(f(&r["cold_awake_dh"])),
            n0(f(&r["ttc_wake_p95"])),
            r["reactions"],
            r["raises_when_warm"]
        )?;
    }
    writeln!(
        w,
        "\n\\* kWh·가스는 루프 방열 {} W/m² × 가정 면적, 효율 {}, {} kWh/m³ 가정의 지표치(상대 비교용).\n",
        cfg.assumptions.loop_w_per_m2, cfg.assumptions.boiler_eff, cfg.assumptions.gas_kwh_per_m3
    )?;
    writeln!(
        w,
        "**Monte-Carlo 강건성 (p95)** — 늦은 취침(15 %, +60–120분), 이른 기상(10 %, −60분), 주말 늦잠(50 %, +90분), 활동 없이 깨어 있음(오감지 '수면', 15 %), 불 켜고 잠듦(놓친 수면, 10 %), 귀가시각 ±30분, 재실센서 단절(하루 20 %), 온도계 단절, 명령 실패 2 %, 모델 파라미터 사후 추출.\n"
    )?;
    writeln!(
        w,
        "| 정책 | 집합 | n | 불편 평균 | 불편 p95 | 불편/주 p95 | 유형별 p95 | 추위 °C·h p95 | kWh/일 평균 (p95) | 명령/일 p95 | 기상 후 쾌적 p95 분 | 가족 반응 p95 |"
    )?;
    writeln!(w, "|---|---|---|---|---|---|---|---|---|---|---|---|")?;
    for m in arr(&sim["mc"]).iter().chain(arr(&sim["variants"]).iter()) {
        writeln!(
            w,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} ({}) | {} | {} | {} |",
            m["policy"].as_str().unwrap_or(""),
            m["scenario_set"].as_str().unwrap_or("").split(' ').next().unwrap_or(""),
            m["n"],
            n2(f(&m["violations_mean"])),
            n1(f(&m["violations_p95"])),
            n2(f(&m["violations_per_week_p95"])),
            arr(&m["by_type_p95"])
                .iter()
                .filter(|t| f(&t[1]) > 0.0)
                .map(|t| format!("{} {}", t[0].as_str().unwrap_or(""), n1(f(&t[1]))))
                .collect::<Vec<_>>()
                .join(", "),
            n1(f(&m["cold_awake_dh_p95"])),
            n1(f(&m["kwh_mean"])),
            n1(f(&m["kwh_p95"])),
            n1(f(&m["cmds_per_day_p95"])),
            n0(f(&m["ttc_wake_p95"])),
            n1(f(&m["reactions_p95"]))
        )?;
    }
    writeln!(w, "\n**시뮬레이터 검증(실측 설정 재생 vs 실제 보일러 온도계)**: ")?;
    for v in arr(&sim["validation"]) {
        write!(w, "{} RMSE {} °C(편향 {}), 루프시간 차 {} h; ", v[0].as_str().unwrap_or(""), n2(f(&v[1])), n2(f(&v[2])), n1(f(&v[3])))?;
    }
    writeln!(w, "\n")?;
    if !opt.is_null() {
        writeln!(
            w,
            "**수면시각 학습 격자** (8주 합성 가구 × {}개, 학습 지연·일간 변동·오감지 포함; 상위 8개와 기존 기본안):\n",
            arr(&opt["learning_grid"]).first().map(|g| g["summary"]["n"].clone()).unwrap_or(Value::Null)
        )?;
        writeln!(w, "| 후보 | 불편/주 p95 | 불편 평균 | 기상 후 쾌적 p95 분 | kWh/일 |\n|---|---|---|---|---|")?;
        let mut g = arr(&opt["learning_grid"]);
        g.sort_by(|a, b| {
            let ka = (f(&a["summary"]["violations_per_week_p95"]), f(&a["summary"]["violations_mean"]), f(&a["summary"]["kwh_mean"]));
            let kb = (f(&b["summary"]["violations_per_week_p95"]), f(&b["summary"]["violations_mean"]), f(&b["summary"]["kwh_mean"]));
            ka.partial_cmp(&kb).unwrap_or(std::cmp::Ordering::Equal)
        });
        let owner = g.iter().find(|c| c["label"].as_str() == Some("Activity N=14 wake_q=0.5 prior_w=0.3")).cloned();
        for c in g.iter().take(8).chain(owner.iter()) {
            writeln!(
                w,
                "| {} | {} | {} | {} | {} |",
                c["label"].as_str().unwrap_or(""),
                n2(f(&c["summary"]["violations_per_week_p95"])),
                n2(f(&c["summary"]["violations_mean"])),
                n0(f(&c["summary"]["ttc_wake_p95"])),
                n1(f(&c["summary"]["kwh_mean"]))
            )?;
        }
    }
    writeln!(w, "\n**발견 사항(규칙 검토)**")?;
    for s in arr(&sim["findings"]) {
        writeln!(w, "- {}", s.as_str().unwrap_or(""))?;
    }
    let mut keys: Vec<&String> = figs.keys().filter(|k| k.starts_with("sim_") || k.starts_with("trace_")).collect();
    keys.sort();
    for k in keys {
        writeln!(w, "\n![{k}]({})", figs[k])?;
    }
    Ok(())
}

fn optimisation_section(w: &mut String, cfg: &Config, opt: &Value, genj: &Value) -> Result<()> {
    writeln!(w, "\n## 7. 최적화된 파라미터 (→ `out/optimized_params.json`)\n")?;
    if opt.is_null() {
        writeln!(w, "(아직 `ha-thermal optimize`를 실행하지 않음)")?;
        return Ok(());
    }
    writeln!(
        w,
        "절차: 원칙적 시작점(기존 규칙 + 비활동 셋백 없음 + 수면 셋백 1 °C + 30분 목표 유지 + 외기 5 °C 이상에서만 외출) → CMA-ES(연속 완화, 설정 단위로 반올림) → 이산 국소탐색(1 °C·15분·0.5 h 격자, 모든 단일 변경을 병렬 평가) → 수면시각 학습 격자(8주 합성 가구) → 국소탐색 재실행. 평가 집합은 결정론적 4개 시나리오(실측, −10 °C, −15 °C+강풍, +14 °C) + Monte-Carlo 10개(공통 난수). 목적함수 = 1000×(하드 제약 위반: 결정론 시나리오의 불편 이벤트 수 + max(0, MC 주당 p95 − 1)) + kWh/일 + 3×(추위·수면 °C·h/일) + 0.3×명령/일. 평가 {}회, 시작 {} → 최종 {} (feasible = {}).\n",
        opt["evals"],
        n2(f(&opt["objective_start"])),
        n2(f(&opt["objective_best"])),
        opt["feasible"]
    )?;
    writeln!(w, "| 방 | A 활동 | I 비활동 | D 깊은수면 | L 리드(분/+1 °C) | sleep | EARLY_H |\n|---|---|---|---|---|---|---|")?;
    let p = &genj["P"];
    for rc in &cfg.rooms {
        let r = &p[&rc.id];
        writeln!(w, "| {} | {} | {} | {} | {} | {} | {} |", ko(cfg, &rc.id), r["A"], r["I"], r["D"], r["L"], r["sleep"], genj["EARLY_H"][&rc.id])?;
    }
    writeln!(w, "\ninput_number 초기값: {}\n", genj["input_number"])?;
    writeln!(w, "예열 리드: {}\n", genj["lead_min_formula"])?;
    writeln!(w, "수면시각 학습: {}\n", genj["sleep_learning"])?;
    writeln!(w, "규칙 변경: {}\n", genj["rule_changes"])?;
    let setback = |a: &str, b: &str| -> String {
        cfg.rooms
            .iter()
            .filter_map(|rc| {
                let r = &p[&rc.id];
                let d = f(&r[a]) - f(&r[b]);
                d.is_finite().then(|| format!("{} {}", rc.name_ko, n0(d)))
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    writeln!(
        w,
        "읽는 법: 비활동 셋백 A−I = {} °C, 수면 셋백 A−D = {} °C. 셋백이 클수록 절감은 늘지만 명령과 '데워지길 기다리는' 시간도 늘어납니다(6장 변형 표). 외출 프리셋의 외기 임계와 한파 보정 임계는 위 초기값에 있습니다.\n",
        setback("A", "I"),
        setback("A", "D")
    )?;
    Ok(())
}

fn tail_sections(w: &mut String, cfg: &Config, ex: &Value, ev: &Value, sim: &Value) -> Result<()> {
    writeln!(w, "\n## 8. 가족이 눈치채지 못하는 이유\n")?;
    let pol = if sim_find(sim, "HA tuned", "history").is_some() { "HA tuned" } else { "HA v1 + learned" };
    writeln!(
        w,
        "| 시나리오 | 불편 이벤트 | 명령/일 | 방당 30분 최대 명령 | 방 사이 최소 간격 s | 01:30–05:00 명령 | 자는 방 명령 | 가족이 직접 올린 횟수 | 기상 후 쾌적 p95 분 |\n|---|---|---|---|---|---|---|---|---|"
    )?;
    for r in arr(&sim["nominal"]).iter().filter(|r| r["policy"].as_str().unwrap_or("").starts_with(pol)) {
        let rooms = arr(&r["rooms"]);
        let quiet: u64 = rooms.iter().map(|m| m["commands_quiet_hours"].as_u64().unwrap_or(0)).sum();
        let asleep: u64 = rooms.iter().map(|m| m["commands_asleep"].as_u64().unwrap_or(0)).sum();
        writeln!(
            w,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            r["scenario"].as_str().unwrap_or(""),
            r["violations"],
            n1(f(&r["commands_per_day"])),
            r["max_cmds_room_30min"],
            n0(f(&r["min_gap_between_rooms_s"])),
            quiet,
            asleep,
            r["reactions"],
            n0(f(&r["ttc_wake_p95"]))
        )?;
    }
    if let Some(m) = mc_find(sim, "ha_tuned").or(mc_find(sim, "ha_learned")) {
        writeln!(
            w,
            "\nMonte-Carlo {}회 p95: 불편 {}건/주, 가족 반응 {}회, 명령 {}/일.\n",
            m["n"],
            n2(f(&m["violations_per_week_p95"])),
            n1(f(&m["reactions_p95"])),
            n1(f(&m["cmds_per_day_p95"]))
        )?;
    }
    let tuned: Vec<Value> = arr(&sim["nominal"]).into_iter().filter(|r| r["policy"].as_str().unwrap_or("").starts_with(pol)).collect();
    let quiet: u64 = tuned.iter().flat_map(|r| arr(&r["rooms"])).map(|m| m["commands_quiet_hours"].as_u64().unwrap_or(0)).sum();
    let max30 = tuned.iter().map(|r| r["max_cmds_room_30min"].as_u64().unwrap_or(0)).max().unwrap_or(0);
    let gap = tuned.iter().map(|r| f(&r["min_gap_between_rooms_s"])).filter(|x| x.is_finite()).fold(f64::INFINITY, f64::min);
    let cold: u64 = tuned
        .iter()
        .flat_map(|r| arr(&r["violations_by_type"]))
        .filter(|t| t[0] == "cold_awake" || t[0] == "slow_wake")
        .map(|t| t[1].as_u64().unwrap_or(0))
        .sum();
    let react: u64 = tuned.iter().map(|r| r["reactions"].as_u64().unwrap_or(0)).sum();
    let resid: Vec<String> = tuned
        .iter()
        .filter(|r| r["violations"].as_u64().unwrap_or(0) > 0)
        .map(|r| {
            format!(
                "{}: {}",
                r["scenario"].as_str().unwrap_or(""),
                arr(&r["violations_by_type"])
                    .iter()
                    .filter(|t| t[1].as_u64().unwrap_or(0) > 0)
                    .map(|t| format!("{} {}", t[0].as_str().unwrap_or(""), t[1]))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
        .collect();
    let history_events =
        tuned.iter().find(|r| r["scenario"].as_str().unwrap_or("").starts_with("history")).map(|r| r["violations"].clone()).unwrap_or(Value::Null);
    writeln!(w, "\n근거(위 표, 최적화안):")?;
    writeln!(
        w,
        "1. **체감 변화가 작다** — 1 °C 단위로, 방마다 30분에 한 번까지만 바꿉니다. 실측 {}일 재생에서 눈치챌 만한 이벤트 {}건.",
        n1(record_days(ex)),
        history_events
    )?;
    writeln!(
        w,
        "2. **추위로 불편한 순간** — 모든 결정론 시나리오(−15 °C+강풍 포함)에서 '깨어 있는 방이 너무 추움'·'기상 시 미달' 이벤트 합계 {cold}건, 시뮬레이션 가족이 직접 온도를 올린 횟수 {react}회. 귀가·기상 때 '데워지길 기다리는' 시간은 용량(4장)과 셋백 크기(7장)가 정합니다."
    )?;
    writeln!(w, "3. **버스·명령이 조용하다** — 1 °C 단위, 방당 30분 최대 {max30}회, 방 사이 최소 {} s, 01:30–05:00 명령 {quiet}건.", n0(gap))?;
    writeln!(
        w,
        "4. **사람이 이긴다** — 수동 변경은 즉시 존중(유지 {}시간 또는 다음 시간대 경계까지), 그 뒤 1 °C씩 복귀. 신호가 불확실하면(재실센서 unavailable, 신뢰할 수 없는 재실 신호) 아무것도 하지 않습니다.",
        opt_hold(cfg)
    )?;
    writeln!(
        w,
        "5. **잔여 위험(정직하게)** — 남은 불편 이벤트: {}.{}",
        if resid.is_empty() { "없음".to_string() } else { resid.join("; ") },
        if resid.is_empty() {
            ""
        } else {
            " 수면 셋백을 줄이면 명령과 수면 중 가열 이벤트는 줄지만 문헌상 수면 쾌적(16–19 °C)에서 멀어지는 trade-off입니다."
        }
    )?;
    writeln!(w, "\n## 9. 한계 (정직하게)\n")?;
    writeln!(
        w,
        "- 설정온도·온도계 기록은 **{}일**이고, 보일러 루프가 열린 시간은 방별 {}입니다. 난방 이득(h)과 바닥 결합은 가열 구간에서만 식별되므로 열린 시간이 짧을수록 일부 방향은 사전분포가 지배합니다(3장 CI 참조). 기록보다 추운 날의 거동은 외삽입니다.",
        n1(record_days(ex)),
        room_pct_range(ex, "frac_call_for_heat")
    )?;
    writeln!(
        w,
        "- 루프 개폐 이력이 없으면 규칙으로 에뮬레이션합니다(RS485 감청 {} h). RS485 게이트웨이가 `hvac_action`을 Home Assistant로 내보내면 다음 재학습부터 직접 관측됩니다.",
        n1(f(&ev["sniff"]["hours"]))
    )?;
    let coarse = rooms_without_fine(cfg);
    writeln!(
        w,
        "- 보일러 온도계는 1 °C 정수이고, 0.1 °C 센서는 위치가 달라 오프셋이 시간에 따라 흔들립니다(OU 과정으로 모형화).{}",
        if coarse.is_empty() { String::new() } else { format!(" 0.1 °C 센서가 없는 방: {}.", coarse.join(", ")) }
    )?;
    let o = &ex["outdoor"];
    writeln!(
        w,
        "- 외기는 관측소가 아닌 모델값(Met.no, ERA5)입니다(두 값의 RMSE {} °C). 에어컨 실외기 공기센서는 정지 중에도 +{} °C 높게 읽어 결측 보간에만 썼습니다.",
        n2(f(&o["metno_minus_om_rmse"])),
        n1(f(&o["unit"]["median_bias_idle"]))
    )?;
    writeln!(
        w,
        "- 수면·재실의 '정답'은 활동 신호로 사후 재구성한 것이며, 휴대폰이 보고하지 않는 사람과 아침 활동 신호가 약한 방은 분석이 어렵습니다. 쾌적 대역은 문헌과 설정값이며 개인차가 있습니다."
    )?;
    writeln!(w, "- kWh/가스는 루프 방열 가정에 의한 지표치입니다. 냉방은 시간평균 통계만 있어 정밀도가 낮습니다.")?;
    writeln!(w, "\n## 10. 다시 학습하기 (`ha-thermal relearn`)\n")?;
    writeln!(
        w,
        "애드온은 매월 스스로 재학습합니다. 아래는 같은 과정을 작업용 컴퓨터에서 재현하는 절차입니다(경로와 접속 정보는 각 집의 비공개 메모에 둡니다).\n"
    )?;
    writeln!(
        w,
        "1. Home Assistant 호스트에서 읽기 전용 스냅샷을 만들고(VACUUM INTO는 원본을 바꾸지 않음) 작업용 컴퓨터로 복사:\n```sh\nD=$(date +%Y%m%d)\nssh <ha-host> \"sqlite3 -readonly /config/home-assistant_v2.db \\\"VACUUM INTO '/share/ha_snapshot_$D.db'\\\"\"\nscp <ha-host>:/share/ha_snapshot_$D.db <data-dir>/\nssh <ha-host> \"rm /share/ha_snapshot_$D.db\"\nsqlite3 -readonly <data-dir>/ha_snapshot_$D.db 'PRAGMA integrity_check'\n```"
    )?;
    writeln!(
        w,
        "2. (선택) 외기 재분석 갱신(설정의 `lat`/`lon`, 도시 단위): `curl -s 'https://archive-api.open-meteo.com/v1/archive?latitude={:.1}&longitude={:.1}&start_date=…&end_date=…&hourly=temperature_2m,relative_humidity_2m,dew_point_2m,wind_speed_10m,wind_direction_10m,cloud_cover,shortwave_radiation,direct_radiation,diffuse_radiation,surface_pressure&timeformat=unixtime&timezone=GMT' -o {}`",
        cfg.lat,
        cfg.lon,
        cfg.openmeteo_path.display()
    )?;
    writeln!(
        w,
        "3. `ha-thermal --config <config> --db <data-dir>/ha_snapshot_$D.db relearn` → `{}`를 검토한 뒤 애드온 설정 폴더의 `params.json`으로 복사(DEPLOY.md).",
        cfg.out_dir.join("optimized_params.json").display()
    )?;
    let _ = time::fmt_kst(0);
    Ok(())
}

// ---------------------------------------------------------------------------
// figures
// ---------------------------------------------------------------------------

fn figures(cfg: &Config, ev: &Value, fit: &Value, cap: &Value, sim: &Value) -> Result<std::collections::HashMap<String, String>> {
    let mut out = std::collections::HashMap::new();
    let ds = match extract::load(cfg) {
        Ok(d) => d,
        Err(_) => return Ok(out),
    };
    let g = ds.grid;
    let tx: Vec<f64> = (0..g.n).step_by(5).map(|i| g.t(i) as f64).collect();
    let pick = |v: &[f64]| -> Vec<f64> { (0..g.n).step_by(5).map(|i| v[i]).collect() };
    // outdoor sources
    let mut c = Chart::new("외기 온도: 재구성(융합) vs Met.no vs ERA5 vs 실외기 센서", "날짜 (KST)", "°C");
    c.x_is_time_kst = true;
    c.add("융합 T_out", tx.clone(), pick(&ds.out.t_out), Kind::Line);
    c.add("Met.no", tx.clone(), pick(&ds.out.t_metno), Kind::Line);
    c.add("ERA5", tx.clone(), pick(&ds.out.t_om), Kind::Line);
    c.add("실외기 센서(편향)", tx.clone(), pick(&ds.out.t_unit), Kind::Line);
    out.insert("outdoor".into(), save_svg(cfg, "outdoor.svg", &c)?);
    // events histograms
    let evs = arr(&ev["events"]);
    let t2: Vec<f64> = evs.iter().filter(|e| e["kind"] == "heat_call" && e["t2_censored"] == false).map(|e| f(&e["t2_min"])).collect();
    let t3: Vec<f64> = evs.iter().filter(|e| e["kind"] == "heat_call" && e["t3_censored"] == false).map(|e| f(&e["t3_min"])).collect();
    let t1: Vec<f64> = evs.iter().filter(|e| e["kind"] == "heat_call" && e["t1_censored"] == false).map(|e| f(&e["t1_min"])).collect();
    let mut c = Chart::new("응답시간 분포 (설정 상향 이벤트)", "분", "이벤트 수");
    let (x1, y1) = histogram(&t1, 0.0, 180.0, 12);
    let (_, y2) = histogram(&t2, 0.0, 180.0, 12);
    let (_, y3) = histogram(&t3, 0.0, 180.0, 12);
    c.add("t1 승온 시작", x1.clone(), y1, Kind::Bars);
    c.add("t2 첫 +1 °C", x1.clone(), y2, Kind::Bars);
    c.add("t3 목표 도달", x1, y3, Kind::Bars);
    out.insert("events".into(), save_svg(cfg, "response_times.svg", &c)?);
    // fitted vs observed: one-step predictions over the last 4 days per room
    if let Ok(models) = ha_thermal_sim::scenarios::load_models(cfg) {
        let fds = ha_thermal_sim::fit::prepare(&ds, cfg, models.rule);
        for (d, m) in fds.iter().zip(&models.models) {
            let mut cache = DiscCache::new(d.dt_h, true);
            let o = kalman::filter(&m.params, d, &mut cache, None, true);
            let n = d.steps.len();
            let s0 = n.saturating_sub(4 * 288);
            let xs: Vec<f64> = d.t[s0..n].iter().map(|t| *t as f64).collect();
            let mut c =
                Chart::new(&format!("{}: 관측 vs 모형 (필터 상태와 6시간 전 개루프 예측, 마지막 4일)", ko(cfg, &d.room)), "날짜 (KST)", "°C (온도계 눈금)");
            c.x_is_time_kst = true;
            c.add("보일러 온도계(정수)", xs.clone(), d.steps[s0..n].iter().map(|s| s.y_h).collect(), Kind::Step);
            if d.ch.fine {
                c.add("0.1 °C 센서 − 추정 오프셋", xs.clone(), (s0..n).map(|k| d.steps[k].y_fine - o.x[k][2]).collect(), Kind::Line);
            }
            c.add("모형 Ta (필터)", xs.clone(), o.x[s0..n].iter().map(|x| x[0]).collect(), Kind::Line);
            let pred6: Vec<f64> = (s0..n)
                .map(|k| {
                    if k < 72 {
                        return f64::NAN;
                    }
                    kalman::predict_ahead(&m.params, d, &mut cache, o.x[k - 72], k - 72, 72).map(|x| x[0]).unwrap_or(f64::NAN)
                })
                .collect();
            c.add("6시간 전 개루프 예측", xs.clone(), pred6, Kind::Line);
            c.add("모형 바닥 Tf", xs.clone(), o.x[s0..n].iter().map(|x| x[1]).collect(), Kind::Line);
            c.add("루프 개방(에뮬)×2+15", xs.clone(), d.steps[s0..n].iter().map(|s| 15.0 + 2.0 * s.inp.u).collect(), Kind::Step);
            out.insert(format!("fit_{}", d.room), save_svg(cfg, &format!("fit_{}.svg", d.room), &c)?);
            // open-loop 6 h prediction check
            let _ = m.params.get(P::H);
        }
    }
    // capacity: duty vs outdoor (model)
    let mut c = Chart::new("21 °C 유지에 필요한 정상상태 루프 듀티 (모형)", "외기 °C", "듀티 (0–1)");
    for r in arr(&cap["rooms"]) {
        let d = arr(&r["model"]["duty_21"]);
        c.add(r["room"].as_str().unwrap_or(""), d.iter().map(|x| f(&x[0])).collect(), d.iter().map(|x| f(&x[1])).collect(), Kind::Line);
    }
    out.insert("capacity".into(), save_svg(cfg, "duty_vs_outdoor.svg", &c)?);
    let hs = arr(&cap["heatup_samples"]);
    let mut c = Chart::new("실측 승온속도 vs 실내−외기 차 (루프 ≥30분 연속)", "Tin − Tout (°C)", "°C/h");
    for rc in &cfg.rooms {
        let s: Vec<&Value> = hs.iter().filter(|h| h["room"].as_str() == Some(&rc.id)).collect();
        if !s.is_empty() {
            c.add(&rc.id, s.iter().map(|h| f(&h["dt_in_out"])).collect(), s.iter().map(|h| f(&h["rate_c_per_h"])).collect(), Kind::Points);
        }
    }
    out.insert("heatup".into(), save_svg(cfg, "heatup_vs_dt.svg", &c)?);
    // policy comparison bars (history + cold)
    let nom = arr(&sim["nominal"]);
    if !nom.is_empty() {
        let pols: Vec<String> = {
            let mut v: Vec<String> = nom.iter().map(|r| r["policy"].as_str().unwrap_or("").to_string()).collect();
            v.dedup();
            v
        };
        let scens = ["history", "cold snap", "severe", "warm"];
        let mut c = Chart::new("정책 비교: 보일러 가동 시간 (h, 시나리오별)", "시나리오", "h");
        c.xticks_labels = Some(scens.iter().enumerate().map(|(i, s)| (i as f64, s.to_string())).collect());
        c.xlim = Some((-0.5, scens.len() as f64 - 0.5));
        for p in &pols {
            let ys: Vec<f64> = scens
                .iter()
                .map(|s| {
                    nom.iter()
                        .find(|r| r["policy"].as_str() == Some(p) && r["scenario"].as_str().unwrap_or("").starts_with(s))
                        .map(|r| f(&r["boiler_on_h"]))
                        .unwrap_or(f64::NAN)
                })
                .collect();
            c.add(p, (0..scens.len()).map(|i| i as f64).collect(), ys, Kind::Bars);
        }
        c.h = 400.0;
        out.insert("sim_bars".into(), save_svg(cfg, "policy_boiler_hours.svg", &c)?);
    }
    for (name, title, key) in [
        ("ha_history", "HA 컨트롤러(학습형) — 실측 10일 재실·날씨", "trace_hist"),
        ("ha_cold", "HA 컨트롤러 — 한파 시나리오(평균 −10 °C, +5 m/s)", "trace_cold"),
    ] {
        let p = cfg.out_dir.join(format!("trace_{name}.json"));
        if let Ok(s) = std::fs::read_to_string(&p)
            && let Ok(tr) = serde_json::from_str::<ha_thermal_sim::sim::Trace>(&s)
        {
            for (ri, rc) in cfg.rooms.iter().enumerate() {
                if rc.sleeper.is_none() {
                    continue;
                }
                let n = tr.ta[ri].len();
                let xs: Vec<f64> = (0..n).step_by(5).map(|m| (g.t0 + m as i64 * 60) as f64).collect();
                let mut c = Chart::new(&format!("{title}: {}", ko(cfg, &rc.id)), "날짜 (KST)", "°C");
                c.x_is_time_kst = true;
                c.add("실내 Ta", xs.clone(), (0..n).step_by(5).map(|m| tr.ta[ri][m] as f64).collect(), Kind::Line);
                c.add("설정온도", xs.clone(), (0..n).step_by(5).map(|m| if tr.sp[ri][m] > 0.0 { tr.sp[ri][m] as f64 } else { f64::NAN }).collect(), Kind::Step);
                c.add("루프 개방×2+14", xs.clone(), (0..n).step_by(5).map(|m| 14.0 + 2.0 * tr.u[ri][m] as f64).collect(), Kind::Step);
                c.ylim = Some((9.0, 26.0));
                out.insert(format!("{key}_{}", rc.id), save_svg(cfg, &format!("{key}_{}.svg", rc.id), &c)?);
            }
        }
    }
    let _ = fit;
    Ok(out)
}
