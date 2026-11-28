//! Household scenarios for closed-loop simulation: ground truth (who is home, who is awake in a
//! room, who is asleep) and what Home Assistant observes (presence sensors with dropouts, activity
//! entities incl. automation-triggered lights). Two builders:
//!  * `from_history`: a recorded period (presence = person.* / presence sensors, activity = lights/PC/TV);
//!    sleep truth reconstructed with hindsight (last activity-off followed by >= 90 min quiet, first
//!    non-automated activity-on after >= 3 h).
//!  * `synthetic`: N days drawn from the site's `household` description (travel groups, sleepers),
//!    with perturbations (late bedtimes, early wakes, weekend lie-ins, sleep misdetections,
//!    presence dropouts).

use crate::config::{Config, SleeperSpec};
use crate::extract::Dataset;
use crate::rng::Rng;
use crate::stats;
use crate::time::{self, DAY};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone)]
pub struct PersonTl {
    pub id: String,
    pub home: Vec<bool>,
    /// 0 off, 1 on, 2 unavailable
    pub obs: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct RoomTl {
    pub id: String,
    /// any activity entity on, as HA sees it
    pub act: Vec<bool>,
    /// activity caused by an automation (e.g. wake lights) - excluded by the sleep learner
    pub act_auto: Vec<bool>,
    /// truth: someone awake is using the room
    pub in_use: Vec<bool>,
    /// truth: the room's sleeper is asleep in it
    pub asleep: Vec<bool>,
    /// HA cannot read the heater (bus/HA dropout)
    pub reading_dropout: Vec<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Night {
    pub room: String,
    pub day: i64,
    pub bed_min: usize,
    pub wake_min: usize,
    pub weekend: bool,
    pub imputed: bool,
}

#[derive(Debug, Clone)]
pub struct Scenario {
    pub name: String,
    pub t0: i64,
    pub n: usize,
    pub t_out: Vec<f64>,
    pub wind: Vec<f64>,
    pub solar: Vec<f64>,
    pub persons: Vec<PersonTl>,
    pub rooms: Vec<RoomTl>,
    pub nights: Vec<Night>,
    pub arrivals: Vec<(String, usize)>,
    /// persons whose presence signals are not trusted (stale phone)
    pub untrusted: Vec<String>,
    pub heating_season: bool,
    pub init_temp: Vec<f64>,
    /// observed setpoint/mode (for the baseline replay policy), per room
    pub hist_sp: Option<Vec<Vec<f64>>>,
    pub hist_mode: Option<Vec<Vec<f64>>>,
    pub bus_fail_prob: f64,
    pub seed: u64,
}

impl Scenario {
    pub fn ts(&self, m: usize) -> i64 {
        self.t0 + m as i64 * 60
    }
    pub fn person(&self, id: &str) -> Option<&PersonTl> {
        self.persons.iter().find(|p| p.id == id)
    }
    pub fn days(&self) -> f64 {
        self.n as f64 / 1440.0
    }
}

pub fn default_sleepers(cfg: &Config) -> Vec<SleeperSpec> {
    cfg.household.sleepers.clone()
}

fn sleeper_of(cfg: &Config, room: &str) -> Option<String> {
    cfg.rooms.iter().find(|r| r.id == room).and_then(|r| r.sleeper.clone())
}

/// Hindsight sleep reconstruction from activity + presence.
pub fn reconstruct_nights(cfg: &Config, t0: i64, n: usize, rooms: &[RoomTl], persons: &[PersonTl], sleepers: &[SleeperSpec]) -> Vec<Night> {
    let mut out = Vec::new();
    let d_first = time::kst_day_index(t0);
    let d_last = time::kst_day_index(t0 + n as i64 * 60);
    for r in rooms {
        let Some(sp) = sleepers.iter().find(|s| s.room == r.id) else { continue };
        let Some(pid) = sleeper_of(cfg, &r.id) else { continue };
        let Some(p) = persons.iter().find(|p| p.id == pid) else { continue };
        for d in d_first..d_last {
            let mid = time::kst_midnight_of_day(d);
            let idx = |h: f64| -> Option<usize> {
                let ts = mid + (h * 3600.0) as i64;
                if ts < t0 {
                    return None;
                }
                let m = ((ts - t0) / 60) as usize;
                (m < n).then_some(m)
            };
            let (Some(a), Some(b2), Some(c)) = (idx(20.0), idx(26.0), idx(36.0)) else { continue };
            if !p.home[b2] {
                continue;
            }
            let wd = time::kst_weekday(mid + 86_400);
            let weekend = wd >= 5;
            // bed: last activity off between 20:00 and 04:00 followed by >= 90 min without activity
            let lim = idx(28.0).unwrap_or(c);
            let mut bed = None;
            for m in a + 1..lim {
                if r.act[m - 1] && !r.act[m] {
                    let quiet = (m..(m + 90).min(n)).all(|k| !r.act[k] || r.act_auto[k]);
                    if quiet {
                        bed = Some(m);
                    }
                }
            }
            let (bm, bd) = if weekend { sp.bed_we } else { sp.bed_wd };
            let (wm, _) = if weekend { sp.wake_we } else { sp.wake_wd };
            let mut imputed = false;
            let bed = match bed {
                Some(m) => m,
                None => {
                    imputed = true;
                    match idx(bm) {
                        Some(m) => m,
                        None => continue,
                    }
                }
            };
            let _ = bd;
            let mut wake = None;
            for m in (bed + 180).min(c)..c {
                if r.act[m] && !r.act_auto[m] && (m == 0 || !r.act[m - 1] || r.act_auto[m - 1]) {
                    wake = Some(m);
                    break;
                }
                if !p.home[m] {
                    wake = Some(m.saturating_sub(30));
                    break;
                }
            }
            let wake = match wake {
                Some(m) => m,
                None => {
                    imputed = true;
                    match idx(24.0 + wm) {
                        Some(m) => m.max(bed + 120),
                        None => continue,
                    }
                }
            };
            out.push(Night { room: r.id.clone(), day: d, bed_min: bed, wake_min: wake, weekend, imputed });
        }
    }
    out
}

fn apply_nights(rooms: &mut [RoomTl], nights: &[Night]) {
    for nt in nights {
        if let Some(r) = rooms.iter_mut().find(|r| r.id == nt.room) {
            for m in nt.bed_min..nt.wake_min.min(r.asleep.len()) {
                r.asleep[m] = true;
                r.in_use[m] = false;
            }
        }
    }
}

fn in_use_from_activity(act: &[bool], home: &[bool]) -> Vec<bool> {
    let mut out = vec![false; act.len()];
    let mut last_on: Option<usize> = None;
    for m in 0..act.len() {
        if act[m] {
            last_on = Some(m);
        }
        out[m] = home[m] && last_on.is_some_and(|l| m - l < 45);
    }
    out
}

pub fn from_history(ds: &Dataset, cfg: &Config) -> Scenario {
    let n = ds.grid.n;
    let mut persons = Vec::new();
    for pc in &cfg.persons {
        let id = pc.id.as_str();
        let v = ds.presence_of(id);
        let mut home = vec![false; n];
        let mut obs = vec![0u8; n];
        let mut last = false;
        for m in 0..n {
            let x = v.map(|v| v[m]).unwrap_or(f64::NAN);
            if x.is_finite() {
                last = x > 0.5;
                obs[m] = u8::from(last);
            } else {
                // unknown history (a phone that did not report) -> keep the last value
                obs[m] = u8::from(last);
            }
            home[m] = last;
        }
        persons.push(PersonTl { id: id.into(), home, obs });
    }
    let any_home: Vec<bool> = (0..n).map(|m| persons.iter().any(|p| p.home[m])).collect();
    let mut rooms = Vec::new();
    for (rc, rd) in cfg.rooms.iter().zip(&ds.rooms) {
        let act: Vec<bool> = rd.activity.iter().map(|a| *a > 0.5).collect();
        let mut act_auto = vec![false; n];
        if !rc.history_automation_windows.is_empty() {
            // known wake-light automations are not human activity (the recorder snapshot has
            // no usable context; the live service uses context.parent_id instead)
            let mut m = 1;
            while m < n {
                if act[m] && !act[m - 1] {
                    let mod_ = time::kst_minute_of_day(ds.grid.t(m));
                    if rc.history_automation_windows.iter().any(|&(a, b)| (a..=b).contains(&mod_)) {
                        let mut k = m;
                        while k < n && act[k] && k - m < 120 {
                            act_auto[k] = true;
                            k += 1;
                        }
                        m = k;
                        continue;
                    }
                }
                m += 1;
            }
        }
        let occ_home: Vec<bool> = (0..n).map(|m| rc.occupants.iter().any(|o| persons.iter().find(|p| &p.id == o).is_some_and(|p| p.home[m]))).collect();
        let real_act: Vec<bool> = (0..n).map(|m| act[m] && !act_auto[m]).collect();
        let in_use = in_use_from_activity(&real_act, if rc.shared { &any_home } else { &occ_home });
        rooms.push(RoomTl {
            id: rc.id.clone(),
            act,
            act_auto,
            in_use,
            asleep: vec![false; n],
            reading_dropout: rd.y_heater.iter().map(|v| !v.is_finite()).collect(),
        });
    }
    let sleepers = default_sleepers(cfg);
    let nights = reconstruct_nights(cfg, ds.grid.t0, n, &rooms, &persons, &sleepers);
    apply_nights(&mut rooms, &nights);
    let arrivals = arrivals_of(&persons);
    let init_temp = ds.rooms.iter().map(|r| r.y_heater.iter().copied().find(|v| v.is_finite()).unwrap_or(21.0)).collect();
    Scenario {
        name: format!("history ({}..{})", &time::fmt_kst(ds.grid.t0)[5..10], &time::fmt_kst(ds.grid.t(n.saturating_sub(1)))[5..10]),
        t0: ds.grid.t0,
        n,
        t_out: ds.out.t_out.clone(),
        wind: ds.out.wind_ms.clone(),
        solar: ds.out.ghi.iter().map(|g| g / 1000.0).collect(),
        persons,
        rooms,
        nights,
        arrivals,
        untrusted: vec![],
        heating_season: true,
        init_temp,
        hist_sp: Some(ds.rooms.iter().map(|r| r.sp.clone()).collect()),
        hist_mode: Some(ds.rooms.iter().map(|r| r.mode.clone()).collect()),
        bus_fail_prob: 0.0,
        seed: cfg.seed,
    }
}

fn arrivals_of(persons: &[PersonTl]) -> Vec<(String, usize)> {
    let mut a = Vec::new();
    for p in persons {
        for m in 1..p.home.len() {
            if p.home[m] && !p.home[m - 1] {
                a.push((p.id.clone(), m));
            }
        }
    }
    a
}

/// Weather transform for stress scenarios.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct WeatherShift {
    /// target mean outdoor temperature (None = keep)
    pub mean_to: Option<f64>,
    pub add: f64,
    pub wind_mult: f64,
    pub wind_add: f64,
    pub solar_mult: f64,
}

impl WeatherShift {
    pub fn none() -> Self {
        WeatherShift { mean_to: None, add: 0.0, wind_mult: 1.0, wind_add: 0.0, solar_mult: 1.0 }
    }
}

pub fn shift_weather(s: &mut Scenario, w: WeatherShift) {
    let m = stats::mean(&s.t_out);
    let add = w.mean_to.map(|t| t - m).unwrap_or(0.0) + w.add;
    for v in s.t_out.iter_mut() {
        *v += add;
    }
    for v in s.wind.iter_mut() {
        *v = *v * w.wind_mult + w.wind_add;
    }
    for v in s.solar.iter_mut() {
        *v *= w.solar_mult;
    }
}

/// Perturbations for robustness Monte Carlo and synthetic generation.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Perturb {
    pub p_late_bed: f64,
    pub late_bed_min: (f64, f64),
    pub p_early_wake: f64,
    pub early_wake_min: f64,
    pub p_lie_in_weekend: f64,
    pub lie_in_min: f64,
    /// awake in bed without any activity signal before sleeping (false "asleep")
    pub p_false_asleep: f64,
    pub false_asleep_min: (f64, f64),
    /// fell asleep with a lamp/PC on (missed sleep)
    pub p_missed_sleep: f64,
    pub missed_sleep_min: (f64, f64),
    pub arrival_sd_min: f64,
    pub p_presence_dropout_per_day: f64,
    pub p_reading_dropout_per_day: f64,
    pub bus_fail_prob: f64,
}

