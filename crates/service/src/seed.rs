//! First-start seeding from the recorder: replay the production sleep learner and the arrival
//! learner over the fetched history, and back-fill the UI timeline.

use crate::timeline::Sample;
use ha_thermal_core::config::Config;
use ha_thermal_core::extract::{Dataset, MODE_AWAY};
use ha_thermal_core::policy::learn::{ArrivalCfg, ArrivalRecord, SleepInput, SleepLearnCfg, SleepRecord};
use ha_thermal_sim::household;

/// What the first-start replay learned.
pub struct SeedData {
    /// Sleep records per room (None for non-sleeping rooms).
    pub sleep: Vec<Option<SleepRecord>>,
    /// Arrival records per person.
    pub arrivals: Vec<ArrivalRecord>,
    /// Back-filled 5-minute samples per room.
    pub timeline: Vec<Vec<Sample>>,
    /// Days of history used.
    pub days: f64,
}

/// Per-room activity bookkeeping of the replay (minute indices).
#[derive(Default, Clone)]
struct Activity {
    human_prev: bool,
    last_on: Option<usize>,
    on_since: Option<usize>,
    last_wake: Option<usize>,
}

impl Activity {
    fn update(&mut self, m: usize, human: bool) {
        if human {
            if !self.human_prev {
                self.on_since = Some(m);
                self.last_wake = Some(m);
            }
            self.last_on = Some(m);
        } else {
            self.on_since = None;
        }
        self.human_prev = human;
    }

    fn quiet_min(&self, m: usize) -> f64 {
        self.last_on.map_or(999.0, |l| (m - l) as f64)
    }
}

/// Replay the learners over a dataset and build the timeline back-fill.
pub fn build(cfg: &Config, ds: &Dataset, slc: &SleepLearnCfg, ac: &ArrivalCfg, sleep_rooms: &[bool]) -> SeedData {
    let sc = household::from_history(ds, cfg);
    let n = ds.grid.n;
    let shared = cfg.rooms.iter().position(|r| r.shared);
    let mut act: Vec<Activity> = vec![Activity::default(); sc.rooms.len()];
    let mut recs: Vec<Option<SleepRecord>> = (0..cfg.rooms.len()).map(|r| sleep_rooms.get(r).copied().unwrap_or(false).then(SleepRecord::default)).collect();
    let at = |v: &[bool], m: usize| v.get(m).copied().unwrap_or(false);
    for m in 0..n {
        let ts = ds.grid.t(m);
        for (a, room) in act.iter_mut().zip(&sc.rooms) {
            a.update(m, at(&room.act, m) && !at(&room.act_auto, m));
        }
        let shared_quiet = |r: usize| shared.filter(|s| *s != r).and_then(|s| act.get(s)).map_or(999.0, |a| a.quiet_min(m));
        for (r, (rec, rc)) in recs.iter_mut().zip(&cfg.rooms).enumerate() {
            let (Some(rec), Some(a)) = (rec.as_mut(), act.get(r)) else { continue };
            let present = rc.sleeper.as_ref().and_then(|p| sc.person(p)).is_some_and(|p| p.obs.get(m) == Some(&1));
            let x = SleepInput {
                ts,
                present,
                n_known: 1,
                quiet_min: a.quiet_min(m),
                shared_quiet_min: shared_quiet(r),
                on_age_min: a.on_since.map(|s| (m - s) as f64).unwrap_or(0.0),
                wake_fresh_min: a.last_wake.map(|s| (m - s) as f64).unwrap_or(999.0),
            };
            rec.update(slc, &x);
        }
    }
    let arrivals = cfg
        .persons
        .iter()
        .map(|p| {
            let mut a = ArrivalRecord::default();
            if let Some(tl) = sc.person(&p.id) {
                for (m, obs) in tl.obs.iter().enumerate().take(n) {
                    let v = match obs {
                        1 => Some(true),
                        0 => Some(false),
                        _ => None,
                    };
                    a.update(ac, ds.grid.t(m), v);
                }
            }
            a
        })
        .collect();
    let from = ds.grid.t(n.saturating_sub(1)) - 72 * 3600;
    let f = |v: Option<&f64>| v.copied().filter(|v| v.is_finite()).map(|v| v as f32);
    let timeline = ds
        .rooms
        .iter()
        .map(|rd| {
            (0..n)
                .filter(|&m| ds.grid.t(m) >= from && ds.grid.t(m) % 300 == 0)
                .map(|m| Sample {
                    ts: ds.grid.t(m),
                    reading: f(rd.y_heater.get(m)),
                    fine: f(rd.y_fine.get(m)),
                    setpoint: f(rd.sp.get(m)),
                    target: None,
                    outdoor: f(ds.out.t_out.get(m)),
                    away: rd.mode.get(m) == Some(&MODE_AWAY),
                    ..Default::default()
                })
                .collect()
        })
        .collect();
    SeedData { sleep: recs, arrivals, timeline, days: n as f64 / 1440.0 }
}
