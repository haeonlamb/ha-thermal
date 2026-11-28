//! Closed-loop summer simulator: fitted room models + aircon thermostat + shared outdoor-unit
//! energy + the family's recorded use (replayed) + simulated reactions + the production
//! `CoolingPolicy` (5-min steps) + the command guard.
//!
//! Truth per Monte-Carlo draw: sleep windows (drawn around the summer priors), absences with the
//! aircon left on, arrivals after a house-wide absence (with a predicted time for AUTO
//! pre-cooling), plant/energy parameter draws and the meter scale factor.

use super::data::Hourly;
use super::model::{self, EnergyModel, Episode, RoomModel};
use ha_thermal_core::cooling::comfort::{CoolComfort, humidity_ratio, rh_from_ratio};
use ha_thermal_core::cooling::site::CoolingSiteCfg;
use ha_thermal_core::cooling::{AirconObs, CoolIntent, CoolRoomObs, CoolingObservation, CoolingParams, CoolingPolicy};
use ha_thermal_core::guard::{self, Command, CoolPermission, GuardCfg, GuardCtx, LiveDevice, Verdict};
use ha_thermal_core::policy::{ActivityObs, Delivery, Origin};
use ha_thermal_core::rng::Rng;
use ha_thermal_core::season::Mode;
use ha_thermal_core::time;
use serde::Serialize;

pub const SUB: usize = 12; // 5-min steps
const DT: f64 = 1.0 / SUB as f64;

/// PMV lookup (awake, summer clothing) on T x RH for still air and blowing air.
pub struct PmvTable {
    t0: f64,
    nt: usize,
    nrh: usize,
    still: Vec<f64>,
    blow: Vec<f64>,
}

impl PmvTable {
    pub fn new(c: &CoolComfort) -> Self {
        let (t0, nt, nrh) = (15.0, 101, 17); // 15..40 C by 0.25, RH 20..100 by 5
        let mut still = vec![0.0; nt * nrh];
        let mut blow = vec![0.0; nt * nrh];
        for i in 0..nt {
            for j in 0..nrh {
                let t = t0 + 0.25 * i as f64;
                let rh = 20.0 + 5.0 * j as f64;
                still[i * nrh + j] = c.pmv_awake(t, rh, c.v_still);
                blow[i * nrh + j] = c.pmv_awake(t, rh, c.v_cool);
            }
        }
        PmvTable { t0, nt, nrh, still, blow }
    }
    pub fn pmv(&self, t: f64, rh: f64, blowing: bool) -> f64 {
        let x = ((t - self.t0) / 0.25).clamp(0.0, (self.nt - 1) as f64 - 1e-9);
        let y = ((rh - 20.0) / 5.0).clamp(0.0, (self.nrh - 1) as f64 - 1e-9);
        let (i, j) = (x.floor() as usize, y.floor() as usize);
        let (fx, fy) = (x - i as f64, y - j as f64);
        let v = if blowing { &self.blow } else { &self.still };
        let g = |a: usize, b: usize| v[a * self.nrh + b];
        (1.0 - fx) * ((1.0 - fy) * g(i, j) + fy * g(i, j + 1)) + fx * ((1.0 - fy) * g(i + 1, j) + fy * g(i + 1, j + 1))
    }
}

#[derive(Debug, Clone)]
pub struct Variant {
    pub label: String,
    pub perm: Vec<CoolPermission>,
    pub params: CoolingParams,
    /// policy off entirely (the family's own use)
    pub baseline: bool,
}