impl Perturb {
    pub fn none() -> Self {
        Perturb {
            p_late_bed: 0.0,
            late_bed_min: (0.0, 0.0),
            p_early_wake: 0.0,
            early_wake_min: 0.0,
            p_lie_in_weekend: 0.0,
            lie_in_min: 0.0,
            p_false_asleep: 0.0,
            false_asleep_min: (0.0, 0.0),
            p_missed_sleep: 0.0,
            missed_sleep_min: (0.0, 0.0),
            arrival_sd_min: 0.0,
            p_presence_dropout_per_day: 0.0,
            p_reading_dropout_per_day: 0.0,
            bus_fail_prob: 0.0,
        }
    }
    pub fn realistic() -> Self {
        Perturb {
            p_late_bed: 0.15,
            late_bed_min: (60.0, 120.0),
            p_early_wake: 0.1,
            early_wake_min: 60.0,
            p_lie_in_weekend: 0.5,
            lie_in_min: 90.0,
            p_false_asleep: 0.15,
            false_asleep_min: (20.0, 90.0),
            p_missed_sleep: 0.1,
            missed_sleep_min: (60.0, 240.0),
            arrival_sd_min: 30.0,
            p_presence_dropout_per_day: 0.2,
            p_reading_dropout_per_day: 0.2,
            bus_fail_prob: 0.02,
        }
    }
}

