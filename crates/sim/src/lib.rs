//! ha-thermal-sim: closed-loop simulator, household scenarios and the parameter optimiser.
//!
//! The simulator runs the fitted plant minute by minute and drives the production policy from
//! `ha_thermal_core::policy` through `adapter::CoreHeating`, so whatever is validated here is
//! exactly the code the add-on runs.

#![allow(clippy::needless_range_loop, clippy::too_many_arguments, clippy::type_complexity)]
pub use ha_thermal_core::{comfort, config, extract, fit, kalman, linalg, model, optim, policy, rng, series, solar, source, stats, thermostat, time, weather};

pub mod adapter;
pub mod capacity;
pub mod cooling;
pub mod events;
pub mod household;
pub mod optimize;
pub mod scenarios;
pub mod sim;
