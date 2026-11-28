//! The monthly refit pipeline on a real recorder snapshot: history -> extraction -> per-room
//! hold-out refit -> optimiser. Needs private data: `HA_THERMAL_PRIVATE=<dir> cargo test -- --ignored`.

use ha_thermal_core::config::Config;
use ha_thermal_core::source::{MemHistory, StateRow};
use ha_thermal_service::refit::{self, history_entities};
use ha_thermal_service::settings::RefitCfg;
use ha_thermal_sim::scenarios::StoredModels;
use std::path::PathBuf;

fn load(db: &rusqlite::Connection, entity: &str, attrs: bool) -> Vec<StateRow> {
    let sql = "SELECT s.last_updated_ts, s.state, COALESCE(a.shared_attrs, s.attributes) FROM states s JOIN states_meta m ON m.metadata_id = s.metadata_id \
               LEFT JOIN state_attributes a ON a.attributes_id = s.attributes_id WHERE m.entity_id = ?1 ORDER BY s.last_updated_ts";
    let mut st = db.prepare(sql).unwrap();
    st.query_map([entity], |r| {
        Ok(StateRow {
            ts: r.get::<_, Option<f64>>(0)?.unwrap_or(f64::NAN),
            state: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            attrs: if attrs { r.get(2)? } else { None },
        })
    })
    .unwrap()
    .filter_map(|x| x.ok())
    .filter(|x| x.ts.is_finite())
    .collect()
}

#[test]
#[ignore = "needs private household data"]
fn refit_pipeline_runs_on_the_snapshot() {
    let root = PathBuf::from(std::env::var("HA_THERMAL_PRIVATE").expect("HA_THERMAL_PRIVATE must point to the private data"));
    let cfg = Config::load(Some(&root.join("config.json"))).unwrap();
    let db = rusqlite::Connection::open_with_flags(&cfg.db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let (with_attrs, plain) = history_entities(&cfg);
    let mut mem = MemHistory::default();
    for e in &with_attrs {
        mem.states.insert(e.clone(), load(&db, e, true));
    }
    for e in &plain {
        mem.states.insert(e.clone(), load(&db, e, false));
    }
    let models: StoredModels = serde_json::from_str(&std::fs::read_to_string(root.join("out/models.json")).unwrap()).unwrap();
    let params: ha_thermal_core::policy::heating::HeatingParams =
        serde_json::from_str::<ha_thermal_core::policy::heating::HeatingParams>(&std::fs::read_to_string(root.join("data/tuned_legacy.json")).unwrap())
            .unwrap()
            .with_production_options();
    let comfort = ha_thermal_core::comfort::load_profile(&cfg);
    let rc = RefitCfg { threads: 4, fit_budget: 400, opt_rounds: 1, opt_mc: 2, ..Default::default() };
    let t = std::time::Instant::now();
    let o = refit::compute(&cfg, &rc, &mem, &models, &params, &comfort, 1_795_800_000);
    eprintln!("refit in {:.0?}: ok={} {}", t.elapsed(), o.ok, o.note);
    for r in &o.rooms {
        eprintln!("  {:<8} accepted={} hold-out rmse {:.3} -> {:.3} (n={})", r.room, r.accepted, r.rmse_old, r.rmse_new, r.n_test);
    }
    eprintln!("  optimiser: {}", o.opt);
    assert!(o.ok, "{}", o.note);
    assert_eq!(o.rooms.len(), cfg.rooms.len());
    assert!(o.rooms.iter().all(|r| r.rmse_old.is_finite()), "current models scored on the hold-out");
}