/// One Monte-Carlo world.
#[derive(Debug, Clone)]
pub struct Draw {
    pub seed: u64,
    /// per room, per day index: (bed, wake) anchored hours of the sleeper (truth)
    pub sleep: Vec<Vec<(f64, f64)>>,
    /// house-wide absences [from, to) in substeps (aircon left as it was)
    pub away: Vec<(usize, usize)>,
    /// arrivals: (substep of return, predicted substep)
    pub arrivals: Vec<(usize, usize)>,
    pub pulldown_scale: Vec<f64>,
    pub gain_scale: Vec<f64>,
    pub energy_scale: f64,
    pub meter_k: f64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Noticeable {
    /// the policy switched an aircon on/off while someone was in the room
    pub unexpected_power: usize,
    /// > 2 policy commands within 2 h while the room is used
    pub swing: usize,
    /// > 1 policy command while asleep in one night (un-muted unit) or any in quiet hours
    pub night_noise: usize,
    /// too cold while asleep for >= 60 min with the setpoint below the person's (policy-caused)
    pub too_cold_sleep: usize,
    /// too warm while asleep for >= 60 min with the setpoint raised by the policy
    pub hot_sleep: usize,
    /// the simulated person undid a policy change because it got uncomfortable
    pub reactions: usize,
}

impl Noticeable {
    pub fn total(&self) -> usize {
        self.unexpected_power + self.swing + self.night_noise + self.too_cold_sleep + self.hot_sleep + self.reactions
    }
    fn add(&mut self, o: &Noticeable) {
        self.unexpected_power += o.unexpected_power;
        self.swing += o.swing;
        self.night_noise += o.night_noise;
        self.too_cold_sleep += o.too_cold_sleep;
        self.hot_sleep += o.hot_sleep;
        self.reactions += o.reactions;
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RoomOut {
    pub room: String,
    /// attributed outdoor-unit energy (kWh, true scale) per month (index = month - 1)
    pub kwh_month: [f64; 12],
    pub on_hours: f64,
    pub awake_discomfort: f64,
    pub sleep_discomfort: f64,
    pub awake_hours: f64,
    pub asleep_hours: f64,
    pub noticeable: Noticeable,
    pub commands: usize,
    pub commands_asleep: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SimOut {
    pub label: String,
    /// house aircon energy (kWh, true scale incl. standby and indoor fans) per month
    pub kwh_month: [f64; 12],
    /// metered-equivalent energy (model, before scale/standby) per month
    pub kwh_month_metered: [f64; 12],
    pub rooms: Vec<RoomOut>,
    pub guard_rejects: usize,
    pub guard_reasons: Vec<String>,
    pub days: f64,
}

impl SimOut {
    /// discomfort (K-h equivalent) per day: awake PMV-h / 0.33 + sleep K-h
    pub fn discomfort_per_day(&self, room: Option<usize>) -> f64 {
        let f = |r: &RoomOut| r.awake_discomfort / 0.33 + r.sleep_discomfort;
        let s: f64 = match room {
            Some(i) => f(&self.rooms[i]),
            None => self.rooms.iter().map(f).sum(),
        };
        s / self.days.max(1e-9)
    }
    pub fn noticeable(&self, room: Option<usize>) -> usize {
        match room {
            Some(i) => self.rooms[i].noticeable.total(),
            None => self.rooms.iter().map(|r| r.noticeable.total()).sum(),
        }
    }
}

pub struct World<'a> {
    pub h: &'a Hourly,
    pub rooms: &'a [RoomModel],
    pub energy: &'a EnergyModel,
    pub episodes: &'a [Episode],
    pub cc: &'a CoolingSiteCfg,
    pub pmv: &'a PmvTable,
    /// room index -> sleeper prior (bed, wake) anchored hours (policy's learned estimate)
    pub sleep_est: Vec<Option<(f64, f64)>>,
    pub muted: Vec<bool>,
    /// intake minus occupied-zone temperature per room
    pub offsets: Vec<f64>,
}

#[derive(Debug, Clone)]
struct Dev {
    mode: String,
    sp: f64,
    wf: bool,
    on_by_person: bool,
    on_since: Option<i64>,
    origin: Option<Origin>,
}

impl World<'_> {
    pub fn n_sub(&self) -> usize {
        self.h.n * SUB
    }
    fn day_of(&self, k: usize) -> usize {
        // "night day": the date of (ts - 14 h) relative to the first one
        let ts = self.h.ts(k / SUB) + ((k % SUB) as i64) * 300;
        (time::kst_day_index(ts - 14 * 3600) - time::kst_day_index(self.h.t0 - 14 * 3600)).max(0) as usize
    }

    /// Typical world: priors as truth, no unexpected absences, MAP parameters.
    pub fn typical(&self) -> Draw {
        self.draw(0, false)
    }

    pub fn draw(&self, seed: u64, random: bool) -> Draw {
        let mut rng = Rng::new(seed ^ 0xC001);
        let ndays = self.h.n / 24 + 2;
        let nr = self.h.rooms.len();
        let sleep = (0..nr)
            .map(|r| {
                (0..ndays)
                    .map(|_| match self.sleep_est[r] {
                        Some((b, w)) if random => {
                            let p = self.cc.sleep_priors.get(&self.h.rooms[r].id);
                            let (bs, ws) = p.map(|p| (p.bed.1, p.wake.1)).unwrap_or((self.cc.mc_bed_sd_h, 0.5));
                            let bb = b + bs * rng.normal().clamp(-2.5, 2.5);
                            let ww = (w + ws * rng.normal().clamp(-2.5, 2.5)).max(bb + 4.0);
                            (bb, ww)
                        }
                        Some(x) => x,
                        None => (f64::NAN, f64::NAN),
                    })
                    .collect()
            })
            .collect();
        let mut away = Vec::new();
        let mut arrivals = Vec::new();
        // arrivals: an evening episode start (17-23 h) with no aircon use anywhere in the 3 h
        // before = coming home; the house was empty for the 2 h before
        let mut starts: Vec<usize> = self.episodes.iter().map(|e| e.start).collect();
        starts.sort();
        starts.dedup();
        for &s in &starts {
            let hod = time::kst_hour(self.h.ts(s));
            if !(17.0..23.0).contains(&hod) || s < 3 {
                continue;
            }
            let busy = self.episodes.iter().any(|e| e.start < s && e.end > s.saturating_sub(3));
            if busy {
                continue;
            }
            let k = s * SUB;
            let pred = if random { (k as f64 + rng.normal() * 20.0 / 5.0).round().max(0.0) as usize } else { k };
            away.push((k.saturating_sub(2 * SUB), k));
            arrivals.push((k, pred));
        }
        if random {
            for e in self.episodes {
                let len = e.end - e.start;
                let hod = time::kst_hour(self.h.ts(e.start));
                if len >= 3 && (8.0..21.0).contains(&hod) && rng.uniform() < self.cc.p_leave_on {
                    let s = (e.start + 1) * SUB + rng.below((len - 1) * SUB);
                    let d = (self.cc.leave_on_h.0 + self.cc.leave_on_h.1 * rng.normal()).clamp(0.5, 4.0);
                    away.push((s, s + (d * SUB as f64) as usize));
                }
            }
        }
        let mut ps = Vec::new();
        let mut gs = Vec::new();
        for m in self.rooms {
            let sd_rel = |b: f64, se: f64| if b.abs() > 1e-9 { (se / b.abs()).min(0.3) } else { 0.0 };
            if random {
                ps.push(1.0 + sd_rel(m.c[4], m.se[4]) * rng.normal().clamp(-2.0, 2.0));
                gs.push(1.0 + sd_rel(m.c[2], m.se[2]).min(0.2) * rng.normal().clamp(-2.0, 2.0));
            } else {
                ps.push(1.0);
                gs.push(1.0);
            }
        }
        let e_rel = (self.energy.se[1] / self.energy.e[1]).abs().min(0.2);
        Draw {
            seed,
            sleep,
            away,
            arrivals,
            pulldown_scale: ps,
            gain_scale: gs,
            energy_scale: if random { 1.0 + e_rel * rng.normal().clamp(-2.0, 2.0) } else { 1.0 },
            meter_k: if random { self.cc.meter_k * (1.0 + self.cc.meter_k_sd * rng.normal().clamp(-2.0, 2.0)) } else { self.cc.meter_k },
        }
    }

    pub fn simulate(&self, v: &Variant, dr: &Draw) -> SimOut {
        let h = self.h;
        let nr = h.rooms.len();
        let ns = self.n_sub();
        let cmf = &self.cc.comfort;
        let gcfg = GuardCfg::default();
        let mut pol = CoolingPolicy::new(v.params.clone(), nr);
        // truth masks
        let mut home = vec![true; ns];
        for &(a, b) in &dr.away {
            for x in home.iter_mut().take(b.min(ns)).skip(a) {
                *x = false;
            }
        }
        let mut eta = vec![None; ns];
        for &(k, p) in &dr.arrivals {
            for (q, x) in eta.iter_mut().enumerate().take(k.min(ns)).skip(k.saturating_sub(2 * SUB)) {
                if q < k {
                    *x = Some(p);
                }
            }
        }
        // episodes by room: start/end substeps and setpoint
        let mut ep_start: Vec<Vec<Option<f64>>> = vec![vec![None; h.n + 1]; nr];
        let mut ep_end: Vec<Vec<bool>> = vec![vec![false; h.n + 1]; nr];
        let mut in_ep: Vec<Vec<Option<f64>>> = vec![vec![None; h.n]; nr];
        for e in self.episodes {
            ep_start[e.room][e.start] = Some(e.sp);
            ep_end[e.room][e.end.min(h.n)] = true;
            for i in e.start..e.end.min(h.n) {
                in_ep[e.room][i] = Some(e.sp);
            }
        }
        // state
        let mut temp: Vec<f64> = h.rooms.iter().map(|r| r.temp.iter().copied().find(|x| x.is_finite()).unwrap_or(26.0)).collect();
        let mut w: Vec<f64> = (0..nr).map(|r| humidity_ratio(temp[r], h.rooms[r].rh.iter().copied().find(|x| x.is_finite()).unwrap_or(60.0))).collect();
        let mut dev: Vec<Dev> = (0..nr).map(|_| Dev { mode: "off".into(), sp: 26.0, wf: false, on_by_person: false, on_since: None, origin: None }).collect();
        let mut person_ref: Vec<Option<f64>> = vec![None; nr];
        let mut out = SimOut {
            label: v.label.clone(),
            rooms: h.rooms.iter().map(|r| RoomOut { room: r.id.clone(), ..Default::default() }).collect(),
            days: h.n as f64 / 24.0,
            ..Default::default()
        };
        let mut last_dev_cmd: Vec<Option<i64>> = vec![None; nr];
        let mut last_bus: Option<i64> = None;
        let mut sent: Vec<i64> = Vec::new();
        let mut hot_run = vec![0usize; nr];
        let mut hot_sleep_run = vec![0usize; nr];
        let mut cold_sleep_run = vec![0usize; nr];
        let mut cmd_times: Vec<Vec<i64>> = vec![Vec::new(); nr];
        let mut night_cmds: Vec<(usize, usize)> = vec![(usize::MAX, 0); nr];
        let mut night_flag_hot = vec![usize::MAX; nr];
        let mut night_flag_cold = vec![usize::MAX; nr];
        let mut cap_acc = vec![0.0; nr];
        let mut on_acc = vec![0.0; nr];
        let mut wf_acc = vec![0.0; nr];
        let mut was_home = true;
        for k in 0..ns {
            let i = k / SUB;
            let ts = h.ts(i) + ((k % SUB) as i64) * 300;
            let hm = time::kst_hour(ts);
            let a_now = if hm >= 12.0 { hm } else { hm + 24.0 };
            let day = self.day_of(k);
            let t_out = h.t_out[i];
            let wo = humidity_ratio(t_out, h.rh_out[i]);
            // ---- person actions (recorded use)
            let first = k % SUB == 0;
            for r in 0..nr {
                dev[r].origin = None;
                if first && ep_end[r][i] && dev[r].mode != "off" && in_ep[r][i].is_none() {
                    dev[r].mode = "off".into();
                    dev[r].on_since = None;
                    dev[r].origin = Some(Origin::Human);
                    person_ref[r] = None;
                }
                if first && let Some(sp) = ep_start[r][i] {
                    if dev[r].mode == "off" {
                        dev[r] = Dev { mode: "cool".into(), sp, wf: false, on_by_person: true, on_since: Some(ts), origin: Some(Origin::Human) };
                    } else if (dev[r].sp - sp).abs() >= 0.5 {
                        dev[r].sp = sp;
                        dev[r].origin = Some(Origin::Human);
                    }
                    person_ref[r] = Some(sp);
                }
                // coming back to a room we switched off: the person switches it back on if warm
                if home[k]
                    && !was_home
                    && dev[r].mode == "off"
                    && let Some(sp) = in_ep[r][i]
                    && temp[r] > sp + 0.5
                {
                    dev[r] = Dev { mode: "cool".into(), sp, wf: false, on_by_person: true, on_since: Some(ts), origin: Some(Origin::Human) };
                    person_ref[r] = Some(sp);
                }
            }
            was_home = home[k];
            // ---- policy
            if !v.baseline {
                let obs = CoolingObservation {
                    ts,
                    t_out,
                    rh_out: h.rh_out[i],
                    cooling_season: true,
                    control_enabled: true,
                    persons: vec![],
                    arrival_eta: (0..nr).map(|_| eta[k].map(|p| h.ts(p / SUB) + ((p % SUB) as i64) * 300)).collect(),
                    rooms: (0..nr)
                        .map(|r| {
                            let in_room = in_ep[r][i].is_some() && home[k];
                            CoolRoomObs {
                                aircon: Some(AirconObs {
                                    available: true,
                                    hvac_mode: dev[r].mode.clone(),
                                    sp: Some(dev[r].sp),
                                    current: Some((temp[r] * 10.0).round() / 10.0),
                                    humidity: Some(rh_from_ratio(temp[r], w[r]).round()),
                                    fan_mode: None,
                                    preset: Some(if dev[r].wf { "windFree".into() } else { "none".into() }),
                                    on_by_person: dev[r].on_by_person,
                                    change_origin: dev[r].origin,
                                    on_since: dev[r].on_since,
                                    wind_free: Some(dev[r].wf),
                                }),
                                activity: ActivityObs { on_human: in_room, on_any: in_room, n_known: 1, ..Default::default() },
                                permission: v.perm[r],
                                sleep_window: self.sleep_est[r],
                                occupied: Some(home[k]),
                                sleeper_home: self.sleep_est[r].map(|_| home[k]),
                                has_wind_free: h.rooms[r].has_wind_free,
                                comfort_offset: self.offsets[r],
                            }
                        })
                        .collect(),
                };
                let (_, intents) = pol.step(&obs);
                let mut fb: Vec<(CoolIntent, Delivery)> = Vec::new();
                for it in intents {
                    let r = it.room;
                    let d = &dev[r];
                    let live = LiveDevice {
                        available: true,
                        mode: d.mode.clone(),
                        preset: Some(if d.wf { "windFree".into() } else { "none".into() }),
                        sp: Some(d.sp),
                        reading: Some(temp[r]),
                    };
                    let ctx = GuardCtx {
                        now: ts,
                        season: Mode::Cooling,
                        kill_switch_on: true,
                        safety_stop: false,
                        room_enabled: true,
                        cool_permission: v.perm[r],
                        last_device_cmd: last_dev_cmd[r],
                        last_bus_cmd: last_bus,
                        cmds_last_hour: sent.iter().filter(|t| **t > ts - 3600).count(),
                        hold_until: None,
                        other_device_active: false,
                        aircon_on_by_person: d.on_by_person,
                        target_since: None,
                    };
                    let verdict = guard::check(&gcfg, &it.cmd, &live, &ctx);
                    let ok = matches!(verdict, Verdict::Allow | Verdict::Wait { .. });
                    if !ok {
                        out.guard_rejects += 1;
                        if out.guard_reasons.len() < 20 {
                            out.guard_reasons.push(format!("{} {} {:?} {:?}", time::fmt_kst(ts), h.rooms[r].id, it.cmd, verdict));
                        }
                        fb.push((it, Delivery::Rejected(format!("{verdict:?}"))));
                        continue;
                    }
                    last_dev_cmd[r] = Some(ts);
                    last_bus = Some(ts);
                    sent.push(ts);
                    if sent.len() > 64 {
                        sent.drain(0..32);
                    }
                    let in_room = in_ep[r][i].is_some() && home[k];
                    let asleep = self.asleep(dr, r, day, a_now) && home[k];
                    match &it.cmd {
                        Command::AirconSetTemp { value } => dev[r].sp = *value as f64,
                        Command::AirconHvacMode { mode } => {
                            let was_on = dev[r].mode != "off";
                            let to_on = mode != "off";
                            if was_on != to_on && (in_room || asleep) {
                                out.rooms[r].noticeable.unexpected_power += 1;
                            }
                            if to_on && !was_on {
                                dev[r].on_by_person = false;
                                dev[r].on_since = Some(ts);
                            }
                            dev[r].mode = mode.clone();
                        }
                        Command::AirconPreset { preset } => dev[r].wf = preset == "windFree",
                        _ => {}
                    }
                    dev[r].origin = Some(Origin::Ours);
                    out.rooms[r].commands += 1;
                    cmd_times[r].push(ts);
                    if asleep {
                        out.rooms[r].commands_asleep += 1;
                        let (nd, c) = night_cmds[r];
                        let c = if nd == day { c + 1 } else { 1 };
                        night_cmds[r] = (day, c);
                        if c == 2 && !self.muted[r] {
                            out.rooms[r].noticeable.night_noise += 1;
                        }
                    }
                    fb.push((it, Delivery::Applied));
                }
                pol.feedback(&fb);
            }
            // ---- plant
            let mean_t: f64 = temp.iter().sum::<f64>() / nr as f64;
            let mut caps_k = vec![0.0; nr];
            for r in 0..nr {
                let m = &self.rooms[r];
                let oth = (mean_t * nr as f64 - temp[r]) / (nr as f64 - 1.0).max(1.0);
                let mut c = m.c.clone();
                c[2] *= dr.gain_scale[r];
                let c4 = m.c[4] * dr.pulldown_scale[r];
                c[4] = 0.0;
                let g = model::drift(&c, ts, temp[r], t_out, h.t_out_ema[i], h.sw[i], 0.0, oth);
                let d = dev[r].clone();
                let cooling = matches!(d.mode.as_str(), "cool" | "dry" | "auto");
                let fmax = if d.mode == "dry" {
                    0.6
                } else if d.wf {
                    0.45
                } else {
                    1.0
                };
                let mut f = 0.0;
                if cooling && c4 < 0.0 && temp[r] > d.sp - 0.7 {
                    f = ((g + 2.0 * (temp[r] - d.sp)) / (-c4)).clamp(0.0, fmax);
                }
                temp[r] += (g + c4 * f) * DT;
                temp[r] = temp[r].clamp(15.0, 40.0);
                let latent = if d.mode == "dry" { 1.5 } else { 1.0 };
                let dd = &m.d;
                w[r] += (dd[0] + dd[1] * (wo - w[r]) + dd[2] * f * latent) * DT;
                let wsat = humidity_ratio(temp[r], 98.0);
                w[r] = w[r].clamp(3.0, wsat);
                caps_k[r] = f * h.rooms[r].cap_full;
                cap_acc[r] += caps_k[r] * DT * if d.wf { 0.95 } else { 1.0 };
                if d.mode != "off" {
                    on_acc[r] += DT;
                }
                if d.wf {
                    wf_acc[r] += DT;
                }
                // ---- comfort and reactions (truth)
                // comfort is judged in the occupied zone, below the ceiling intake sensor
                let tz = temp[r] - self.offsets[r];
                let rh_z = rh_from_ratio(tz, w[r]);
                let blowing = cooling && f > 0.15 && !d.wf;
                let asleep = self.asleep(dr, r, day, a_now) && home[k];
                let in_room = in_ep[r][i].is_some() && home[k] && !asleep;
                let ro = &mut out.rooms[r];
                if in_room {
                    let p = self.pmv.pmv(tz, rh_z, blowing);
                    ro.awake_discomfort += (p.abs() - cmf.pmv_ok).max(0.0) * DT;
                    ro.awake_hours += DT;
                    let raised = person_ref[r].is_some_and(|x| d.sp > x + 0.5) && d.mode != "off";
                    hot_run[r] = if p > 1.0 && raised { hot_run[r] + 1 } else { 0 };
                    if hot_run[r] >= 4 {
                        // 20 min too warm after the policy raised it: the person sets it back
                        if let Some(x) = person_ref[r] {
                            dev[r].sp = x;
                            dev[r].origin = Some(Origin::Human);
                        }
                        ro.noticeable.reactions += 1;
                        hot_run[r] = 0;
                    }
                } else {
                    hot_run[r] = 0;
                }
                if asleep && self.sleep_est[r].is_some() {
                    ro.sleep_discomfort += cmf.sleep_discomfort(tz, rh_z, blowing) * DT;
                    ro.asleep_hours += DT;
                    let q = cmf.sleep_teq(tz, rh_z);
                    let raised = person_ref[r].is_some_and(|x| d.sp > x + 0.5) && d.mode != "off";
                    let lowered = person_ref[r].is_some_and(|x| d.sp < x - 0.5) && d.mode != "off";
                    hot_sleep_run[r] = if q > cmf.sleep_hi + 0.5 && raised { hot_sleep_run[r] + 1 } else { 0 };
                    cold_sleep_run[r] = if q < cmf.sleep_too_cold && lowered { cold_sleep_run[r] + 1 } else { 0 };
                    if hot_sleep_run[r] >= SUB && night_flag_hot[r] != day {
                        ro.noticeable.hot_sleep += 1;
                        night_flag_hot[r] = day;
                    }
                    if cold_sleep_run[r] >= SUB && night_flag_cold[r] != day {
                        ro.noticeable.too_cold_sleep += 1;
                        night_flag_cold[r] = day;
                    }
                } else {
                    hot_sleep_run[r] = 0;
                    cold_sleep_run[r] = 0;
                }
            }
            // ---- hourly energy
            if k % SUB == SUB - 1 {
                let caps: Vec<f64> = cap_acc.clone();
                let e_wh = model::energy_wh(&self.energy.e, &caps, t_out) * dr.energy_scale;
                let mo = h.month(i) as usize - 1;
                let sc: f64 = caps.iter().sum();
                out.kwh_month_metered[mo] += e_wh / 1000.0;
                let fans: f64 = on_acc.iter().sum::<f64>() * self.cc.indoor_fan_w;
                let true_wh = dr.meter_k * e_wh + self.cc.standby_w + fans;
                out.kwh_month[mo] += true_wh / 1000.0;
                for r in 0..nr {
                    let share = if sc > 0.0 { caps[r] / sc } else { 0.0 };
                    out.rooms[r].kwh_month[mo] += (dr.meter_k * e_wh * share + on_acc[r] * self.cc.indoor_fan_w) / 1000.0;
                    out.rooms[r].on_hours += on_acc[r];
                }
                cap_acc.iter_mut().for_each(|x| *x = 0.0);
                on_acc.iter_mut().for_each(|x| *x = 0.0);
                wf_acc.iter_mut().for_each(|x| *x = 0.0);
            }
        }
        // swings: > 2 commands to a room within 2 h
        for r in 0..nr {
            let ct = &cmd_times[r];
            let mut last_flag = i64::MIN;
            for a in 0..ct.len() {
                let b = ct.partition_point(|&t| t < ct[a] + 7200);
                if b - a > 2 && ct[a] > last_flag {
                    out.rooms[r].noticeable.swing += 1;
                    last_flag = ct[a] + 7200;
                }
            }
        }
        out
    }

    fn asleep(&self, dr: &Draw, r: usize, day: usize, a_now: f64) -> bool {
        let Some(&(b, w)) = dr.sleep.get(r).and_then(|v| v.get(day)) else { return false };
        b.is_finite() && a_now >= b && a_now < w
    }

    /// Sum of noticeable events over rooms.
    pub fn total_noticeable(o: &SimOut) -> Noticeable {
        let mut n = Noticeable::default();
        for r in &o.rooms {
            n.add(&r.noticeable);
        }
        n
    }
}