fn norm_h(rng: &mut Rng, (m, s): (f64, f64)) -> f64 {
    m + s * rng.normal().clamp(-2.5, 2.5)
}

/// Generate a synthetic household of `days` days starting at KST midnight `start_day`.
/// Weather is taken cyclically from `wx` (minute series) starting at its beginning.
pub fn synthetic(
    cfg: &Config,
    name: &str,
    start_day: i64,
    days: usize,
    wx: (&[f64], &[f64], &[f64]),
    sleepers: &[SleeperSpec],
    pert: &Perturb,
    seed: u64,
) -> Scenario {
    let mut rng = Rng::new(seed);
    let n = days * 1440;
    let t0 = time::kst_midnight_of_day(start_day);
    let hh = &cfg.household;
    let away_always = |id: &str| hh.always_away.iter().any(|x| x == id);
    let mut persons: Vec<PersonTl> = cfg
        .persons
        .iter()
        .map(|pc| PersonTl { id: pc.id.clone(), home: vec![!away_always(&pc.id); n], obs: vec![u8::from(!away_always(&pc.id)); n] })
        .collect();
    let mut rooms: Vec<RoomTl> = cfg
        .rooms
        .iter()
        .map(|rc| RoomTl {
            id: rc.id.clone(),
            act: vec![false; n],
            act_auto: vec![false; n],
            in_use: vec![false; n],
            asleep: vec![false; n],
            reading_dropout: vec![false; n],
        })
        .collect();
    let idx = |d: usize, h: f64| -> usize { ((d as f64 * 24.0 + h) * 60.0).round().clamp(0.0, (n - 1) as f64) as usize };
    let mut nights = Vec::new();
    let mut arrivals = Vec::new();
    let room_i = |id: &str| cfg.rooms.iter().position(|r| r.id == id);
    for d in 0..days {
        let wd = time::kst_weekday(t0 + d as i64 * DAY);
        let weekend = wd >= 5;
        // --- presence: each travel group draws its day (draw order is part of the scenario seed)
        let draw = |rng: &mut Rng, p: f64| -> bool {
            if p >= 1.0 {
                true
            } else if p <= 0.0 {
                false
            } else {
                rng.uniform() < p
            }
        };
        for g in &hh.groups {
            let out = draw(&mut rng, if weekend { g.p_out_weekend } else { g.p_out_weekday });
            if out {
                let dep = norm_h(&mut rng, g.depart);
                let mut arr =
                    if g.p_early_return > 0.0 && rng.uniform() < g.p_early_return { norm_h(&mut rng, g.early_return) } else { norm_h(&mut rng, g.arrive) };
                arr += pert.arrival_sd_min / 60.0 * rng.normal();
                for pid in &g.members {
                    let Some(pi) = persons.iter().position(|p| &p.id == pid) else { continue };
                    let jitter = g.member_jitter_h.map(|j| j * rng.normal()).unwrap_or(0.0);
                    for m in idx(d, dep + jitter)..idx(d, arr + jitter) {
                        persons[pi].home[m] = false;
                    }
                    arrivals.push((pid.to_string(), idx(d, arr + jitter)));
                }
            } else if g.p_errand > 0.0 && rng.uniform() < g.p_errand {
                let dep = norm_h(&mut rng, g.errand_start);
                let arr = dep + norm_h(&mut rng, g.errand_duration).max(1.0);
                for pid in &g.members {
                    let Some(pi) = persons.iter().position(|p| &p.id == pid) else { continue };
                    for m in idx(d, dep)..idx(d, arr) {
                        persons[pi].home[m] = false;
                    }
                    arrivals.push((pid.to_string(), idx(d, arr)));
                }
            }
        }
        // --- shared-room activity: mornings and evenings when someone is home
        if let Some(li) = cfg.rooms.iter().position(|r| r.shared) {
            for &(a, b) in &hh.shared_activity {
                let s = idx(d, a + 0.3 * rng.normal());
                let e = idx(d, b + 0.3 * rng.normal());
                for m in s..e {
                    if persons.iter().any(|p| p.home[m]) {
                        rooms[li].act[m] = true;
                    }
                }
            }
        }
    }
    // --- sleepers: evening activity, bed, wake
    for sp in sleepers {
        let Some(ri) = room_i(&sp.room) else { continue };
        let Some(pi) = persons.iter().position(|p| p.id == sp.person) else { continue };
        for d in 0..days.saturating_sub(1) {
            let wd_next = time::kst_weekday(t0 + (d as i64 + 1) * DAY);
            let weekend = wd_next >= 5;
            let mut bed = norm_h(&mut rng, if weekend { sp.bed_we } else { sp.bed_wd });
            let mut wake = 24.0 + norm_h(&mut rng, if weekend { sp.wake_we } else { sp.wake_wd });
            if rng.uniform() < pert.p_late_bed {
                bed += rng.range(pert.late_bed_min.0, pert.late_bed_min.1) / 60.0;
            }
            if rng.uniform() < pert.p_early_wake {
                wake -= pert.early_wake_min / 60.0;
            }
            if weekend && rng.uniform() < pert.p_lie_in_weekend {
                wake += pert.lie_in_min / 60.0;
            }
            wake = wake.max(bed + 4.0);
            let (bi, wi) = (idx(d, bed), idx(d, wake));
            if !persons[pi].home[bi] {
                continue;
            }
            // evening activity from ~21:30 (or arrival) until bed
            let start = idx(d, 21.5 + 0.3 * rng.normal());
            let mut act_end = bi;
            let mut act_start_extra = 0usize;
            if rng.uniform() < pert.p_false_asleep {
                // awake in bed without any activity signal before actually sleeping
                act_end = bi.saturating_sub(rng.range(pert.false_asleep_min.0, pert.false_asleep_min.1) as usize);
            }
            if rng.uniform() < pert.p_missed_sleep {
                // fell asleep with the lamp / PC on
                act_start_extra = rng.range(pert.missed_sleep_min.0, pert.missed_sleep_min.1) as usize;
            }
            for m in start..act_end {
                if persons[pi].home[m] {
                    rooms[ri].act[m] = true;
                }
            }
            for m in bi..(bi + act_start_extra).min(wi) {
                rooms[ri].act[m] = true;
            }
            for m in bi..wi {
                rooms[ri].asleep[m] = true;
            }
            // morning: visible wake activity
            if rng.uniform() < sp.p_wake_visible {
                let e = (wi + 20 + rng.below(30)).min(n);
                for m in wi..e {
                    rooms[ri].act[m] = true;
                }
            }
            // wake-light automations (not human activity)
            if !sp.wake_automations.is_empty() && !(sp.automations_weekdays_only && weekend) {
                for &(h, len) in &sp.wake_automations {
                    let s = idx(d, h);
                    for m in s..(s + len).min(n) {
                        if !rooms[ri].act[m] {
                            rooms[ri].act_auto[m] = true;
                        }
                        rooms[ri].act[m] = true;
                    }
                }
            }
            nights.push(Night { room: sp.room.clone(), day: start_day + d as i64, bed_min: bi, wake_min: wi, weekend, imputed: false });
            // the person is home while asleep
            for m in bi..wi {
                persons[pi].home[m] = true;
            }
        }
    }
    // in_use truth for sleeping rooms and others
    for (ri, rc) in cfg.rooms.iter().enumerate() {
        let occ_home: Vec<bool> = (0..n).map(|m| rc.occupants.iter().any(|o| persons.iter().find(|p| &p.id == o).is_some_and(|p| p.home[m]))).collect();
        let real: Vec<bool> = (0..n).map(|m| rooms[ri].act[m] && !rooms[ri].act_auto[m]).collect();
        let iu = in_use_from_activity(&real, &occ_home);
        for m in 0..n {
            rooms[ri].in_use[m] = iu[m] && !rooms[ri].asleep[m];
        }
    }
    // observations: presence dropouts (unavailable 30-90 min)
    for p in persons.iter_mut() {
        for m in 0..n {
            p.obs[m] = u8::from(p.home[m]);
        }
        for d in 0..days {
            if !away_always(&p.id) && rng.uniform() < pert.p_presence_dropout_per_day {
                let s = idx(d, rng.range(0.0, 24.0));
                let len = rng.range(30.0, 90.0) as usize;
                for m in s..(s + len).min(n) {
                    p.obs[m] = 2;
                }
            }
        }
    }
    for r in rooms.iter_mut() {
        for d in 0..days {
            if rng.uniform() < pert.p_reading_dropout_per_day {
                let s = idx(d, rng.range(0.0, 24.0));
                let len = rng.range(5.0, 60.0) as usize;
                for m in s..(s + len).min(n) {
                    r.reading_dropout[m] = true;
                }
            }
        }
    }
    let wn = wx.0.len().max(1);
    let t_out: Vec<f64> = (0..n).map(|m| wx.0[m % wn]).collect();
    let wind: Vec<f64> = (0..n).map(|m| wx.1[m % wn]).collect();
    let solar: Vec<f64> = (0..n).map(|m| wx.2[m % wn]).collect();
    Scenario {
        name: name.into(),
        t0,
        n,
        t_out,
        wind,
        solar,
        persons,
        rooms,
        nights,
        arrivals,
        untrusted: vec![],
        heating_season: true,
        init_temp: vec![21.0; cfg.rooms.len()],
        hist_sp: None,
        hist_mode: None,
        bus_fail_prob: pert.bus_fail_prob,
        seed,
    }
}

/// Apply perturbations to the historical scenario's observations (presence dropouts, reading
/// dropouts) and shift arrivals is not possible on recorded data; used for MC on history.
pub fn perturb_history(cfg: &Config, s: &mut Scenario, pert: &Perturb, seed: u64) {
    let away_always = |id: &str| cfg.household.always_away.iter().any(|x| x == id);
    let mut rng = Rng::new(seed);
    let n = s.n;
    let days = (n / 1440).max(1);
    for p in s.persons.iter_mut() {
        for _ in 0..days {
            if !away_always(&p.id) && rng.uniform() < pert.p_presence_dropout_per_day {
                let st = rng.below(n);
                let len = rng.range(30.0, 90.0) as usize;
                for m in st..(st + len).min(n) {
                    p.obs[m] = 2;
                }
            }
        }
    }
    for r in s.rooms.iter_mut() {
        for _ in 0..days {
            if rng.uniform() < pert.p_reading_dropout_per_day {
                let st = rng.below(n);
                let len = rng.range(5.0, 60.0) as usize;
                for m in st..(st + len).min(n) {
                    r.reading_dropout[m] = true;
                }
            }
        }
    }
    s.bus_fail_prob = pert.bus_fail_prob;
    s.seed = seed;
}
