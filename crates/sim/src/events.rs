//! `events`: event-based empirical analysis of setpoint changes and heating cycles.
//!
//! Definitions (heat-call event = setpoint raised above the current reading):
//!  * t1 = minutes from the change to the onset of the air-temperature rise, found by a hinge
//!    (broken-stick) least-squares fit on the 0.1 C sensor; the loop itself opens within one
//!    bus poll (~6 s), so t1 is the thermal dead time.
//!  * t2 = minutes to the first +1 C step of the thermostat reading that persists >= 5 min.
//!  * t3 = minutes until the reading reaches the new setpoint (persisting >= 5 min);
//!    right-censored at the next setpoint change or after 8 h.
//!  * overshoot = max persistent reading above the setpoint within 4 h after t3 (C), and the
//!    0.1 C sensor rise after t3.
//!
//! Setback events (setpoint lowered below the reading) get the mirrored t2/t3.
//! Censored durations are summarised with Kaplan-Meier; regressions use uncensored events.

use crate::config::Config;
use crate::extract::{Dataset, MODE_AWAY, MODE_HEAT, MODE_OFF};
use crate::stats::{self, KmSummary, OlsResult, Summary};
use crate::thermostat::{self, Rule};
use crate::time;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub room: String,
    pub ts: i64,
    pub kst: String,
    pub kind: String,
    pub sp_old: f64,
    pub sp_new: f64,
    pub y0: f64,
    pub gap: f64,
    pub window_min: f64,
    pub t1_min: f64,
    pub t1_censored: bool,
    pub t2_min: f64,
    pub t2_censored: bool,
    pub t3_min: f64,
    pub t3_censored: bool,
    pub overshoot_c: f64,
    pub fine_overshoot_c: f64,
    pub t_out: f64,
    pub wind_ms: f64,
    pub rh_out: f64,
    pub ghi: f64,
    pub hour: f64,
    pub n_other_heating: f64,
    pub manual: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupSummary {
    pub group: String,
    pub n_events: usize,
    pub t1: Summary,
    pub t2: Summary,
    pub t3: Summary,
    pub overshoot: Summary,
    pub t2_km: KmSummary,
    pub t3_km: KmSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CycleStats {
    pub room: String,
    pub n_on: usize,
    pub on_min: Summary,
    pub off_min: Summary,
    pub fine_swing_c: Summary,
    pub duty_holding: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SniffStats {
    pub hours: f64,
    pub transitions: Vec<(String, String, i32, i32, String)>,
    pub on_durations_min: Vec<f64>,
    pub off_durations_min: Vec<f64>,
    pub on_at: Vec<i32>,
    pub off_at: Vec<i32>,
    pub poll_period_s: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventsReport {
    pub rule: Rule,
    pub events: Vec<Event>,
    pub summary: Vec<GroupSummary>,
    pub setback: Vec<GroupSummary>,
    pub regressions: Vec<(String, OlsResult)>,
    pub cycles: Vec<CycleStats>,
    pub sniff: SniffStats,
}

/// First index >= start where `pred` holds for `persist` consecutive samples.
fn first_persistent(v: &[f64], start: usize, end: usize, persist: usize, pred: impl Fn(f64) -> bool) -> Option<usize> {
    let mut run = 0;
    for i in start..end.min(v.len()) {
        if v[i].is_finite() && pred(v[i]) {
            run += 1;
            if run >= persist {
                return Some(i + 1 - persist);
            }
        } else if v[i].is_finite() {
            run = 0;
        }
    }
    None
}

/// Broken-stick fit y = a + b*max(0, t - tau) + c*t on samples (t in minutes). Returns (tau, b in C/h).
pub fn hinge_onset(y: &[f64], max_tau: usize) -> Option<(f64, f64)> {
    let pts: Vec<(f64, f64)> = y.iter().enumerate().filter(|(_, v)| v.is_finite()).map(|(i, v)| (i as f64, *v)).collect();
    if pts.len() < 20 {
        return None;
    }
    let mut best: Option<(f64, f64, f64)> = None;
    for tau in (0..max_tau.min(y.len().saturating_sub(10))).step_by(1) {
        let tf = tau as f64;
        let rows: Vec<Vec<f64>> = pts.iter().map(|(t, _)| vec![1.0, (t - tf).max(0.0)]).collect();
        let ys: Vec<f64> = pts.iter().map(|p| p.1).collect();
        if let Some((beta, _, _, rsd)) = stats::ols_fit(&rows, &ys) {
            let sse = rsd * rsd;
            if best.is_none_or(|b| sse < b.0) {
                best = Some((sse, tf, beta[1] * 60.0));
            }
        }
    }
    best.map(|b| (b.1, b.2))
}

fn mean_range(v: &[f64], a: usize, b: usize) -> f64 {
    stats::mean(&v[a.min(v.len())..b.min(v.len())])
}

pub fn detect_events(ds: &Dataset, _cfg: &Config, rule: Rule) -> Vec<Event> {
    let g = ds.grid;
    let us: Vec<Vec<f64>> = ds.rooms.iter().map(|r| thermostat::emulate(rule, &r.y_heater, &r.sp, &r.mode)).collect();
    let mut out = Vec::new();
    for (ri, r) in ds.rooms.iter().enumerate() {
        let eff = |i: usize| -> f64 {
            match r.mode[i] {
                m if m == MODE_OFF => 0.0,
                m if m == MODE_AWAY => 10.0,
                m if m == MODE_HEAT => r.sp[i],
                _ => f64::NAN,
            }
        };
        // change points
        let mut changes = Vec::new();
        for i in 1..g.n {
            let (a, b) = (eff(i - 1), eff(i));
            if a.is_finite() && b.is_finite() && a != b {
                changes.push(i);
            }
        }
        // coalesce bursts (<= 3 min apart)
        let mut bursts: Vec<(usize, usize)> = Vec::new();
        for &c in &changes {
            if let Some(last) = bursts.last_mut()
                && c - last.1 <= 3
            {
                last.1 = c;
                continue;
            }
            bursts.push((c, c));
        }
        for (bi, &(s, e)) in bursts.iter().enumerate() {
            let sp_old = eff(s - 1);
            let sp_new = eff(e);
            if sp_old == sp_new {
                continue;
            }
            let next = bursts.get(bi + 1).map(|b| b.0).unwrap_or(g.n);
            let horizon = (e + 480).min(next).min(g.n);
            let in_maint = ds.maint[s] > 0.5 || ds.maint[e.min(g.n - 1)] > 0.5;
            let y0 = (0..10).filter_map(|k| s.checked_sub(k)).map(|i| r.y_heater[i]).find(|v| v.is_finite()).unwrap_or(f64::NAN);
            if !y0.is_finite() || sp_new == 0.0 {
                continue;
            }
            let kind = if sp_new > y0 {
                "heat_call"
            } else if sp_new <= 10.0 {
                "away"
            } else if sp_new < y0 {
                "setback"
            } else {
                "neutral"
            };
            let win = (horizon - e) as f64;
            let mut ev = Event {
                room: r.id.clone(),
                ts: g.t(s),
                kst: time::fmt_kst(g.t(s)),
                kind: kind.into(),
                sp_old,
                sp_new,
                y0,
                gap: sp_new - y0,
                window_min: win,
                t1_min: f64::NAN,
                t1_censored: true,
                t2_min: f64::NAN,
                t2_censored: true,
                t3_min: f64::NAN,
                t3_censored: true,
                overshoot_c: f64::NAN,
                fine_overshoot_c: f64::NAN,
                t_out: mean_range(&ds.out.t_out, e, e + 60),
                wind_ms: mean_range(&ds.out.wind_ms, e, e + 60),
                rh_out: mean_range(&ds.out.rh, e, e + 60),
                ghi: mean_range(&ds.out.ghi, e, e + 60),
                hour: time::kst_hour(g.t(s)),
                n_other_heating: (0..ds.rooms.len()).filter(|&o| o != ri).map(|o| mean_range(&us[o], e, e + 60)).sum(),
                manual: !in_maint,
            };
            if in_maint || win < 20.0 {
                ev.manual = false;
            }
            match kind {
                "heat_call" => {
                    if let Some(i2) = first_persistent(&r.y_heater, e, horizon, 5, |v| v >= y0 + 1.0) {
                        ev.t2_min = (i2 - e) as f64;
                        ev.t2_censored = false;
                    } else {
                        ev.t2_min = win;
                    }
                    if let Some(i3) = first_persistent(&r.y_heater, e, horizon, 5, |v| v >= sp_new) {
                        ev.t3_min = (i3 - e) as f64;
                        ev.t3_censored = false;
                        let end = (i3 + 240).min(next).min(g.n);
                        let mut mx = f64::NEG_INFINITY;
                        let mut run = 0;
                        let mut last = f64::NAN;
                        for i in i3..end {
                            let v = r.y_heater[i];
                            if v == last {
                                run += 1;
                            } else {
                                run = 1;
                                last = v;
                            }
                            if run >= 5 && v.is_finite() {
                                mx = mx.max(v);
                            }
                        }
                        if mx.is_finite() {
                            ev.overshoot_c = mx - sp_new;
                        }
                        let f0 = r.y_fine[i3];
                        let fm = stats::quantile(&r.y_fine[i3..end], 1.0);
                        if f0.is_finite() && fm.is_finite() {
                            ev.fine_overshoot_c = fm - f0;
                        }
                    } else {
                        ev.t3_min = win;
                    }
                    let lim = horizon.min(e + 180);
                    if r.y_fine[e..lim].iter().filter(|v| v.is_finite()).count() > 30
                        && let Some((tau, slope)) = hinge_onset(&r.y_fine[e..lim], 120)
                    {
                        if slope > 0.3 {
                            ev.t1_min = tau;
                            ev.t1_censored = false;
                        } else {
                            ev.t1_min = (lim - e) as f64;
                        }
                    }
                }
                "setback" | "away" => {
                    if let Some(i2) = first_persistent(&r.y_heater, e, horizon, 5, |v| v <= y0 - 1.0) {
                        ev.t2_min = (i2 - e) as f64;
                        ev.t2_censored = false;
                    } else {
                        ev.t2_min = win;
                    }
                    let tgt = sp_new.max(10.0);
                    if let Some(i3) = first_persistent(&r.y_heater, e, horizon, 5, |v| v <= tgt) {
                        ev.t3_min = (i3 - e) as f64;
                        ev.t3_censored = false;
                    } else {
                        ev.t3_min = win;
                    }
                }
                _ => {}
            }
            out.push(ev);
        }
    }
    out
}

fn group_summary(name: &str, evs: &[&Event], seed: u64) -> GroupSummary {
    let unc = |f: &dyn Fn(&Event) -> (f64, bool)| -> Vec<f64> { evs.iter().map(|e| f(e)).filter(|x| !x.1).map(|x| x.0).collect() };
    let km = |f: &dyn Fn(&Event) -> (f64, bool)| -> Vec<(f64, bool)> { evs.iter().map(|e| f(e)).map(|(d, c)| (d, !c)).collect() };
    GroupSummary {
        group: name.into(),
        n_events: evs.len(),
        t1: stats::summarize(&unc(&|e| (e.t1_min, e.t1_censored)), seed),
        t2: stats::summarize(&unc(&|e| (e.t2_min, e.t2_censored)), seed + 1),
        t3: stats::summarize(&unc(&|e| (e.t3_min, e.t3_censored)), seed + 2),
        overshoot: stats::summarize(&evs.iter().map(|e| e.overshoot_c).collect::<Vec<_>>(), seed + 3),
        t2_km: stats::km_summary(&km(&|e| (e.t2_min, e.t2_censored)), seed + 4),
        t3_km: stats::km_summary(&km(&|e| (e.t3_min, e.t3_censored)), seed + 5),
    }
}

pub fn heating_cycles(ds: &Dataset, rule: Rule) -> Vec<CycleStats> {
    let g = ds.grid;
    ds.rooms
        .iter()
        .map(|r| {
            let u = thermostat::emulate(rule, &r.y_heater, &r.sp, &r.mode);
            // holding: heat mode, reading within 1 of setpoint, no setpoint change in previous 120 min
            let mut hold = vec![false; g.n];
            let mut last_change = 0usize;
            for i in 1..g.n {
                if r.sp[i] != r.sp[i - 1] || r.mode[i] != r.mode[i - 1] {
                    last_change = i;
                }
                hold[i] = r.mode[i] == MODE_HEAT && (r.y_heater[i] - r.sp[i]).abs() <= 1.0 && i - last_change > 120;
            }
            let mut on = Vec::new();
            let mut off = Vec::new();
            let mut swings = Vec::new();
            let mut i = 1;
            let mut cyc_start: Option<usize> = None;
            while i < g.n {
                if hold[i] && u[i] == 1.0 && u[i - 1] == 0.0 {
                    // loop opens
                    let s = i;
                    let mut j = i;
                    while j < g.n && u[j] == 1.0 && hold[j] {
                        j += 1;
                    }
                    if j < g.n && hold[j] {
                        on.push((j - s) as f64);
                        let mut k = j;
                        while k < g.n && u[k] == 0.0 && hold[k] {
                            k += 1;
                        }
                        if k < g.n && hold[k] {
                            off.push((k - j) as f64);
                            let seg = &r.y_fine[s..k];
                            let lo = stats::quantile(seg, 0.0);
                            let hi = stats::quantile(seg, 1.0);
                            if lo.is_finite() {
                                swings.push(hi - lo);
                            }
                        }
                        cyc_start = Some(s);
                    }
                    i = j.max(i + 1);
                } else {
                    i += 1;
                }
            }
            let _ = cyc_start;
            let nh = hold.iter().filter(|h| **h).count();
            let nu = (0..g.n).filter(|&i| hold[i] && u[i] == 1.0).count();
            CycleStats {
                room: r.id.clone(),
                n_on: on.len(),
                on_min: stats::summarize(&on, 11),
                off_min: stats::summarize(&off, 12),
                fine_swing_c: stats::summarize(&swings, 13),
                duty_holding: if nh > 0 { nu as f64 / nh as f64 } else { f64::NAN },
            }
        })
        .collect()
}

/// Parse passive RS485 status logs (lines "ts roomN hdr=82 st=83 cur=X tgt=Y ...").
pub fn parse_sniff(cfg: &Config) -> SniffStats {
    let mut st = SniffStats::default();
    let Ok(rd) = std::fs::read_dir(&cfg.sniff_dir) else { return st };
    let mut lines = Vec::new();
    for e in rd.flatten() {
        if e.path().extension().is_some_and(|x| x == "txt")
            && let Ok(s) = std::fs::read_to_string(e.path())
        {
            lines.extend(s.lines().map(|l| l.to_string()));
        }
    }
    let mut t_first = f64::NAN;
    let mut t_last = f64::NAN;
    let mut state: std::collections::HashMap<u32, (f64, u32, i32, i32)> = Default::default();
    let mut polls: Vec<f64> = Vec::new();
    for l in &lines {
        let parts: Vec<&str> = l.split_whitespace().collect();
        if parts.len() < 2 {
            continue;
        }
        let Ok(ts) = parts[0].parse::<f64>() else { continue };
        if !t_first.is_finite() {
            t_first = ts;
        }
        t_last = ts;
        let Some(room) = parts[1].strip_prefix("room").and_then(|x| x.parse::<u32>().ok()) else { continue };
        let kv = |k: &str| parts.iter().find_map(|p| p.strip_prefix(k));
        let stv = kv("st=").and_then(|x| u32::from_str_radix(x, 16).ok()).unwrap_or(0);
        let cur = kv("cur=").and_then(|x| x.parse::<i32>().ok()).unwrap_or(0);
        let tgt = kv("tgt=").and_then(|x| x.parse::<i32>().ok()).unwrap_or(0);
        if let Some(prev) = state.get(&room).copied() {
            if prev.1 != stv {
                let name = cfg.rooms.iter().find(|r| r.bus_index as u32 == room).map(|r| r.id.clone()).unwrap_or_default();
                st.transitions.push((time::fmt_kst(ts as i64), name, cur, tgt, format!("{:02x}->{:02x}", prev.1, stv)));
                if prev.1 == 0x83 && stv == 0x81 {
                    st.on_durations_min.push((ts - prev.0) / 60.0);
                    st.off_at.push(cur - tgt);
                } else if prev.1 == 0x81 && stv == 0x83 {
                    st.off_durations_min.push((ts - prev.0) / 60.0);
                    st.on_at.push(cur - tgt);
                }
                state.insert(room, (ts, stv, cur, tgt));
            } else {
                polls.push(ts);
                state.insert(room, (prev.0, stv, cur, tgt));
            }
        } else {
            state.insert(room, (ts, stv, cur, tgt));
        }
    }
    st.hours = if t_first.is_finite() { (t_last - t_first) / 3600.0 } else { 0.0 };
    st.poll_period_s = 6.0;
    st
}

pub fn run(ds: &Dataset, cfg: &Config, rule: Rule) -> EventsReport {
    let events = detect_events(ds, cfg, rule);
    let seed = cfg.seed;
    let mut summary = Vec::new();
    let mut setback = Vec::new();
    let heat: Vec<&Event> = events.iter().filter(|e| e.kind == "heat_call" && e.manual).collect();
    let down: Vec<&Event> = events.iter().filter(|e| (e.kind == "setback" || e.kind == "away") && e.manual).collect();
    summary.push(group_summary("all rooms", &heat, seed));
    setback.push(group_summary("all rooms", &down, seed));
    for r in &ds.rooms {
        let h: Vec<&Event> = heat.iter().copied().filter(|e| e.room == r.id).collect();
        summary.push(group_summary(&r.id, &h, seed));
        let d: Vec<&Event> = down.iter().copied().filter(|e| e.room == r.id).collect();
        setback.push(group_summary(&r.id, &d, seed));
    }
    // regressions on uncensored heat-call events
    let mut regressions = Vec::new();
    for (target, sel) in [("t2_min", 0), ("t3_min", 1), ("t1_min", 2)] {
        let evs: Vec<&&Event> = heat
            .iter()
            .filter(|e| match sel {
                0 => !e.t2_censored,
                1 => !e.t3_censored,
                _ => !e.t1_censored,
            })
            .collect();
        let y: Vec<f64> = evs
            .iter()
            .map(|e| match sel {
                0 => e.t2_min,
                1 => e.t3_min,
                _ => e.t1_min,
            })
            .collect();
        let col = |f: &dyn Fn(&Event) -> f64| -> Vec<f64> { evs.iter().map(|e| f(e)).collect() };
        let covs: Vec<(&str, Vec<f64>)> = vec![
            ("gap", col(&|e| e.gap)),
            ("t_out", col(&|e| e.t_out)),
            ("wind_ms", col(&|e| e.wind_ms)),
            ("rh_out", col(&|e| e.rh_out)),
            ("ghi", col(&|e| e.ghi)),
            ("hour_sin", col(&|e| (e.hour / 24.0 * std::f64::consts::TAU).sin())),
            ("hour_cos", col(&|e| (e.hour / 24.0 * std::f64::consts::TAU).cos())),
            ("n_other_heating", col(&|e| e.n_other_heating)),
        ];
        for (name, c) in &covs {
            if let Some(r) = stats::ols(&[name], std::slice::from_ref(c), &y, 1000, seed) {
                regressions.push((format!("{target} ~ {name}"), r));
            }
        }
        let multi = ["gap", "t_out", "n_other_heating"];
        let cols: Vec<Vec<f64>> = multi.iter().map(|m| covs.iter().find(|c| c.0 == *m).unwrap().1.clone()).collect();
        if let Some(r) = stats::ols(&multi, &cols, &y, 1000, seed) {
            regressions.push((format!("{target} ~ gap + t_out + n_other_heating"), r));
        }
    }
    EventsReport { rule, events, summary, setback, regressions, cycles: heating_cycles(ds, rule), sniff: parse_sniff(cfg) }
}
