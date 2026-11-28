//! Drives the production policy (`ha_thermal_core::policy::heating`) inside the simulator.
//!
//! The simulator's view (`sim::Obs`) is translated into the same `Observation` the service builds
//! from live Home Assistant states; the policy's intents become simulator commands. The command
//! guard is evaluated on every intent with the simulated live state; with `enforce_guard` the
//! guard's verdict is applied (production), otherwise only counted (legacy parity runs).

use crate::household::Scenario;
use crate::sim::{Cmd, CmdKind, Obs, Policy};
use ha_thermal_core::config::Config;
use ha_thermal_core::guard::{self, Command, GuardCfg, GuardCtx, LiveDevice, Verdict};
use ha_thermal_core::policy::heating::{HeatingParams, HeatingPolicy, PolicyLayout};
use ha_thermal_core::policy::{ActivityObs, Delivery, HeaterObs, Intent, IntentKind, Observation, PersonObs, Presence, RoomObs};
use ha_thermal_core::season::Mode;

pub struct CoreHeating {
    pub pol: HeatingPolicy,
    pub label: String,
    pub enforce_guard: bool,
    pub guard_cfg: GuardCfg,
    /// guard verdicts that were not Allow: (ts, room, reason)
    pub guard_rejects: Vec<(i64, usize, String)>,
    last_sent: Vec<Option<i64>>,
    last_bus: Option<i64>,
    sent_ts: Vec<i64>,
    // activity edge tracking for the robust learner
    prev_on_human: Vec<bool>,
    on_since: Vec<Option<i64>>,
    last_wake_on: Vec<Option<i64>>,
    pending: Vec<Intent>,
}

impl CoreHeating {
    pub fn new(p: &HeatingParams, label: &str, cfg: &Config, seed_nights: &[crate::household::Night], seed_t0: i64) -> Self {
        let layout = PolicyLayout::from_config(cfg);
        let nr = layout.rooms.len();
        let mut pol = HeatingPolicy::new(p.clone(), layout);
        let seeds: Vec<(usize, i64, i64, bool)> = seed_nights
            .iter()
            .filter(|n| !n.imputed)
            .filter_map(|n| Some((cfg.room_index(&n.room)?, seed_t0 + n.bed_min as i64 * 60, seed_t0 + n.wake_min as i64 * 60, n.weekend)))
            .collect();
        pol.seed_nights(&seeds);
        CoreHeating {
            pol,
            label: label.into(),
            enforce_guard: false,
            guard_cfg: GuardCfg { lazy_margin: p.lazy_margin, ..Default::default() },
            guard_rejects: vec![],
            last_sent: vec![None; nr],
            last_bus: None,
            sent_ts: vec![],
            prev_on_human: vec![false; nr],
            on_since: vec![None; nr],
            last_wake_on: vec![None; nr],
            pending: vec![],
        }
    }

    pub fn observation(&mut self, o: &Obs) -> Observation {
        let sc: &Scenario = o.sc;
        let m = o.m;
        let persons = o
            .cfg
            .persons
            .iter()
            .map(|pc| {
                let v = sc.person(&pc.id).map(|p| p.obs[m]).unwrap_or(2);
                PersonObs {
                    state: match v {
                        1 => Presence::Home,
                        0 => Presence::Away,
                        _ => Presence::Unknown,
                    },
                    trusted: !sc.untrusted.contains(&pc.id),
                }
            })
            .collect();
        let rooms = (0..o.dev.len())
            .map(|r| {
                let rt = &sc.rooms[r];
                let d = o.dev[r];
                let on_any = rt.act[m];
                let on_human = rt.act[m] && !rt.act_auto[m];
                if on_human && !self.prev_on_human[r] {
                    self.on_since[r] = Some(o.ts);
                    self.last_wake_on[r] = Some(o.ts);
                }
                if !on_human {
                    self.on_since[r] = None;
                }
                self.prev_on_human[r] = on_human;
                RoomObs {
                    heater: Some(HeaterObs { heat: d.heat, away: d.away, sp: d.reported_sp(), sp_raw: d.sp }),
                    reading: o.reading[r],
                    activity: ActivityObs {
                        on_any,
                        on_human,
                        auto_only: rt.act_auto[m],
                        last_on_any: None,
                        last_on_human: None,
                        last_wake_on: self.last_wake_on[r],
                        on_since_human: self.on_since[r],
                        n_known: 1,
                    },
                    aircon_on: false,
                    sp_origin: None,
                    enabled: true,
                }
            })
            .collect();
        Observation { ts: o.ts, t_out: o.t_out, wind_kmh: o.wind_kmh, heating_season: sc.heating_season, control_enabled: true, persons, rooms }
    }

