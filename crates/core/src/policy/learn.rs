//! Learners: per-room sleep onset / wake (robust rolling quantiles, weekday vs weekend nights)
//! and per-person arrival times.
//!
//! Sleep (the rule set validated in the HA package, now in one place):
//! * onset = the moment the room's (human) activity ended, recorded once the room has been
//!   quiet >= `onset_quiet_min`, the shared room quiet >= `shared_quiet_min`, the sleeper is
//!   home (trusted) and the activity ended between `onset_from_h` and `onset_to_h` (anchored
//!   hours, > 24 = after midnight);
//! * a recorded onset is retracted if continuous activity of >= `retract_on_min` resumes more
//!   than 30 min after it (reading, back to the PC ...);
//! * wake = first wake-signal activity between `wake_from_h` and `wake_to_h` at least
//!   `wake_min_after_onset_h` after the onset;
//! * automation-caused activity never counts (the caller only passes human activity);
//! * estimate = quantile of the last `window` values of the same night type that lie within
//!   +-`outlier_h` of their median (>= `min_samples`, else the prior), blended with the prior
//!   weight, clamped to sane bounds.

use crate::stats;
use crate::time;
use serde::{Deserialize, Serialize};

/// Settings of the robust sleep learner (see the module docs).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SleepLearnCfg {
    /// Values kept per room, kind (onset / wake) and night type.
    pub window: usize,
    /// Values needed (after outlier removal) before the learned estimate replaces the prior.
    pub min_samples: usize,
    /// Values further than this from the median are ignored (hours).
    pub outlier_h: f64,
    /// Quantile of the kept onsets used as the bed estimate.
    pub onset_q: f64,
    /// Quantile of the kept wake times used as the wake estimate (early quantile = warm in time).
    pub wake_q: f64,
    /// The room must have been quiet this long before an onset is recorded (minutes).
    pub onset_quiet_min: f64,
    /// The shared room (living room) must have been quiet this long (minutes).
    pub shared_quiet_min: f64,
    /// Earliest onset (anchored decimal hours, > 24 = after midnight).
    pub onset_from_h: f64,
    /// Latest onset (anchored decimal hours).
    pub onset_to_h: f64,
    /// Continuous activity this long after an onset retracts it (minutes).
    pub retract_on_min: f64,
    /// Earliest wake time (decimal hours).
    pub wake_from_h: f64,
    /// Latest wake time (decimal hours).
    pub wake_to_h: f64,
    /// A wake must come at least this long after the onset (hours).
    pub wake_min_after_onset_h: f64,
    /// A wake is recorded only if the wake-signal activity started within this many minutes.
    pub wake_fresh_min: f64,
    /// Bounds of the bed estimate (anchored decimal hours).
    pub onset_clamp: (f64, f64),
    /// Bounds of the wake estimate (decimal hours).
    pub wake_clamp: (f64, f64),
}

impl Default for SleepLearnCfg {
    fn default() -> Self {
        SleepLearnCfg {
            window: 7,
            min_samples: 3,
            outlier_h: 1.5,
            onset_q: 0.5,
            wake_q: 0.2,
            onset_quiet_min: 30.0,
            shared_quiet_min: 20.0,
            onset_from_h: 19.0,
            onset_to_h: 27.5,
            retract_on_min: 20.0,
            wake_from_h: 4.0,
            wake_to_h: 13.0,
            wake_min_after_onset_h: 2.0,
            wake_fresh_min: 20.0,
            onset_clamp: (21.5, 26.5),
            wake_clamp: (5.0, 10.0),
        }
    }
}

/// Night type of a timestamp: the night belongs to the date of (ts - 14 h); Friday and Saturday
/// nights are "weekend" nights (the following morning is a day off).
pub fn night_of(ts: i64) -> (i64, bool) {
    let t = ts - 14 * 3600;
    let day = time::kst_day_index(t);
    let wd = time::kst_weekday(t);
    (day, wd == 4 || wd == 5)
}

/// Learned sleep values of one room.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SleepRecord {
    /// onsets (anchored hours) for weekday / weekend nights, most recent last
    pub onset_wd: Vec<f64>,
    /// Onsets of weekend (Fri/Sat) nights, anchored hours, most recent last.
    pub onset_we: Vec<f64>,
    /// Wake times after weekday nights (decimal hours), most recent last.
    pub wake_wd: Vec<f64>,
    /// Wake times after weekend nights (decimal hours), most recent last.
    pub wake_we: Vec<f64>,
    /// night id of the last recorded onset / wake and the onset value
    pub last_onset_night: Option<i64>,
    /// Value of the last recorded onset (anchored hours).
    pub last_onset_val: f64,
    /// Night id of the last recorded wake.
    pub last_wake_night: Option<i64>,
    /// full history (ts, kind, value) for the UI distributions (bounded)
    #[serde(default)]
    pub events: Vec<(i64, String, f64)>,
}

