//! Summer cooling analysis and simulation (model from long-term statistics, tariff cost,
//! baseline / assist / auto policies with Monte-Carlo, Pareto frontier).
//!
//! Entry point used by the CLI (`ha-thermal cooling`) and by the service's refit job.

pub mod data;
pub mod model;
pub mod plant;
pub mod study;

use ha_thermal_core::config::Config;
use ha_thermal_core::source::HistorySource;

/// Run the full cooling study; returns the JSON written to out/cooling.json (also served as
/// `api/model` -> `cooling` and used for the per-room trade-offs in `api/settings`).
pub fn run_cli(cfg: &Config, src: &dyn HistorySource, mc: usize) -> anyhow::Result<serde_json::Value> {
    study::run(cfg, src, mc)
}
