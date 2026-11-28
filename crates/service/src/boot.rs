//! Wiring: build the shared state and start all tasks (used by main and by the tests).

use crate::app::Shared;
use crate::clock::Clock;
use crate::controller::Controller;
use crate::ha::{self, HaConn};
use crate::settings;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::task::{Id, JoinSet};

/// Persist the UI timeline this often (s).
pub const TIMELINE_PERSIST_S: f64 = 1800.0;

/// Whether and where to serve the web UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Web {
    /// No web server.
    Off,
    /// The configured port (`service.http.port`; 0 = off).
    Configured,
    /// This port.
    Port(u16),
}

/// How to start the service.
pub struct RunOpts {
    /// Config file (default: /config/config.yaml, then <data>/config.yaml).
    pub config: Option<PathBuf>,
    /// Persistent data folder.
    pub data_dir: PathBuf,
    /// Override the configured dry-run flag.
    pub dry_run: Option<bool>,
    /// Home Assistant connection.
    pub ha: HaConn,
    /// Web UI and `/healthz`.
    pub web: Web,
    /// Connect to MQTT (discovery entities); never in observation mode.
    pub mqtt: bool,
    /// Clock to run on.
    pub clock: Clock,
}

/// Why the service stopped running: one of its long-running tasks ended.
#[derive(Debug, thiserror::Error)]
pub enum TaskExit {
    /// A task returned.
    #[error("task `{0}` ended")]
    Ended(&'static str),
    /// A task panicked.
    #[error("task `{0}` panicked")]
    Panicked(&'static str),
    /// A task was cancelled.
    #[error("task `{0}` was cancelled")]
    Cancelled(&'static str),
    /// There were no tasks to supervise.
    #[error("no tasks")]
    NoTasks,
}

/// The service's long-running tasks. None of them is meant to end: the first one that does
/// (returns, panics or is cancelled) is reported by [`Tasks::first_exit`], and the process
/// then exits non-zero so the Supervisor restarts the add-on.
#[derive(Default)]
pub struct Tasks {
    set: JoinSet<&'static str>,
    names: HashMap<Id, &'static str>,
}

impl Tasks {
    /// Start a named task.
    pub fn spawn(&mut self, name: &'static str, fut: impl Future<Output = ()> + Send + 'static) {
        let h = self.set.spawn(async move {
            fut.await;
            name
        });
        self.names.insert(h.id(), name);
    }

    /// Wait until the first task ends.
    pub async fn first_exit(&mut self) -> TaskExit {
        match self.set.join_next_with_id().await {
            Some(Ok((_, name))) => TaskExit::Ended(name),
            Some(Err(e)) => {
                let name = self.names.get(&e.id()).copied().unwrap_or("?");
                if e.is_panic() { TaskExit::Panicked(name) } else { TaskExit::Cancelled(name) }
            }
            None => TaskExit::NoTasks,
        }
    }

    /// Stop every task (tests).
    pub fn abort_all(&mut self) {
        self.set.abort_all();
    }
}

/// A started service.
pub struct Running {
    /// Shared state (for tests and the web server).
    pub shared: Arc<Shared>,
    /// The supervised tasks.
    pub tasks: Tasks,
}

/// Every entity the service reads.
pub fn watched(cfg: &ha_thermal_core::config::Config, svc: &settings::ServiceCfg) -> HashSet<String> {
    let mut w = HashSet::new();
    let mut add = |e: &Option<String>| {
        if let Some(e) = e
            && !e.is_empty()
        {
            w.insert(e.clone());
        }
    };
    add(&Some(cfg.weather_entity.clone()));
    add(&cfg.outdoor_temperature_sensor);
    add(&svc.season.heating_entity);
    add(&svc.season.cooling_entity);
    add(&svc.migrate_kill_switch_from);
    let cooling = ha_thermal_core::cooling::site::CoolingSiteCfg::from_value(&cfg.cooling).ok();
    for r in &cfg.rooms {
        add(&Some(r.heater.clone()));
        for e in [&r.fine_sensor, &r.aux_sensor, &r.aircon, &r.humidity_sensor, &r.wind_free_entity] {
            add(e);
        }
        if let Some(w) = cooling.as_ref().and_then(|c| c.wind_free.get(&r.id)) {
            add(&Some(w.clone()));
        }
        for a in &r.activity {
            add(&Some(a.entity.clone()));
        }
        if let Some(p) = &svc.compare_entity {
            add(&Some(p.replace("{room}", &r.id)));
        }
        if svc.migrate_yaml_helpers {
            for pat in [settings::YAML_PREF_SCORE, settings::YAML_HOLD_UNTIL, settings::YAML_LAST_CMD, settings::YAML_LAST_CMD_VALUE] {
                add(&Some(pat.replace("{room}", &r.id)));
            }
        }
    }
    for p in &cfg.persons {
        let s = &p.sources;
        for e in [&s.ssid_sensor, &s.gps_tracker, &s.router_tracker, &s.force_switch] {
            add(e);
        }
        add(&Some(p.presence_entity.clone()));
    }
    w
}

/// The MQTT broker: explicit in the service config, else from the Supervisor.
async fn broker(svc: &settings::ServiceCfg) -> Option<crate::mqtt::Broker> {
    match &svc.mqtt.host {
        Some(h) => Some(crate::mqtt::Broker {
            host: h.clone(),
            port: svc.mqtt.port.unwrap_or(1883),
            username: svc.mqtt.username.clone(),
            password: svc.mqtt.password.clone(),
        }),
        None => match crate::mqtt::broker_from_supervisor().await {
            Ok(b) => Some(b),
            Err(e) => {
                tracing::warn!("no MQTT broker (Supervisor services API): {e:#}");
                None
            }
        },
    }
}

/// Persist the UI timeline periodically.
async fn persist_timeline(sh: Arc<Shared>) {
    loop {
        sh.clock.sleep(TIMELINE_PERSIST_S).await;
        let tl = crate::app::read(&sh.timeline).clone();
        if let Err(e) = crate::persist::write_json(&sh.data_dir.join("timeline.json"), &tl) {
            tracing::warn!("persist timeline: {e}");
        }
    }
}

/// Load the configuration, build the shared state and start every task.
pub async fn start(o: RunOpts) -> anyhow::Result<Running> {
    std::fs::create_dir_all(&o.data_dir)?;
    let loaded = settings::load(o.config.as_deref(), &o.data_dir)?;
    let mut svc = loaded.svc;
    if let Some(d) = o.dry_run {
        svc.dry_run = d;
    }
    let cfg = Arc::new(loaded.site);
    let (ha_tx, ha_rx) = mpsc::channel(8192);
    let (ctl_tx, ctl_rx) = mpsc::channel(256);
    let (q_tx, q_rx) = mpsc::channel(64);
    let dry = svc.dry_run;
    let shared = Arc::new(Shared::new(o.clock.clone(), cfg.clone(), Arc::new(svc.clone()), o.data_dir.clone(), watched(&cfg, &svc), ctl_tx));
    shared.load_log();
    shared.push_log(
        "system",
        None,
        format!("ha-thermal {} 시작{}", env!("CARGO_PKG_VERSION"), if dry { " (관찰 모드: 장치 명령·MQTT 없음)" } else { "" }),
        None,
    );
    let mut tasks = Tasks::default();
    // MQTT: never in observation mode
    let mqtt_broker = if o.mqtt && svc.mqtt.enabled && !dry { broker(&svc).await } else { None };
    let mqtt_tx = mqtt_broker.map(|b| {
        let (tx, rx) = mpsc::channel(4096);
        tasks.spawn("mqtt", crate::mqtt::run(shared.clone(), b, rx));
        tx
    });
    let ctl = Controller::new(shared.clone(), loaded.config_path.as_ref().and_then(|p| p.parent()), q_tx, mqtt_tx);
    tasks.spawn("home-assistant", ha::run(o.ha, shared.ha.clone(), ha_tx));
    tasks.spawn("queue", crate::queue::run(shared.clone(), q_rx));
    tasks.spawn("controller", ctl.run(ha_rx, ctl_rx));
    let port = match o.web {
        Web::Off => None,
        Web::Configured => Some(svc.http.port).filter(|p| *p != 0),
        Web::Port(p) => Some(p).filter(|p| *p != 0),
    };
    if let Some(port) = port {
        let sh = shared.clone();
        tasks.spawn("web", crate::web::serve_forever(sh, port));
    }
    tasks.spawn("timeline", persist_timeline(shared.clone()));
    Ok(Running { shared, tasks })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: a crashed task left the service silently half-alive.
    #[tokio::test]
    async fn the_first_task_to_end_or_panic_is_reported() {
        let mut t = Tasks::default();
        t.spawn("forever", std::future::pending());
        t.spawn("worker", async {
            tokio::task::yield_now().await;
            panic!("boom");
        });
        assert!(matches!(t.first_exit().await, TaskExit::Panicked("worker")));
        t.spawn("done", async {});
        assert!(matches!(t.first_exit().await, TaskExit::Ended("done")));
        t.abort_all();
        assert!(matches!(t.first_exit().await, TaskExit::Cancelled("forever")));
        assert!(matches!(t.first_exit().await, TaskExit::NoTasks));
    }
}
