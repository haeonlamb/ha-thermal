//! Read-only access to a Home Assistant recorder SQLite snapshot.

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, params};
use std::path::Path;

pub use ha_thermal_core::source::{HistorySource, StatRow, StateRow};

pub struct Db {
    conn: std::sync::Mutex<Connection>,
}

fn opt(v: Option<f64>) -> f64 {
    v.unwrap_or(f64::NAN)
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .with_context(|| format!("opening {} read-only", path.display()))?;
        conn.execute_batch("PRAGMA query_only = 1;")?;
        Ok(Db { conn: std::sync::Mutex::new(conn) })
    }

    /// All state rows of an entity ordered by last_updated_ts.
    pub fn states(&self, entity_id: &str, with_attrs: bool) -> Result<Vec<StateRow>> {
        let sql = if with_attrs {
            "SELECT s.last_updated_ts, s.state, COALESCE(a.shared_attrs, s.attributes)
             FROM states s JOIN states_meta m ON m.metadata_id = s.metadata_id
             LEFT JOIN state_attributes a ON a.attributes_id = s.attributes_id
             WHERE m.entity_id = ?1 ORDER BY s.last_updated_ts"
        } else {
            "SELECT s.last_updated_ts, s.state, NULL
             FROM states s JOIN states_meta m ON m.metadata_id = s.metadata_id
             WHERE m.entity_id = ?1 ORDER BY s.last_updated_ts"
        };
        let conn = self.conn.lock().unwrap();
        let mut st = conn.prepare_cached(sql)?;
        let rows = st
            .query_map(params![entity_id], |r| {
                Ok(StateRow {
                    ts: r.get::<_, Option<f64>>(0)?.unwrap_or(f64::NAN),
                    state: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    attrs: r.get::<_, Option<String>>(2)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().filter(|r| r.ts.is_finite()).collect())
    }

    /// Hourly long-term statistics for a statistic id.
    pub fn statistics(&self, statistic_id: &str) -> Result<Vec<StatRow>> {
        let conn = self.conn.lock().unwrap();
        let mut st = conn.prepare_cached(
            "SELECT s.start_ts, s.mean, s.min, s.max, s.state, s.sum
             FROM statistics s JOIN statistics_meta m ON m.id = s.metadata_id
             WHERE m.statistic_id = ?1 ORDER BY s.start_ts",
        )?;
        let rows = st
            .query_map(params![statistic_id], |r| {
                Ok(StatRow {
                    start_ts: r.get::<_, Option<f64>>(0)?.unwrap_or(f64::NAN) as i64,
                    mean: opt(r.get(1)?),
                    min: opt(r.get(2)?),
                    max: opt(r.get(3)?),
                    state: opt(r.get(4)?),
                    sum: opt(r.get(5)?),
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Recorder runs as (start_ts, end_ts) in unix seconds (end = None for the open run).
    pub fn recorder_runs(&self) -> Result<Vec<(f64, Option<f64>)>> {
        let conn = self.conn.lock().unwrap();
        let mut st = conn.prepare(
            "SELECT CAST(strftime('%s', start) AS REAL) + (julianday(start) - julianday(strftime('%Y-%m-%d %H:%M:%S', start))) * 86400.0,
                    CASE WHEN end IS NULL THEN NULL ELSE CAST(strftime('%s', end) AS REAL) END
             FROM recorder_runs ORDER BY start",
        )?;
        let rows = st.query_map([], |r| Ok((r.get::<_, f64>(0)?, r.get::<_, Option<f64>>(1)?)))?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Time range covered by the states table.
    pub fn states_range(&self) -> Result<(f64, f64)> {
        let conn = self.conn.lock().unwrap();
        let r = conn.query_row("SELECT MIN(last_updated_ts), MAX(last_updated_ts) FROM states", [], |r| Ok((r.get::<_, f64>(0)?, r.get::<_, f64>(1)?)))?;
        Ok(r)
    }
}

impl HistorySource for Db {
    fn states(&self, entity_id: &str, with_attrs: bool) -> Result<Vec<StateRow>> {
        Db::states(self, entity_id, with_attrs)
    }
    fn statistics(&self, statistic_id: &str) -> Result<Vec<StatRow>> {
        Db::statistics(self, statistic_id)
    }
    fn recorder_runs(&self) -> Result<Vec<(f64, Option<f64>)>> {
        Db::recorder_runs(self)
    }
    fn states_range(&self) -> Result<(f64, f64)> {
        Db::states_range(self)
    }
}

// rusqlite::Connection is Send but not Sync; the analysis code only reads from one thread at a
// time through a shared reference, guarded by the mutex below.