/// A bed or wake estimate.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Estimate {
    /// anchored hours (onset > 24 = after midnight; wake in 0..24)
    pub value: f64,
    /// Values used (after outlier removal).
    pub n: usize,
    /// At least `min_samples` values: the estimate is learned, otherwise the prior.
    pub learned: bool,
}

/// Inputs for one learner update (minutes; NaN-free).
#[derive(Debug, Clone, Copy)]
pub struct SleepInput {
    /// Time of the update (unix seconds).
    pub ts: i64,
    /// sleeper home and trusted
    pub present: bool,
    /// Activity entities of the room with a known state.
    pub n_known: usize,
    /// minutes since the room's human activity was last on (0 = on now)
    pub quiet_min: f64,
    /// minutes since the shared room's human activity was last on
    pub shared_quiet_min: f64,
    /// minutes the current continuous human activity has been on (0 = off)
    pub on_age_min: f64,
    /// minutes since the most recent wake-signal on-transition (999 = none)
    pub wake_fresh_min: f64,
}

impl SleepRecord {
    fn lists(&mut self, weekend: bool) -> (&mut Vec<f64>, &mut Vec<f64>) {
        if weekend { (&mut self.onset_we, &mut self.wake_we) } else { (&mut self.onset_wd, &mut self.wake_wd) }
    }

    fn log(&mut self, ts: i64, kind: &str, v: f64) {
        self.events.push((ts, kind.to_string(), v));
        let n = self.events.len();
        if n > 400 {
            self.events.drain(0..n - 400);
        }
    }

    /// One update. Returns a short log line when something was recorded.
    pub fn update(&mut self, c: &SleepLearnCfg, x: &SleepInput) -> Option<String> {
        let hm = time::kst_hour(x.ts);
        let a_now = if hm >= 12.0 { hm } else { hm + 24.0 };
        let (night, weekend) = night_of(x.ts);
        let cand = a_now - x.quiet_min / 60.0;
        let do_add = x.present
            && x.n_known > 0
            && x.quiet_min >= c.onset_quiet_min
            && x.shared_quiet_min >= c.shared_quiet_min
            && (c.onset_from_h..=c.onset_to_h).contains(&cand)
            && a_now <= c.onset_to_h + 1.0
            && self.last_onset_night != Some(night);
        let n_ons = if weekend { self.onset_we.len() } else { self.onset_wd.len() };
        let do_retract = self.last_onset_night == Some(night)
            && x.on_age_min >= c.retract_on_min
            && (a_now - self.last_onset_val) > 0.5
            && a_now <= c.onset_to_h + 1.0
            && n_ons > 0;
        let do_wake = x.present
            && (c.wake_from_h..=c.wake_to_h).contains(&hm)
            && self.last_onset_night == Some(night)
            && self.last_wake_night != Some(night)
            && x.wake_fresh_min <= c.wake_fresh_min
            && (hm + 24.0 - self.last_onset_val) >= c.wake_min_after_onset_h;
        let w = c.window.max(1);
        if do_add {
            let v = (cand * 100.0).round() / 100.0;
            let (ons, _) = self.lists(weekend);
            ons.push(v);
            let k = ons.len().saturating_sub(w);
            ons.drain(0..k);
            self.last_onset_night = Some(night);
            self.last_onset_val = v;
            self.log(x.ts, "onset", v);
            return Some(format!("onset {}", time::fmt_hhmm(v * 60.0)));
        }
        if do_retract {
            let (ons, _) = self.lists(weekend);
            ons.pop();
            self.last_onset_night = None;
            self.log(x.ts, "retract", a_now);
            return Some("onset retracted (activity resumed)".into());
        }
        if do_wake {
            let v = ((hm - x.wake_fresh_min / 60.0).max(c.wake_from_h) * 100.0).round() / 100.0;
            let (_, wks) = self.lists(weekend);
            wks.push(v);
            let k = wks.len().saturating_sub(w);
            wks.drain(0..k);
            self.last_wake_night = Some(night);
            self.log(x.ts, "wake", v);
            return Some(format!("wake {}", time::fmt_hhmm(v * 60.0)));
        }
        None
    }