    fn guard_check(&mut self, o: &Obs, it: &Intent) -> Verdict {
        let r = it.room;
        let d = o.dev[r];
        let live = LiveDevice {
            available: true,
            mode: if d.heat { "heat".into() } else { "off".into() },
            preset: Some(if d.away { "away".into() } else { "none".into() }),
            sp: Some(d.reported_sp() as f64),
            reading: o.reading[r].map(|v| v as f64),
        };
        let now = it.ts + it.sec;
        let hour_ago = now - 3600;
        let ctx = GuardCtx {
            now,
            season: if o.sc.heating_season { Mode::Heating } else { Mode::Neutral },
            kill_switch_on: true,
            safety_stop: false,
            room_enabled: true,
            last_device_cmd: self.last_sent[r],
            last_bus_cmd: self.last_bus,
            cmds_last_hour: self.sent_ts.iter().filter(|t| **t > hour_ago).count(),
            hold_until: None,
            target_since: it.target_since,
            ..Default::default()
        };
        let cmd = match it.kind {
            IntentKind::SetTemp(v) => Command::HeaterSetTemp { value: v },
            IntentKind::AwayOn => Command::HeaterAwayOn,
            IntentKind::AwayOff => Command::HeaterAwayOff,
        };
        let mut g = self.guard_cfg.clone();
        // the simulator does not model the hourly circuit breaker
        g.max_per_hour = usize::MAX;
        guard::check(&g, &cmd, &live, &ctx)
    }
}

impl Policy for CoreHeating {
    fn name(&self) -> String {
        self.label.clone()
    }

    fn step(&mut self, o: &Obs) -> Vec<Cmd> {
        let obs = self.observation(o);
        let (_, intents) = self.pol.step(&obs);
        let mut out = Vec::new();
        self.pending.clear();
        for it in intents {
            let v = self.guard_check(o, &it);
            let allowed = matches!(v, Verdict::Allow);
            if !allowed {
                let why = match &v {
                    Verdict::Reject { why } => why.clone(),
                    Verdict::Wait { seconds } => format!("bus_wait_{seconds}s"),
                    Verdict::Allow => unreachable!(),
                };
                self.guard_rejects.push((it.ts + it.sec, it.room, why));
                if self.enforce_guard {
                    continue;
                }
            }
            let t = it.ts + it.sec;
            self.last_sent[it.room] = Some(t);
            self.last_bus = Some(t);
            self.sent_ts.push(t);
            if self.sent_ts.len() > 64 {
                self.sent_ts.drain(0..32);
            }
            out.push(Cmd {
                room: it.room,
                kind: match it.kind {
                    IntentKind::SetTemp(v) => CmdKind::SetTemp(v),
                    IntentKind::AwayOn => CmdKind::AwayOn,
                    IntentKind::AwayOff => CmdKind::AwayOff,
                },
                sec: it.sec,
            });
            self.pending.push(it);
        }
        out
    }

    fn after(&mut self, o: &Obs, executed: &[(Cmd, bool)]) {
        let fb: Vec<(Intent, Delivery)> = executed
            .iter()
            .filter_map(|(c, ok)| {
                let it = self.pending.iter().find(|i| i.room == c.room && i.sec == c.sec)?;
                Some((it.clone(), if *ok { Delivery::Applied } else { Delivery::Unverified }))
            })
            .collect();
        self.pol.feedback(o.ts, &fb);
    }

    fn extra_report(&self) -> serde_json::Value {
        let mut v = self.pol.learned_summary();
        v["guard_rejects"] = serde_json::json!(self.guard_rejects.len());
        v["guard_reject_reasons"] = serde_json::json!(
            self.guard_rejects
                .iter()
                .take(20)
                .map(|(t, r, w)| format!("{} {} {}", ha_thermal_core::time::fmt_kst(*t), self.pol.layout.rooms[*r].id, w))
                .collect::<Vec<_>>()
        );
        v
    }
}
