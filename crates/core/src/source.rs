//! Read-only access to Home Assistant history, independent of where it comes from.
//!
//! The analysis code (extract, weather, capacity) only needs three things from the recorder:
//! state rows per entity, hourly long-term statistics per statistic id, and the recorder runs
//! (to blank HA restarts). The CLI implements this over a SQLite snapshot; the add-on service
//! implements it over the HA WebSocket API (`history/history_during_period`,
//! `recorder/statistics_during_period`).

#![warn(missing_docs)]

use anyhow::Result;

/// One recorded state of an entity.
#[derive(Debug, Clone)]
pub struct StateRow {
    /// unix seconds (last_updated)
    pub ts: f64,
    /// State string as recorded (e.g. "heat", "on", "21.5", "unavailable").
    pub state: String,
    /// JSON object of the attributes (None when not requested / not available)
    pub attrs: Option<String>,
}

/// One hourly long-term statistics row (NaN where the statistic has no such column).
#[derive(Debug, Clone, Default)]
pub struct StatRow {
    /// Start of the hour, unix seconds.
    pub start_ts: i64,
    /// Hourly mean.
    pub mean: f64,
    /// Hourly minimum.
    pub min: f64,
    /// Hourly maximum.
    pub max: f64,
    /// Last state of the hour (counters).
    pub state: f64,
    /// Cumulative sum at the end of the hour (energy meters).
    pub sum: f64,
}

/// Where recorder history comes from (SQLite snapshot, WebSocket fetch, tests).
pub trait HistorySource: Sync {
    /// All state rows of an entity ordered by time.
    fn states(&self, entity_id: &str, with_attrs: bool) -> Result<Vec<StateRow>>;
    /// Hourly long-term statistics for a statistic id ordered by start.
    fn statistics(&self, statistic_id: &str) -> Result<Vec<StatRow>>;
    /// Recorder runs as (start, end) unix seconds; end None = open run. Empty = unknown.
    fn recorder_runs(&self) -> Result<Vec<(f64, Option<f64>)>>;
    /// Time range covered by the state history.
    fn states_range(&self) -> Result<(f64, f64)>;
}

/// In-memory history (used by the service after a WebSocket fetch, and by tests).
#[derive(Debug, Default, Clone)]
pub struct MemHistory {
    /// State rows per entity id, ordered by time.
    pub states: std::collections::HashMap<String, Vec<StateRow>>,
    /// Hourly statistics per statistic id, ordered by start.
    pub stats: std::collections::HashMap<String, Vec<StatRow>>,
    /// Recorder runs (start, end) in unix seconds; empty = unknown (no gaps blanked).
    pub runs: Vec<(f64, Option<f64>)>,
    /// Covered time range (unix seconds); `(0, 0)` = derive from the state rows.
    pub range: (f64, f64),
}

impl HistorySource for MemHistory {
    fn states(&self, entity_id: &str, with_attrs: bool) -> Result<Vec<StateRow>> {
        let mut v = self.states.get(entity_id).cloned().unwrap_or_default();
        if !with_attrs {
            for r in v.iter_mut() {
                r.attrs = None;
            }
        }
        Ok(v)
    }
    fn statistics(&self, statistic_id: &str) -> Result<Vec<StatRow>> {
        Ok(self.stats.get(statistic_id).cloned().unwrap_or_default())
    }
    fn recorder_runs(&self) -> Result<Vec<(f64, Option<f64>)>> {
        Ok(self.runs.clone())
    }
    fn states_range(&self) -> Result<(f64, f64)> {
        if self.range.1 > self.range.0 {
            return Ok(self.range);
        }
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for v in self.states.values() {
            for r in v {
                lo = lo.min(r.ts);
                hi = hi.max(r.ts);
            }
        }
        if !lo.is_finite() {
            anyhow::bail!("empty history");
        }
        Ok((lo, hi))
    }
}
