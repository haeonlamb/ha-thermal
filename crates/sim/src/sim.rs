//! Closed-loop simulator: fitted room models + Commax thermostat emulation + shared boiler +
//! RS485 bus audit + household scenario + pluggable policies + "noticeable discomfort" metrics.
//!
//! One step = 1 minute. Order inside a minute: policy observes (HA view) and issues commands
//! -> commands hit the wall pad (with bus-failure probability) -> simulated family may react to
//! noticeable cold -> thermostats decide loop state from their own 1 C reading -> physics.

use crate::comfort::RoomComfort;
use crate::extract::{MODE_AWAY, MODE_HEAT, MODE_OFF};
use crate::household::Scenario;
use crate::model::{self, DiscCache, Input, P, Params};
use crate::rng::Rng;
use crate::thermostat::Rule;
use crate::time;
use ha_thermal_core::config::Config;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CmdKind {
    SetTemp(i32),
    AwayOn,
    AwayOff,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Source {
    Controller,
    Manual,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Cmd {
    pub room: usize,
    pub kind: CmdKind,
    /// seconds after the start of the minute
    pub sec: i64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Dev {
    pub sp: i32,
    pub away: bool,
    pub heat: bool,
    pub sp_before_away: i32,
}

impl Dev {
    pub fn effective_sp(&self) -> Option<i32> {
        if !self.heat {
            None
        } else if self.away {
            Some(10)
        } else {
            Some(self.sp)
        }
    }
    /// The setpoint attribute HA reports (10 in away).
    pub fn reported_sp(&self) -> i32 {
        if self.away { 10 } else { self.sp }
    }
}

/// What a policy sees at minute m (the Home Assistant view).
pub struct Obs<'a> {
    pub m: usize,
    pub ts: i64,
    pub sc: &'a Scenario,
    /// heater readings visible to HA (None = unavailable)
    pub reading: Vec<Option<i32>>,
    pub dev: Vec<Dev>,
    pub t_out: f64,
    pub wind_kmh: f64,
    pub cfg: &'a Config,
}

pub trait Policy {
    fn name(&self) -> String;
    fn step(&mut self, o: &Obs) -> Vec<Cmd>;
    /// Called after the minute's commands were applied (lets controllers learn device state).
    fn after(&mut self, _o: &Obs, _executed: &[(Cmd, bool)]) {}
    fn is_replay(&self) -> bool {
        false
    }
    fn extra_report(&self) -> serde_json::Value {
        serde_json::Value::Null
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoomMetrics {
    pub room: String,
    pub in_use_h: f64,
    pub asleep_h: f64,
    pub cold_awake_dh: f64,
    pub hot_awake_dh: f64,
    pub sleep_cold_dh: f64,
    pub sleep_hot_dh: f64,
    pub sleep_hot_heat_caused_dh: f64,
    pub v_cold_awake: usize,
    pub v_slow_arrival: usize,
    pub v_slow_wake: usize,
    pub v_hot_sleep: usize,
    pub v_swing: usize,
    pub v_night_cmd: usize,
    pub n_arrivals: usize,
    pub n_wakes: usize,
    pub ttc_arrival_min: Vec<f64>,
    pub ttc_wake_min: Vec<f64>,
    pub loop_on_h: f64,
    pub kwh: f64,
    pub commands: usize,
    pub commands_asleep: usize,
    pub commands_quiet_hours: usize,
    pub min_gap_same_room_s: f64,
    pub reactions: usize,
    pub mean_temp_in_use: f64,
    pub mean_temp_asleep: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SimResult {
    pub policy: String,
    pub scenario: String,
    pub days: f64,
    pub rooms: Vec<RoomMetrics>,
    pub boiler_on_h: f64,
    pub kwh: f64,
    pub gas_m3: f64,
    pub commands_per_day: f64,
    pub max_cmds_room_30min: usize,
    pub min_gap_between_rooms_s: f64,
    pub violations: usize,
    pub violations_by_type: Vec<(String, usize)>,
    pub cold_awake_dh: f64,
    pub sleep_dh: f64,
    pub ttc_wake_p95: f64,
    pub ttc_arrival_p95: f64,
    pub reactions: usize,
    pub raises_when_warm: usize,
    pub extra: serde_json::Value,
}

/// Plant definition: fitted models + controller rule.
#[derive(Clone)]
pub struct Plant {
    pub models: Vec<Params>,
    pub rule: Rule,
    pub sig_h: Vec<f64>,
}

#[derive(Clone)]
pub struct SimOpts {
    pub react: bool,
    pub burn_in_min: usize,
    pub record_trace: bool,
}

impl Default for SimOpts {
    fn default() -> Self {
        SimOpts { react: true, burn_in_min: 360, record_trace: false }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Trace {
    pub ta: Vec<Vec<f32>>,
    pub sp: Vec<Vec<f32>>,
    pub u: Vec<Vec<f32>>,
}

pub fn simulate(cfg: &Config, plant: &Plant, comfort: &[RoomComfort], sc: &Scenario, pol: &mut dyn Policy, opts: &SimOpts) -> (SimResult, Option<Trace>) {
    let nr = plant.models.len();
    let mut rng = Rng::new(sc.seed ^ 0xC0FFEE);
    let mut caches: Vec<DiscCache> = (0..nr).map(|_| DiscCache::new(1.0 / 60.0, false)).collect();
    // initial state: free-float equilibrium is not used; start from the observed level
    let mut x: Vec<[f64; 2]> = (0..nr)
        .map(|r| {
            let t = sc.init_temp.get(r).copied().unwrap_or(21.0);
            [t, t + 0.5]
        })
        .collect();
    // Replay starts from the recorded wall-pad state; controllers start from a fresh install
    // (every heater in heat mode, preset none, setpoint = awake target).
    let mut dev: Vec<Dev> = (0..nr)
        .map(|r| {
            let fresh = Dev { sp: comfort[r].awake as i32, away: false, heat: true, sp_before_away: comfort[r].awake as i32 };
            match (&sc.hist_sp, &sc.hist_mode, pol.is_replay()) {
                (Some(sp), Some(md), true) => {
                    let s = sp[r].iter().copied().find(|v| v.is_finite()).unwrap_or(20.0);
                    let m = md[r].iter().copied().find(|v| v.is_finite()).unwrap_or(MODE_HEAT);
                    Dev { sp: if m == MODE_AWAY { 20 } else { s as i32 }, away: m == MODE_AWAY, heat: m != MODE_OFF, sp_before_away: 20 }
                }
                _ => fresh,
            }
        })
        .collect();
    let mut on = vec![false; nr];
    let mut e_noise = vec![0.0; nr];
    let mut metrics: Vec<RoomMetrics> =
        cfg.rooms.iter().map(|rc| RoomMetrics { room: rc.id.clone(), min_gap_same_room_s: f64::INFINITY, ..Default::default() }).collect();
    let mut trace = Some(Trace {
        ta: vec![Vec::with_capacity(sc.n); nr],
        sp: if opts.record_trace { vec![Vec::with_capacity(sc.n); nr] } else { vec![Vec::new(); nr] },
        u: if opts.record_trace { vec![Vec::with_capacity(sc.n); nr] } else { vec![Vec::new(); nr] },
    });
    let mut cmd_times: Vec<Vec<i64>> = vec![Vec::new(); nr];
    let mut all_cmd_ts: Vec<i64> = Vec::new();
    let mut cold_run = vec![0usize; nr];
    let mut hot_run = vec![0usize; nr];
    let mut last_on_min = vec![usize::MAX; nr];
    let mut last_on_prev = vec![usize::MAX; nr];
    let mut last_open_asleep = vec![usize::MAX; nr];
    let mut last_reaction = vec![0usize; nr];
    let mut boiler_min = 0usize;
    let mut raises_when_warm = 0usize;
    let mut temps_use: Vec<Vec<f64>> = vec![Vec::new(); nr];
    let mut temps_sleep: Vec<Vec<f64>> = vec![Vec::new(); nr];
    let area: Vec<f64> = cfg.rooms.iter().map(|r| r.floor_area_m2).collect();
    // the last 60 min before each (true) wake are the intended pre-warm: excluded from hot-sleep
    let mut prewake_zone: Vec<Vec<bool>> = vec![vec![false; sc.n]; nr];
    for nt in &sc.nights {
        if let Some(r) = cfg.room_index(&nt.room) {
            for k in nt.wake_min.saturating_sub(60)..nt.wake_min.min(sc.n) {
                prewake_zone[r][k] = true;
            }
        }
    }
    for m in 0..sc.n {
        let ts = sc.ts(m);
        // ---- thermostat readings (controller's own sensor; HA sees it unless dropout)
        let mut reading_true = vec![0i32; nr];
        for r in 0..nr {
            let sh = plant.sig_h[r].clamp(0.03, 0.4);
            e_noise[r] = 0.8 * e_noise[r] + (1.0f64 - 0.64).sqrt() * sh * rng.normal();
            reading_true[r] = (x[r][0] + e_noise[r]).round() as i32;
        }
        let obs = Obs {
            m,
            ts,
            sc,
            reading: (0..nr).map(|r| if sc.rooms[r].reading_dropout[m] { None } else { Some(reading_true[r]) }).collect(),
            dev: dev.clone(),
            t_out: sc.t_out[m],
            wind_kmh: sc.wind[m] * 3.6,
            cfg,
        };
        let cmds = pol.step(&obs);
        let mut executed = Vec::new();
        for c in cmds {
            let fail = !pol.is_replay() && rng.uniform() < sc.bus_fail_prob;
            let r = c.room;
            let before = dev[r];
            if !fail {
                match c.kind {
                    CmdKind::SetTemp(v) => {
                        if !dev[r].away {
                            if v > dev[r].sp && sc.t_out[m] >= 18.0 && !pol.is_replay() {
                                raises_when_warm += 1;
                            }
                            dev[r].sp = v;
                        }
                    }
                    CmdKind::AwayOn => {
                        if !dev[r].away {
                            dev[r].sp_before_away = dev[r].sp;
                            dev[r].away = true;
                        }
                    }
                    CmdKind::AwayOff => {
                        if dev[r].away {
                            dev[r].away = false;
                            dev[r].sp = dev[r].sp_before_away;
                        }
                    }
                }
            }
            if !pol.is_replay() {
                let t_abs = ts + c.sec;
                if let Some(&last) = cmd_times[r].last() {
                    let gap = (t_abs - last) as f64;
                    if m >= opts.burn_in_min {
                        metrics[r].min_gap_same_room_s = metrics[r].min_gap_same_room_s.min(gap);
                    }
                }
                cmd_times[r].push(t_abs);
                all_cmd_ts.push(t_abs);
                if m >= opts.burn_in_min {
                    metrics[r].commands += 1;
                    if sc.rooms[r].asleep[m] {
                        metrics[r].commands_asleep += 1;
                    }
                    if ha_thermal_core::safety::in_quiet_hours(t_abs) {
                        metrics[r].commands_quiet_hours += 1;
                    }
                }
            }
            let _ = before;
            executed.push((c, !fail));
        }
        // baseline replay handles heat mode via hist_mode
        if pol.is_replay()
            && let Some(md) = &sc.hist_mode
        {
            for r in 0..nr {
                let mv = md[r][m];
                if mv.is_finite() {
                    dev[r].heat = mv != MODE_OFF;
                }
            }
        }
        let obs_after = Obs { dev: dev.clone(), ..obs };
        pol.after(&obs_after, &executed);
        // ---- simulated family reaction to noticeable cold (awake, in the room)
        if opts.react && !pol.is_replay() {
            for r in 0..nr {
                if cold_run[r] >= 20 && m - last_reaction[r] > 120 && sc.rooms[r].in_use[m] && !dev[r].away {
                    let target = (comfort[r].awake as i32 + 1).max(dev[r].sp + 2);
                    dev[r].sp = target.min(26);
                    last_reaction[r] = m;
                    if m >= opts.burn_in_min {
                        metrics[r].reactions += 1;
                    }
                }
            }
        }
        // ---- thermostats
        for r in 0..nr {
            on[r] = match dev[r].effective_sp() {
                Some(sp) => plant.rule.step(on[r], reading_true[r] as f64, sp as f64),
                None => false,
            };
        }
        let n_on = on.iter().filter(|o| **o).count();
        if n_on > 0 && m >= opts.burn_in_min {
            boiler_min += 1;
        }
        // ---- physics
        let mean_all: f64 = x.iter().map(|v| v[0]).sum::<f64>() / nr as f64;
        let mut xn = x.clone();
        for r in 0..nr {
            let p = &plant.models[r];
            let t_oth = (mean_all * nr as f64 - x[r][0]) / (nr as f64 - 1.0);
            let inp = Input {
                u: if on[r] { 1.0 } else { 0.0 },
                t_out: sc.t_out[m],
                wind: sc.wind[m],
                solar: sc.solar[m],
                n_other: (n_on - usize::from(on[r])) as f64,
                t_oth,
            };
            let d = caches[r].get(p, inp.wind);
            let f = p.forcing(&inp);
            xn[r] = model::step_mean(d, p.n(), &x[r], &f);
            if p.n() == 1 {
                xn[r][1] = xn[r][0];
            }
        }
        x = xn;
        // ---- metrics
        if let Some(tr) = trace.as_mut() {
            for r in 0..nr {
                tr.ta[r].push(x[r][0] as f32);
                if opts.record_trace {
                    tr.sp[r].push(dev[r].effective_sp().unwrap_or(0) as f32);
                    tr.u[r].push(if on[r] { 1.0 } else { 0.0 });
                }
            }
        }
        for r in 0..nr {
            last_on_prev[r] = last_on_min[r];
            if on[r] {
                last_on_min[r] = m;
            }
            let ta = x[r][0];
            let cf = &comfort[r];
            let (lo, hi) = cf.band;
            let rt = &sc.rooms[r];
            let cold = rt.in_use[m] && ta < lo - 1.0;
            cold_run[r] = if cold { cold_run[r] + 1 } else { 0 };
            let heat_recent = last_on_min[r] != usize::MAX && m - last_on_min[r] <= 60;
            // heating-caused warm sleep: the sleeping room is > upper sleep band + 0.5 C for 30 min
            // (outside the final 60 min pre-warm) and the loop opened while asleep in the last
            // 60 min (a room that is warm by itself - neighbours - is not counted)
            let loop_opened = on[r] && m > 0 && last_on_prev[r] != m - 1;
            if loop_opened && rt.asleep[m] {
                last_open_asleep[r] = m;
            }
            let heat_caused = last_open_asleep[r] != usize::MAX && m - last_open_asleep[r] <= 60;
            let hot = rt.asleep[m] && !prewake_zone[r][m] && cf.sleep_band.is_some_and(|(_, sh)| ta > sh + 0.5) && heat_caused;
            hot_run[r] = if hot { hot_run[r] + 1 } else { 0 };
            if m < opts.burn_in_min {
                continue;
            }
            let mt = &mut metrics[r];
            if on[r] {
                mt.loop_on_h += 1.0 / 60.0;
                mt.kwh += area[r] * cfg.assumptions.loop_w_per_m2 / 1000.0 / 60.0;
            }
            if rt.in_use[m] {
                mt.in_use_h += 1.0 / 60.0;
                mt.cold_awake_dh += (lo - ta).max(0.0) / 60.0;
                mt.hot_awake_dh += (ta - hi).max(0.0) / 60.0;
                temps_use[r].push(ta);
            }
            if rt.asleep[m] {
                mt.asleep_h += 1.0 / 60.0;
                if let Some((sl, sh)) = cf.sleep_band {
                    mt.sleep_cold_dh += (sl - ta).max(0.0) / 60.0;
                    mt.sleep_hot_dh += (ta - sh).max(0.0) / 60.0;
                    if heat_recent {
                        mt.sleep_hot_heat_caused_dh += (ta - sh).max(0.0) / 60.0;
                    }
                }
                temps_sleep[r].push(ta);
            }
            if cold_run[r] == 21 {
                mt.v_cold_awake += 1;
            }
            if hot_run[r] == 30 {
                mt.v_hot_sleep += 1;
            }
        }
    }
    // ---- event-based metrics: arrivals and wakes
    for (pid, am) in &sc.arrivals {
        if *am < opts.burn_in_min || am + 60 >= sc.n {
            continue;
        }
        let Some(p) = sc.person(pid) else { continue };
        if !(*am..am + 60).all(|k| p.home[k]) {
            continue;
        }
        // the person's own room(s): rooms whose sleeper is this person, plus living
        for (r, rc) in cfg.rooms.iter().enumerate() {
            let mine = rc.sleeper.as_deref() == Some(pid.as_str()) || rc.shared;
            if !mine {
                continue;
            }
            // only evaluate if the room is actually used within 2 h after arrival
            if !(*am..(am + 120).min(sc.n)).any(|k| sc.rooms[r].in_use[k]) {
                continue;
            }
            let lo = comfort[r].band.0;
            metrics[r].n_arrivals += 1;
            let ttc = time_to(&trace, r, *am, lo, 180);
            if let Some(t) = ttc {
                metrics[r].ttc_arrival_min.push(t);
                if t > 30.0 {
                    metrics[r].v_slow_arrival += 1;
                }
            }
        }
    }
    for nt in &sc.nights {
        let Some(r) = cfg.room_index(&nt.room) else { continue };
        if nt.wake_min < opts.burn_in_min || nt.wake_min + 30 >= sc.n {
            continue;
        }
        let lo = comfort[r].band.0;
        metrics[r].n_wakes += 1;
        if let Some(t) = time_to(&trace, r, nt.wake_min, lo - 0.5, 180) {
            metrics[r].ttc_wake_min.push(t);
            if t > 15.0 {
                metrics[r].v_slow_wake += 1;
            }
        }
        // night commands: commands while asleep (count per night beyond 2)
        let n_cmd = cmd_times[r].iter().filter(|&&t| t >= sc.ts(nt.bed_min) && t < sc.ts(nt.wake_min)).count();
        if n_cmd > 2 {
            metrics[r].v_night_cmd += n_cmd - 2;
        }
    }
    // swings: > 2 controller changes within 2 h while someone awake uses the room
    for r in 0..nr {
        let ct = &cmd_times[r];
        let mut i = 0;
        let mut last_flag: i64 = i64::MIN;
        while i < ct.len() {
            let j = ct.partition_point(|&t| t < ct[i] + 7200);
            if j - i > 2 && ct[i] > last_flag {
                let mi = ((ct[i] - sc.t0) / 60).max(0) as usize;
                let mj = (((ct[j - 1] - sc.t0) / 60).max(0) as usize).min(sc.n - 1);
                if (mi..=mj).any(|k| sc.rooms[r].in_use[k]) && mi >= opts.burn_in_min {
                    metrics[r].v_swing += 1;
                    last_flag = ct[i] + 7200;
                }
            }
            i += 1;
        }
    }
    for r in 0..nr {
        metrics[r].mean_temp_in_use = crate::stats::mean(&temps_use[r]);
        metrics[r].mean_temp_asleep = crate::stats::mean(&temps_sleep[r]);
        if !metrics[r].min_gap_same_room_s.is_finite() {
            metrics[r].min_gap_same_room_s = f64::NAN;
        }
    }
    all_cmd_ts.sort();
    let min_between = all_cmd_ts.windows(2).map(|w| (w[1] - w[0]) as f64).fold(f64::INFINITY, f64::min);
    let mut max30 = 0;
    for ct in &cmd_times {
        for i in 0..ct.len() {
            let j = ct.partition_point(|&t| t < ct[i] + 1800);
            max30 = max30.max(j - i);
        }
    }
    let days = (sc.n.saturating_sub(opts.burn_in_min)) as f64 / 1440.0;
    let kwh: f64 = metrics.iter().map(|m| m.kwh).sum();
    let vt = [
        ("cold_awake", metrics.iter().map(|m| m.v_cold_awake).sum::<usize>()),
        ("slow_arrival", metrics.iter().map(|m| m.v_slow_arrival).sum()),
        ("slow_wake", metrics.iter().map(|m| m.v_slow_wake).sum()),
        ("hot_sleep", metrics.iter().map(|m| m.v_hot_sleep).sum()),
        ("swing", metrics.iter().map(|m| m.v_swing).sum()),
        ("night_cmd", metrics.iter().map(|m| m.v_night_cmd).sum()),
    ];
    let ttc_w: Vec<f64> = metrics.iter().flat_map(|m| m.ttc_wake_min.iter().copied()).collect();
    let ttc_a: Vec<f64> = metrics.iter().flat_map(|m| m.ttc_arrival_min.iter().copied()).collect();
    let res = SimResult {
        policy: pol.name(),
        scenario: sc.name.clone(),
        days,
        boiler_on_h: boiler_min as f64 / 60.0,
        kwh,
        gas_m3: kwh / cfg.assumptions.boiler_eff / cfg.assumptions.gas_kwh_per_m3,
        commands_per_day: metrics.iter().map(|m| m.commands).sum::<usize>() as f64 / days.max(1e-9),
        max_cmds_room_30min: max30,
        min_gap_between_rooms_s: if min_between.is_finite() { min_between } else { f64::NAN },
        violations: vt.iter().map(|v| v.1).sum(),
        violations_by_type: vt.iter().map(|(a, b)| (a.to_string(), *b)).collect(),
        cold_awake_dh: metrics.iter().map(|m| m.cold_awake_dh).sum(),
        sleep_dh: metrics.iter().map(|m| m.sleep_cold_dh + m.sleep_hot_heat_caused_dh).sum(),
        ttc_wake_p95: crate::stats::quantile(&ttc_w, 0.95),
        ttc_arrival_p95: crate::stats::quantile(&ttc_a, 0.95),
        reactions: metrics.iter().map(|m| m.reactions).sum(),
        raises_when_warm,
        rooms: metrics,
        extra: pol.extra_report(),
    };
    (res, if opts.record_trace { trace } else { None })
}

/// Minutes from m0 until the room temperature is >= level (requires a trace); capped.
fn time_to(tr: &Option<Trace>, r: usize, m0: usize, level: f64, cap: usize) -> Option<f64> {
    let t = tr.as_ref()?;
    let v = &t.ta[r];
    for k in 0..cap {
        if m0 + k >= v.len() {
            return None;
        }
        if v[m0 + k] as f64 >= level {
            return Some(k as f64);
        }
    }
    Some(cap as f64)
}

// ---------------------------------------------------------------------------
// Reference policies
// ---------------------------------------------------------------------------

/// Baseline: replay of the observed (manual) setpoints and away/off states.
pub struct Replay {
    last: Vec<Option<(f64, f64)>>,
}

impl Replay {
    pub fn new(nr: usize) -> Self {
        Replay { last: vec![None; nr] }
    }
}

impl Policy for Replay {
    fn name(&self) -> String {
        "baseline (observed manual setpoints)".into()
    }
    fn is_replay(&self) -> bool {
        true
    }
    fn step(&mut self, o: &Obs) -> Vec<Cmd> {
        let (Some(sp), Some(md)) = (&o.sc.hist_sp, &o.sc.hist_mode) else { return vec![] };
        let mut out = Vec::new();
        for r in 0..sp.len() {
            let (s, mo) = (sp[r][o.m], md[r][o.m]);
            if !s.is_finite() || !mo.is_finite() {
                continue;
            }
            if self.last[r] == Some((s, mo)) {
                continue;
            }
            self.last[r] = Some((s, mo));
            if mo == MODE_AWAY {
                if !o.dev[r].away {
                    out.push(Cmd { room: r, kind: CmdKind::AwayOn, sec: 0 });
                }
            } else {
                if o.dev[r].away {
                    out.push(Cmd { room: r, kind: CmdKind::AwayOff, sec: 0 });
                }
                if mo == MODE_HEAT {
                    out.push(Cmd { room: r, kind: CmdKind::SetTemp(s as i32), sec: 1 });
                }
            }
        }
        out
    }
}

/// Fixed clock schedule (no presence): day target from 06:30 to 23:00, night target otherwise.
/// Respects the bus rules (1 C steps, 30 min per room, 15 s spacing, quiet hours).
pub struct FixedSchedule {
    pub day: Vec<i32>,
    pub night: Vec<i32>,
    last_cmd: Vec<i64>,
}

impl FixedSchedule {
    pub fn new(day: Vec<i32>, night: Vec<i32>) -> Self {
        let n = day.len();
        FixedSchedule { day, night, last_cmd: vec![i64::MIN / 2; n] }
    }
}

impl Policy for FixedSchedule {
    fn name(&self) -> String {
        "fixed schedule (day/night, 1C steps)".into()
    }
    fn step(&mut self, o: &Obs) -> Vec<Cmd> {
        if !o.m.is_multiple_of(10) {
            return vec![];
        }
        if ha_thermal_core::safety::in_quiet_hours(o.ts) {
            return vec![];
        }
        let h = time::kst_hour(o.ts);
        let mut out = Vec::new();
        let mut sec = 0;
        for r in 0..self.day.len() {
            let tgt = if (6.5..23.0).contains(&h) { self.day[r] } else { self.night[r] };
            let d = o.dev[r];
            if d.away || !d.heat || d.sp == tgt || o.ts - self.last_cmd[r] < 1800 {
                sec += 15;
                continue;
            }
            let new = d.sp + if tgt > d.sp { 1 } else { -1 };
            out.push(Cmd { room: r, kind: CmdKind::SetTemp(new), sec });
            self.last_cmd[r] = o.ts + sec;
            sec += 35;
        }
        out
    }
}

/// Build the plant from fitted models.
pub fn plant_from_fit(models: Vec<Params>, rule: Rule) -> Plant {
    let sig_h = models.iter().map(|p| p.get(P::SigH)).collect();
    Plant { models, rule, sig_h }
}
