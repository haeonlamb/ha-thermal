//! Rolling 5-minute history per room for the UI charts (kept 72 h, persisted every 30 min,
//! back-filled from the recorder on first start).

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

/// One 5-minute sample of a room.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Sample {
    /// Time (unix seconds).
    pub ts: i64,
    /// Thermostat reading (°C).
    pub reading: Option<f32>,
    /// 0.1 °C room sensor (°C).
    pub fine: Option<f32>,
    /// Heater setpoint (°C).
    pub setpoint: Option<f32>,
    /// Controller target (°C).
    pub target: Option<f32>,
    /// Outdoor temperature (°C).
    pub outdoor: Option<f32>,
    /// The room was in a sleep stage.
    pub asleep: bool,
    /// The heater was in away.
    pub away: bool,
    /// A manual hold was active.
    pub hold: bool,
    /// The room's people were away.
    pub absent: bool,
}

/// A command marker on the chart.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CmdMark {
    /// When (unix seconds).
    pub ts: i64,
    /// Room index.
    pub room: usize,
    /// Command label.
    pub label: String,
    /// Applied.
    pub ok: bool,
    /// Only decided (dry-run).
    pub dry_run: bool,
}

/// Per-room sample rings and command markers.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Timeline {
    /// Sampling step (seconds).
    pub step_s: i64,
    /// Samples per room, oldest first.
    pub rooms: Vec<VecDeque<Sample>>,
    /// Command markers, oldest first.
    pub commands: VecDeque<CmdMark>,
    /// Time of the last sample (unix seconds).
    pub last_sample: i64,
}

/// History kept (seconds).
pub const KEEP_S: i64 = 72 * 3600;

impl Timeline {
    /// An empty timeline.
    pub fn new(n_rooms: usize) -> Timeline {
        Timeline { step_s: 300, rooms: vec![VecDeque::new(); n_rooms], commands: VecDeque::new(), last_sample: 0 }
    }

    /// Whether a new sample is due.
    pub fn due(&self, now: i64) -> bool {
        now.div_euclid(self.step_s) != self.last_sample.div_euclid(self.step_s)
    }

    /// Append one sample per room and drop old ones.
    pub fn push(&mut self, now: i64, samples: Vec<Sample>) {
        self.last_sample = now;
        for (r, s) in samples.into_iter().enumerate() {
            if let Some(q) = self.rooms.get_mut(r) {
                q.push_back(s);
                while q.front().is_some_and(|x| x.ts < now - KEEP_S) {
                    q.pop_front();
                }
            }
        }
    }

    /// Add a command marker.
    pub fn mark(&mut self, m: CmdMark) {
        let now = m.ts;
        self.commands.push_back(m);
        while self.commands.front().is_some_and(|x| x.ts < now - KEEP_S) {
            self.commands.pop_front();
        }
    }

    /// Insert back-filled samples older than what we have (sorted by time).
    pub fn backfill(&mut self, r: usize, mut v: Vec<Sample>) {
        let Some(q) = self.rooms.get_mut(r) else { return };
        let first = q.front().map(|s| s.ts).unwrap_or(i64::MAX);
        v.retain(|s| s.ts < first);
        for s in v.into_iter().rev() {
            q.push_front(s);
        }
    }

    /// JSON for `api/timeline`.
    pub fn json(&self, r: usize, from: i64, now: i64) -> serde_json::Value {
        let q = self.rooms.get(r).cloned().unwrap_or_default();
        let pts: Vec<&Sample> = q.iter().filter(|s| s.ts >= from).collect();
        let col = |f: fn(&Sample) -> Option<f32>| pts.iter().map(|s| f(s)).collect::<Vec<_>>();
        let mut bands: Vec<serde_json::Value> = Vec::new();
        for (kind, f) in [("sleep", (|s: &Sample| s.asleep) as fn(&Sample) -> bool), ("away", |s| s.away), ("hold", |s| s.hold), ("absent", |s| s.absent)] {
            let mut start: Option<i64> = None;
            let mut last = 0;
            for s in &pts {
                match (f(s), start) {
                    (true, None) => start = Some(s.ts),
                    (false, Some(a)) => {
                        bands.push(serde_json::json!({"from": a, "to": s.ts, "kind": kind}));
                        start = None;
                    }
                    _ => {}
                }
                last = s.ts;
            }
            if let Some(a) = start {
                bands.push(serde_json::json!({"from": a, "to": last, "kind": kind}));
            }
        }
        // quiet hours (no commands, `core::safety`) for every night in the window
        let day0 = ha_thermal_core::time::kst_day_index(from);
        let day1 = ha_thermal_core::time::kst_day_index(now);
        for d in day0..=day1 {
            let mid = ha_thermal_core::time::kst_midnight_of_day(d);
            let hour = |h: f64| mid + (h * 3600.0) as i64;
            let (a, b) = (hour(ha_thermal_core::safety::QUIET_FROM_H), hour(ha_thermal_core::safety::QUIET_TO_H));
            if b > from && a < now {
                bands.push(serde_json::json!({"from": a.max(from), "to": b.min(now), "kind": "quiet"}));
            }
        }
        let cmds: Vec<serde_json::Value> = self
            .commands
            .iter()
            .filter(|c| c.room == r && c.ts >= from)
            .map(|c| serde_json::json!({"ts": c.ts, "label": c.label, "ok": c.ok, "dry_run": c.dry_run}))
            .collect();
        serde_json::json!({
            "from": from, "to": now, "now": now, "step_s": self.step_s,
            "t": pts.iter().map(|s| s.ts).collect::<Vec<_>>(),
            "reading": col(|s| s.reading), "fine": col(|s| s.fine), "setpoint": col(|s| s.setpoint),
            "target": col(|s| s.target), "outdoor": col(|s| s.outdoor),
            "bands": bands, "commands": cmds,
        })
    }
}