    /// Seed from reconstructed history (anchored bed hours, wake hours, weekend-night flag).
    pub fn seed(&mut self, c: &SleepLearnCfg, nights: &[(f64, f64, bool)]) {
        for &(b, wk, we) in nights {
            let (ons, wks) = self.lists(we);
            ons.push((b * 100.0).round() / 100.0);
            wks.push((wk * 100.0).round() / 100.0);
        }
        let w = c.window.max(1);
        for v in [&mut self.onset_wd, &mut self.onset_we, &mut self.wake_wd, &mut self.wake_we] {
            let k = v.len().saturating_sub(w);
            v.drain(0..k);
        }
    }

    /// Bed (`onset`) or wake estimate for a night type, blended with the prior at weight `prior_w` and clamped.
    pub fn estimate(&self, c: &SleepLearnCfg, weekend: bool, onset: bool, prior: f64, prior_w: f64) -> Estimate {
        let obs = match (onset, weekend) {
            (true, false) => &self.onset_wd,
            (true, true) => &self.onset_we,
            (false, false) => &self.wake_wd,
            (false, true) => &self.wake_we,
        };
        let mut s: Vec<f64> = obs.iter().copied().filter(|v| v.is_finite() && *v > 0.0).collect();
        s.sort_by(|a, b| a.total_cmp(b));
        let (q, (lo, hi)) = if onset { (c.onset_q, c.onset_clamp) } else { (c.wake_q, c.wake_clamp) };
        let med = if s.is_empty() { prior } else { stats::quantile_sorted(&s, 0.5) };
        let kept: Vec<f64> = s.iter().copied().filter(|v| (*v - med).abs() <= c.outlier_h).collect();
        let learned = kept.len() >= c.min_samples;
        let qv = if learned { stats::quantile_sorted(&kept, q) } else { prior };
        let est = ((1.0 - prior_w) * qv + prior_w * prior).clamp(lo, hi);
        Estimate { value: est, n: kept.len(), learned }
    }
}

// ---------------------------------------------------------------------------
// Arrival learner
// ---------------------------------------------------------------------------

/// Settings of the arrival learner.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ArrivalCfg {
    /// Arrivals kept per day type.
    pub window: usize,
    /// a return counts as an arrival only after being away at least this long (h)
    pub min_away_h: f64,
    /// Arrivals needed before an estimate is reported.
    pub min_samples: usize,
}

impl Default for ArrivalCfg {
    fn default() -> Self {
        ArrivalCfg { window: 14, min_away_h: 2.0, min_samples: 3 }
    }
}

/// Learned arrival times of one person.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ArrivalRecord {
    /// Weekday arrivals (decimal KST hours), most recent last.
    pub weekday: Vec<f64>,
    /// Weekend arrivals (decimal KST hours), most recent last.
    pub weekend: Vec<f64>,
    /// Start of the current absence (unix seconds).
    pub away_since: Option<i64>,
    /// Last trusted state fed (true = home).
    pub last_state: Option<bool>,
    /// Recorded arrivals (unix seconds, decimal hour) for the UI, bounded.
    #[serde(default)]
    pub events: Vec<(i64, f64)>,
}

/// Arrival time distribution of one person for one day type.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ArrivalEstimate {
    /// Median arrival (decimal hours).
    pub median: f64,
    /// 20th percentile (decimal hours).
    pub p20: f64,
    /// 80th percentile (decimal hours).
    pub p80: f64,
    /// Arrivals used.
    pub n: usize,
}

impl ArrivalRecord {
    /// Feed the trusted presence of one person; records arrivals.
    pub fn update(&mut self, c: &ArrivalCfg, ts: i64, home: Option<bool>) -> Option<f64> {
        let h = home?;
        let mut out = None;
        match (self.last_state, h) {
            (Some(true), false) | (None, false) => {
                if self.away_since.is_none() {
                    self.away_since = Some(ts);
                }
            }
            (Some(false), true) => {
                if let Some(a) = self.away_since
                    && (ts - a) as f64 >= c.min_away_h * 3600.0
                {
                    let hm = time::kst_hour(ts);
                    let v = (hm * 100.0).round() / 100.0;
                    let l = if time::is_weekend_kst(ts) { &mut self.weekend } else { &mut self.weekday };
                    l.push(v);
                    let k = l.len().saturating_sub(c.window.max(1));
                    l.drain(0..k);
                    self.events.push((ts, v));
                    let n = self.events.len();
                    if n > 200 {
                        self.events.drain(0..n - 200);
                    }
                    out = Some(v);
                }
                self.away_since = None;
            }
            _ => {}
        }
        self.last_state = Some(h);
        out
    }

