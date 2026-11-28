//! ha-thermal-core: the pieces shared by the simulator and the Home Assistant add-on service.
//!
//! * physics + identification: `model`, `kalman`, `optim`, `fit`, `thermostat`, `linalg`
//! * data: `source` (history abstraction), `extract` (1-min grid), `weather`, `series`, `solar`
//! * control: `policy` (heating controller + learners), `cooling` (assist / auto aircon policy),
//!   `presence` (per-person presence and trust), `season` (season lock), `guard` (command rules),
//!   `safety` (the non-tunable bus and quiet-hour invariants)
//! * comfort: `comfort` (PMV, comfort bands)

// Numerical kernels index several parallel arrays in lock-step; explicit index loops are clearer.
#![allow(clippy::needless_range_loop, clippy::too_many_arguments, clippy::type_complexity)]
pub mod comfort;
pub mod config;
pub mod cooling;
pub mod extract;
pub mod fit;
pub mod guard;
pub mod kalman;
pub mod linalg;
pub mod model;
pub mod optim;
pub mod policy;
pub mod presence;
pub mod rng;
pub mod safety;
pub mod season;
pub mod series;
pub mod solar;
pub mod source;
pub mod stats;
pub mod thermostat;
pub mod time;
pub mod weather;
