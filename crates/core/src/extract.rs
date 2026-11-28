//! `extract`: load and clean recorder time series into an aligned 1-min table per room plus a
//! house table, and cache them as CSV under data/cache/.
//!
//! Cleaning rules
//! * Timestamps are unix UTC; KST is only used for presentation and time-of-day features.
//! * `unavailable`/`unknown` heater rows -> reading NaN; setpoint/mode are HELD because the
//!   Commax heating controller keeps regulating while HA is down.
//! * Recorder gaps (HA restarts, from `recorder_runs`) -> all sensor readings NaN inside the gap.
//! * The heater reading is the controller's own 1 C BCD value and is kept as an integer.
//! * Away = setpoint 10 (the preset_mode attribute can be ignored before `heater_preset_reliable_after`).
//! * Values are sampled by last-observation-carried-forward (HA records on change).

use crate::config::Config;
use crate::series::{Grid, Steps};
use crate::source::HistorySource;
use crate::stats;
use crate::weather::{self, Outdoor, OutdoorReport};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufWriter, Write};
use std::path::Path;

pub const MODE_OFF: f64 = 0.0;
pub const MODE_HEAT: f64 = 1.0;
pub const MODE_AWAY: f64 = 2.0;

#[derive(Debug, Clone, Default)]
pub struct RoomData {
    pub id: String,
    pub y_heater: Vec<f64>,
    pub sp: Vec<f64>,
    pub mode: Vec<f64>,
    pub y_fine: Vec<f64>,
    pub y_aux: Vec<f64>,
    pub rh_in: Vec<f64>,
    pub ac_on: Vec<f64>,
    pub activity: Vec<f64>,
    pub avail: Vec<f64>,
}

#[derive(Debug, Clone, Default)]
pub struct Dataset {
    pub grid: Grid,
    pub out: Outdoor,
    pub maint: Vec<f64>,
    pub presence_ids: Vec<String>,
    pub presence: Vec<Vec<f64>>,
    pub rooms: Vec<RoomData>,
    pub report: ExtractReport,
}