    /// Arrival estimate for weekdays or weekends, None until `min_samples` arrivals are known.
    pub fn estimate(&self, c: &ArrivalCfg, weekend: bool) -> Option<ArrivalEstimate> {
        let v = if weekend { &self.weekend } else { &self.weekday };
        if v.len() < c.min_samples {
            return None;
        }
        Some(ArrivalEstimate { median: stats::quantile(v, 0.5), p20: stats::quantile(v, 0.2), p80: stats::quantile(v, 0.8), n: v.len() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> i64 {
        time::parse_kst(s).unwrap()
    }

    fn inp(t: i64, quiet: f64) -> SleepInput {
        SleepInput { ts: t, present: true, n_known: 1, quiet_min: quiet, shared_quiet_min: 60.0, on_age_min: 0.0, wake_fresh_min: 999.0 }
    }

    #[test]
    fn onset_recorded_once_per_night_and_retracted_on_resume() {
        let c = SleepLearnCfg::default();
        let mut r = SleepRecord::default();
        // light off at 23:30 (Tuesday night), quiet 30 min at 00:00
        let t = ts("2026-11-25 00:00");
        assert!(r.update(&c, &inp(t, 30.0)).is_some());
        assert_eq!(r.onset_wd.len(), 1);
        assert!((r.onset_wd[0] - 23.5).abs() < 0.01);
        // the same night does not add twice
        assert!(r.update(&c, &inp(t + 600, 40.0)).is_none());
        // reading resumes at 00:40 for 20 min -> retract at 01:00
        let mut x = inp(t + 3600, 0.0);
        x.on_age_min = 20.0;
        assert!(r.update(&c, &x).unwrap().contains("retract"));
        assert!(r.onset_wd.is_empty());
        // and a new onset can be recorded later the same night
        assert!(r.update(&c, &inp(t + 3 * 3600, 35.0)).is_some());
    }

    #[test]
    fn wake_requires_onset_and_two_hours() {
        let c = SleepLearnCfg::default();
        let mut r = SleepRecord::default();
        r.update(&c, &inp(ts("2026-11-25 00:00"), 30.0));
        let mut x = inp(ts("2026-11-25 06:50"), 0.0);
        x.wake_fresh_min = 5.0;
        let s = r.update(&c, &x).unwrap();
        assert!(s.starts_with("wake"));
        assert!((r.wake_wd[0] - (6.0 + 45.0 / 60.0)).abs() < 0.01);
        // automation wake lights are not passed by the caller; a second wake the same night is ignored
        assert!(r.update(&c, &x).is_none());
    }

    #[test]
    fn estimate_is_robust_to_outliers_and_uses_prior() {
        let c = SleepLearnCfg::default();
        let mut r = SleepRecord::default();
        assert!(!r.estimate(&c, false, true, 23.0, 0.0).learned);
        r.onset_wd = vec![23.5, 23.6, 23.4, 27.0, 23.7];
        let e = r.estimate(&c, false, true, 23.0, 0.0);
        assert!(e.learned);
        assert_eq!(e.n, 4, "the 03:00 outlier is dropped");
        assert!((e.value - 23.55).abs() < 1e-9);
        let e2 = r.estimate(&c, false, true, 23.0, 0.5);
        assert!((e2.value - (0.5 * 23.55 + 0.5 * 23.0)).abs() < 1e-9);
        // clamps
        r.wake_wd = vec![11.0, 11.5, 12.0];
        assert_eq!(r.estimate(&c, false, false, 7.0, 0.0).value, 10.0);
    }

    #[test]
    fn weekend_nights_are_friday_and_saturday() {
        assert!(!night_of(ts("2026-11-27 00:30")).1, "Thursday night");
        assert!(night_of(ts("2026-11-28 00:30")).1, "Friday night");
        assert!(night_of(ts("2026-11-28 23:30")).1, "Saturday night");
        assert!(!night_of(ts("2026-11-29 23:30")).1, "Sunday night");
    }

    #[test]
    fn arrivals_after_long_absence_only() {
        let c = ArrivalCfg::default();
        let mut a = ArrivalRecord::default();
        let t0 = ts("2026-11-24 09:00");
        a.update(&c, t0, Some(true));
        a.update(&c, t0 + 60, Some(false));
        assert!(a.update(&c, t0 + 1800, Some(true)).is_none(), "30 min errand");
        a.update(&c, t0 + 3600, Some(false));
        let v = a.update(&c, t0 + 12 * 3600, Some(true)).unwrap();
        assert!((v - 21.0).abs() < 0.01);
        a.update(&c, t0 + 12 * 3600 + 60, None);
        assert_eq!(a.weekday.len(), 1);
    }
}
