//! `report`: Korean REPORT.md with SVG figures, built from the JSON outputs in out/.

use anyhow::Result;
use ha_thermal_sim::config::Config;
use ha_thermal_sim::sim::Trace;

pub fn save_trace(cfg: &Config, name: &str, tr: &Trace) -> Result<()> {
    let p = cfg.out_dir.join(format!("trace_{name}.json"));
    std::fs::write(p, serde_json::to_string(tr)?)?;
    Ok(())
}

pub fn write(cfg: &Config) -> Result<()> {
    crate::report_md::write(cfg)
}