impl Default for Grid {
    fn default() -> Self {
        Grid { t0: 0, dt: 60, n: 0 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RoomCoverage {
    pub id: String,
    pub heater_rows: usize,
    pub heater_valid_frac: f64,
    pub fine_valid_frac: f64,
    pub median_fine_minus_heater: f64,
    pub p10_fine_minus_heater: f64,
    pub p90_fine_minus_heater: f64,
    pub median_aux_minus_heater: f64,
    pub frac_heat_mode: f64,
    pub frac_away: f64,
    pub frac_call_for_heat: f64,
    pub n_setpoint_rows_changed: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ExtractReport {
    pub db: String,
    pub t_start: String,
    pub t_end: String,
    pub n_minutes: usize,
    pub recorder_gaps: Vec<(String, String)>,
    pub rooms: Vec<RoomCoverage>,
    pub outdoor: OutdoorReport,
}

fn parse_num(s: &str) -> f64 {
    s.trim().parse::<f64>().unwrap_or(f64::NAN)
}

fn bool_state(s: &str) -> f64 {
    match s {
        "on" | "home" | "heat" | "cool" | "dry" | "fan_only" | "auto" | "heat_cool" => 1.0,
        "off" | "not_home" => 0.0,
        "unavailable" | "unknown" | "" => f64::NAN,
        _ => 0.0, // named zones (사무실, 센터, ...) => away from home
    }
}

struct HeaterSteps {
    reading: Steps,
    sp: Steps,
    mode: Steps,
    avail: Steps,
    rows: usize,
}

fn load_heater(db: &dyn HistorySource, entity: &str, preset_reliable_after: f64) -> Result<HeaterSteps> {
    let mut h = HeaterSteps { reading: Steps::default(), sp: Steps::default(), mode: Steps::default(), avail: Steps::default(), rows: 0 };
    for r in db.states(entity, true)? {
        h.rows += 1;
        let attrs: serde_json::Value = r.attrs.as_deref().and_then(|a| serde_json::from_str(a).ok()).unwrap_or(serde_json::Value::Null);
        let cur = attrs.get("current_temperature").and_then(|v| v.as_f64());
        let tgt = attrs.get("temperature").and_then(|v| v.as_f64());
        let preset = attrs.get("preset_mode").and_then(|v| v.as_str()).unwrap_or("");
        match r.state.as_str() {
            "heat" if cur.is_some() || tgt.is_some() => {
                h.reading.push(r.ts, cur.unwrap_or(f64::NAN));
                if let Some(t) = tgt {
                    let away = t <= 10.0 || (r.ts >= preset_reliable_after && preset == "away");
                    h.sp.push(r.ts, if away { 10.0 } else { t });
                    h.mode.push(r.ts, if away { MODE_AWAY } else { MODE_HEAT });
                }
                h.avail.push(r.ts, 1.0);
            }
            "off" => {
                h.reading.push(r.ts, cur.unwrap_or(f64::NAN));
                h.sp.push(r.ts, f64::NAN);
                h.mode.push(r.ts, MODE_OFF);
                h.avail.push(r.ts, 1.0);
            }
            _ => {
                // unavailable / unknown: reading unknown, controller state held
                h.reading.push(r.ts, f64::NAN);
                h.avail.push(r.ts, 0.0);
            }
        }
    }
    Ok(h)
}

fn load_numeric(db: &dyn HistorySource, entity: &str) -> Result<Steps> {
    let mut s = Steps::default();
    for r in db.states(entity, false)? {
        s.push(r.ts, parse_num(&r.state));
    }
    Ok(s)
}

fn load_bool(db: &dyn HistorySource, entity: &str) -> Result<Steps> {
    let mut s = Steps::default();
    for r in db.states(entity, false)? {
        s.push(r.ts, bool_state(&r.state));
    }
    Ok(s)
}

fn apply_gaps(v: &mut [f64], g: &Grid, gaps: &[(f64, f64)]) {
    for &(a, b) in gaps {
        for (i, x) in v.iter_mut().enumerate() {
            let t = g.t(i) as f64;
            if t > a && t < b {
                *x = f64::NAN;
            }
        }
    }
}

pub fn extract(db: &dyn HistorySource, cfg: &Config) -> Result<Dataset> {
    let (s0, s1) = db.states_range()?;
    // Start after the first heater row so all channels exist; end at the last state.
    let g = Grid::new(s0.ceil() as i64 + 3600, s1.floor() as i64, cfg.grid_s);
    // recorder gaps
    let runs = db.recorder_runs()?;
    let mut gaps = Vec::new();
    for w in runs.windows(2) {
        if let Some(end) = w[0].1
            && w[1].0 - end > 60.0
        {
            gaps.push((end, w[1].0));
        }
    }
    let mut ds = Dataset { grid: g, ..Default::default() };
    // maintenance windows
    let mr = cfg.maintenance_ranges();
    ds.maint = (0..g.n)
        .map(|i| {
            let t = g.t(i);
            if mr.iter().any(|&(a, b)| t >= a && t < b) { 1.0 } else { 0.0 }
        })
        .collect();
    // presence
    for p in &cfg.persons {
        let mut s = load_bool(db, &p.person_entity)?;
        // newer binary_sensor.<p>_presence takes over where it exists
        let b = load_bool(db, &p.presence_entity)?;
        for (t, v) in b.t.iter().zip(&b.v) {
            if v.is_finite() {
                s.push(*t, *v);
            }
        }
        ds.presence_ids.push(p.id.clone());
        ds.presence.push(s.sample(&g, None));
    }
    let mut any_ac = vec![0.0; g.n];
    let mut coverage = Vec::new();
    for rc in &cfg.rooms {
        let preset_after = cfg.heater_preset_reliable_after.as_deref().and_then(crate::time::parse_kst).map(|t| t as f64).unwrap_or(f64::NEG_INFINITY);
        let h = load_heater(db, &rc.heater, preset_after).with_context(|| rc.heater.clone())?;
        let mut rd = RoomData {
            id: rc.id.clone(),
            y_heater: h.reading.sample(&g, None),
            sp: h.sp.sample(&g, None),
            mode: h.mode.sample(&g, None),
            avail: h.avail.sample(&g, None),
            ..Default::default()
        };
        apply_gaps(&mut rd.y_heater, &g, &gaps);
        rd.y_fine = match &rc.fine_sensor {
            Some(e) => load_numeric(db, e)?.sample(&g, Some(12.0 * 3600.0)),
            None => vec![f64::NAN; g.n],
        };
        apply_gaps(&mut rd.y_fine, &g, &gaps);
        rd.y_aux = match &rc.aux_sensor {
            Some(e) => load_numeric(db, e)?.sample(&g, Some(6.0 * 3600.0)),
            None => vec![f64::NAN; g.n],
        };
        apply_gaps(&mut rd.y_aux, &g, &gaps);
        rd.rh_in = match &rc.humidity_sensor {
            Some(e) => load_numeric(db, e)?.sample(&g, Some(12.0 * 3600.0)),
            None => vec![f64::NAN; g.n],
        };
        rd.ac_on = match &rc.aircon {
            Some(e) => load_bool(db, e)?.sample(&g, None),
            None => vec![0.0; g.n],
        };
        for (a, v) in any_ac.iter_mut().zip(&rd.ac_on) {
            if *v > 0.5 {
                *a = 1.0;
            }
        }
        // activity: 1 if any entity on, 0 if all known entities off
        let acts: Vec<Vec<f64>> = rc.activity.iter().map(|e| load_bool(db, &e.entity).map(|s| s.sample(&g, None))).collect::<Result<_>>()?;
        rd.activity = (0..g.n)
            .map(|i| {
                let mut known = false;
                for a in &acts {
                    if a[i] > 0.5 {
                        return 1.0;
                    }
                    if a[i].is_finite() {
                        known = true;
                    }
                }
                if known { 0.0 } else { f64::NAN }
            })
            .collect();
        // coverage report
        let diffs: Vec<f64> = (0..g.n).filter(|&i| rd.y_fine[i].is_finite() && rd.y_heater[i].is_finite()).map(|i| rd.y_fine[i] - rd.y_heater[i]).collect();
        let adiffs: Vec<f64> = (0..g.n).filter(|&i| rd.y_aux[i].is_finite() && rd.y_heater[i].is_finite()).map(|i| rd.y_aux[i] - rd.y_heater[i]).collect();
        let nh = rd.mode.iter().filter(|m| **m == MODE_HEAT).count();
        let na = rd.mode.iter().filter(|m| **m == MODE_AWAY).count();
        let call = (0..g.n).filter(|&i| rd.mode[i] == MODE_HEAT && rd.y_heater[i] < rd.sp[i]).count();
        let mut nchg = 0;
        for w in h.sp.v.windows(2) {
            if w[0] != w[1] && w[1].is_finite() {
                nchg += 1;
            }
        }
        coverage.push(RoomCoverage {
            id: rc.id.clone(),
            heater_rows: h.rows,
            heater_valid_frac: rd.y_heater.iter().filter(|x| x.is_finite()).count() as f64 / g.n as f64,
            fine_valid_frac: rd.y_fine.iter().filter(|x| x.is_finite()).count() as f64 / g.n as f64,
            median_fine_minus_heater: stats::median(&diffs),
            p10_fine_minus_heater: stats::quantile(&diffs, 0.1),
            p90_fine_minus_heater: stats::quantile(&diffs, 0.9),
            median_aux_minus_heater: stats::median(&adiffs),
            frac_heat_mode: nh as f64 / g.n as f64,
            frac_away: na as f64 / g.n as f64,
            frac_call_for_heat: call as f64 / nh.max(1) as f64,
            n_setpoint_rows_changed: nchg,
        });
        ds.rooms.push(rd);
    }
    let (out, orep) = weather::build_outdoor(db, cfg, &g, &any_ac)?;
    ds.out = out;
    ds.report = ExtractReport {
        db: cfg.db_path.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default(),
        t_start: crate::time::fmt_kst(g.t0),
        t_end: crate::time::fmt_kst(g.t(g.n - 1)),
        n_minutes: g.n,
        recorder_gaps: gaps.iter().map(|&(a, b)| (crate::time::fmt_kst(a as i64), crate::time::fmt_kst(b as i64))).collect(),
        rooms: coverage,
        outdoor: orep,
    };
    Ok(ds)
}

// ---------------------------------------------------------------------------
// CSV cache
// ---------------------------------------------------------------------------

fn fmtv(v: f64) -> String {
    if v.is_finite() {
        let s = format!("{v:.4}");
        let s = s.trim_end_matches('0').trim_end_matches('.').to_string();
        if s.is_empty() || s == "-" { "0".into() } else { s }
    } else {
        String::new()
    }
}

pub fn write_csv(path: &Path, names: &[&str], ts: &[i64], cols: &[&Vec<f64>]) -> Result<()> {
    let f = std::fs::File::create(path).with_context(|| path.display().to_string())?;
    let mut w = BufWriter::new(f);
    write!(w, "ts,kst")?;
    for n in names {
        write!(w, ",{n}")?;
    }
    writeln!(w)?;
    for (i, t) in ts.iter().enumerate() {
        write!(w, "{t},{}", crate::time::fmt_kst(*t))?;
        for c in cols {
            write!(w, ",{}", fmtv(c[i]))?;
        }
        writeln!(w)?;
    }
    Ok(())
}

pub fn read_csv(path: &Path) -> Result<(Vec<i64>, Vec<String>, Vec<Vec<f64>>)> {
    let f = std::fs::File::open(path).with_context(|| path.display().to_string())?;
    let mut lines = std::io::BufReader::new(f).lines();
    let header = lines.next().context("empty csv")??;
    let names: Vec<String> = header.split(',').skip(2).map(|s| s.to_string()).collect();
    let mut ts = Vec::new();
    let mut cols = vec![Vec::new(); names.len()];
    for line in lines {
        let line = line?;
        let mut it = line.split(',');
        ts.push(it.next().unwrap_or("0").parse::<i64>()?);
        it.next();
        for c in cols.iter_mut() {
            let v = it.next().unwrap_or("");
            c.push(if v.is_empty() { f64::NAN } else { v.parse::<f64>().unwrap_or(f64::NAN) });
        }
    }
    Ok((ts, names, cols))
}

const HOUSE_COLS: [&str; 12] = ["t_out", "rh_out", "wind_ms", "wind_dir", "cloud", "ghi", "ghi_proxy", "elev", "t_metno", "t_om", "t_unit", "maint"];
const ROOM_COLS: [&str; 9] = ["y_heater", "sp", "mode", "y_fine", "y_aux", "rh_in", "ac_on", "activity", "avail"];

pub fn save(ds: &Dataset, cfg: &Config) -> Result<()> {
    cfg.ensure_dirs()?;
    let dir = cfg.cache_dir();
    let ts = ds.grid.times();
    let o = &ds.out;
    let mut names: Vec<String> = HOUSE_COLS.iter().map(|s| s.to_string()).collect();
    let mut cols: Vec<&Vec<f64>> =
        vec![&o.t_out, &o.rh, &o.wind_ms, &o.wind_dir, &o.cloud, &o.ghi, &o.ghi_proxy, &o.elev, &o.t_metno, &o.t_om, &o.t_unit, &ds.maint];
    for (id, p) in ds.presence_ids.iter().zip(&ds.presence) {
        names.push(format!("pres_{id}"));
        cols.push(p);
    }
    let nref: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
    write_csv(&dir.join("house.csv"), &nref, &ts, &cols)?;
    for r in &ds.rooms {
        let cols: Vec<&Vec<f64>> = vec![&r.y_heater, &r.sp, &r.mode, &r.y_fine, &r.y_aux, &r.rh_in, &r.ac_on, &r.activity, &r.avail];
        write_csv(&dir.join(format!("room_{}.csv", r.id)), &ROOM_COLS, &ts, &cols)?;
    }
    let meta = serde_json::json!({
        "grid": ds.grid,
        "rooms": ds.rooms.iter().map(|r| r.id.clone()).collect::<Vec<_>>(),
        "presence": ds.presence_ids,
        "report": ds.report,
    });
    std::fs::write(dir.join("meta.json"), serde_json::to_string_pretty(&meta)?)?;
    Ok(())
}

pub fn load(cfg: &Config) -> Result<Dataset> {
    let dir = cfg.cache_dir();
    let meta: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("meta.json")).context("run `ha-thermal extract` first")?)?;
    let grid: Grid = serde_json::from_value(meta["grid"].clone())?;
    let report: ExtractReport = serde_json::from_value(meta["report"].clone()).unwrap_or_default();
    let (_, names, cols) = read_csv(&dir.join("house.csv"))?;
    let get = |n: &str| -> Vec<f64> { names.iter().position(|x| x == n).map(|i| cols[i].clone()).unwrap_or_else(|| vec![f64::NAN; grid.n]) };
    let out = Outdoor {
        t_out: get("t_out"),
        rh: get("rh_out"),
        wind_ms: get("wind_ms"),
        wind_dir: get("wind_dir"),
        cloud: get("cloud"),
        ghi: get("ghi"),
        ghi_proxy: get("ghi_proxy"),
        elev: get("elev"),
        t_metno: get("t_metno"),
        t_om: get("t_om"),
        t_unit: get("t_unit"),
    };
    let mut ds = Dataset { grid, maint: get("maint"), out, report, ..Default::default() };
    for n in &names {
        if let Some(id) = n.strip_prefix("pres_") {
            ds.presence_ids.push(id.to_string());
            ds.presence.push(get(n));
        }
    }
    let ids: Vec<String> = serde_json::from_value(meta["rooms"].clone())?;
    for id in ids {
        let (_, rn, rc) = read_csv(&dir.join(format!("room_{id}.csv")))?;
        let g = |n: &str| -> Vec<f64> { rn.iter().position(|x| x == n).map(|i| rc[i].clone()).unwrap_or_else(|| vec![f64::NAN; grid.n]) };
        ds.rooms.push(RoomData {
            id: id.clone(),
            y_heater: g("y_heater"),
            sp: g("sp"),
            mode: g("mode"),
            y_fine: g("y_fine"),
            y_aux: g("y_aux"),
            rh_in: g("rh_in"),
            ac_on: g("ac_on"),
            activity: g("activity"),
            avail: g("avail"),
        });
    }
    Ok(ds)
}

impl Dataset {
    pub fn room(&self, id: &str) -> Option<&RoomData> {
        self.rooms.iter().find(|r| r.id == id)
    }
    pub fn presence_of(&self, id: &str) -> Option<&Vec<f64>> {
        self.presence_ids.iter().position(|p| p == id).map(|i| &self.presence[i])
    }
}
