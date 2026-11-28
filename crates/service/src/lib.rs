//! ha-thermal-service: the Home Assistant add-on runtime.
//!
//! ```text
//!  HA Core WebSocket ──state_changed/call_service──► store ─► observe ─► policy (core) ─► intents
//!        ▲                                                                       │
//!        └──────────── call_service ◄── command queue (guard, pacing, verify) ◄──┘
//!  MQTT discovery ◄── snapshots ──► ingress web UI (axum, embedded assets)
//! ```
//! One task owns the policies (controller), one task owns the device bus (queue). Everything
//! time related goes through `clock::Clock` so the whole service can run on a virtual clock in
//! tests (mock Home Assistant server, accelerated replay).

#![warn(missing_docs)]
#![allow(clippy::too_many_arguments, clippy::type_complexity, clippy::large_enum_variant)]

pub mod app;
pub mod boot;
pub mod clock;
pub mod controller;
pub mod ctl_json;
pub mod ctl_msg;
pub mod ctl_step;
pub mod forecast;
pub mod ha;
pub mod mqtt;
pub mod observe;
pub mod persist;
pub mod queue;
pub mod refit;
pub mod seed;
pub mod settings;
pub mod snapshot;
pub mod store;
pub mod timeline;
pub mod web;
