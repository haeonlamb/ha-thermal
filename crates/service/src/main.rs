//! ha-thermal-service entry point.

use clap::Parser;
use ha_thermal_service::boot::{RunOpts, Web, start};
use ha_thermal_service::clock::Clock;
use ha_thermal_service::ha::{Endpoint, HaConn};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "ha-thermal-service", version, about = "Smart heating/cooling add-on service for Home Assistant (ha-thermal)")]
struct Args {
    /// config.yaml (default: /config/config.yaml, then <data>/config.yaml)
    #[arg(long)]
    config: Option<PathBuf>,
    /// persistent data directory
    #[arg(long, default_value = "/data")]
    data: PathBuf,
    /// observation mode: decide and log, never call services or publish
    #[arg(long)]
    dry_run: bool,
    /// WebSocket URL (default: the Supervisor proxy when SUPERVISOR_TOKEN is set)
    #[arg(long, env = "HA_URL")]
    ha_url: Option<String>,
    /// file holding a long-lived access token (development; never printed)
    #[arg(long, env = "HA_TOKEN_FILE")]
    ha_token_file: Option<PathBuf>,
    /// ingress / web port (0 = off; default: the configured port)
    #[arg(long)]
    port: Option<u16>,
    /// do not connect to MQTT
    #[arg(long)]
    no_mqtt: bool,
    #[arg(long, env = "LOG_LEVEL")]
    log_level: Option<String>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let a = Args::parse();
    // add-on option `log_level` (options.json) unless given explicitly
    let level = a.log_level.clone().or_else(|| {
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(a.data.join("options.json")).ok()?).ok()?;
        v["log_level"].as_str().map(|s| s.to_string())
    });
    let level = level.unwrap_or_else(|| "info".into());
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_new(format!("{level},rumqttc=warn,tungstenite=warn,tokio_tungstenite=warn")).unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .init();
    let sup = std::env::var("SUPERVISOR_TOKEN").ok();
    let (url, token) = match (&a.ha_url, &a.ha_token_file, &sup) {
        (Some(u), Some(f), _) => (u.clone(), std::fs::read_to_string(f)?.trim().to_string()),
        (None, None, Some(t)) => ("ws://supervisor/core/websocket".to_string(), t.clone()),
        (Some(u), None, Some(t)) => (u.clone(), t.clone()),
        _ => anyhow::bail!("no Home Assistant connection: run as an add-on (SUPERVISOR_TOKEN) or pass --ha-url and --ha-token-file"),
    };
    let mut running = start(RunOpts {
        config: a.config,
        data_dir: a.data,
        dry_run: a.dry_run.then_some(true),
        ha: HaConn { endpoint: Endpoint::Url(url), token },
        web: a.port.map_or(Web::Configured, Web::Port),
        mqtt: !a.no_mqtt,
        clock: Clock::real(),
    })
    .await?;
    let fatal = tokio::select! {
        _ = wait_for_shutdown() => None,
        exit = running.tasks.first_exit() => Some(exit),
    };
    if let Some(exit) = &fatal {
        tracing::error!("{exit}; exiting so the Supervisor restarts the add-on");
    } else {
        tracing::info!("shutting down");
    }
    let (tx, rx) = tokio::sync::oneshot::channel();
    if running.shared.ctl.send(ha_thermal_service::app::ControlMsg::Shutdown(tx)).await.is_ok() {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(SHUTDOWN_GRACE_S), rx).await;
    }
    match fatal {
        Some(exit) => Err(exit.into()),
        None => Ok(()),
    }
}

/// How long the controller may take to persist its state on shutdown.
const SHUTDOWN_GRACE_S: u64 = 5;

/// SIGINT (Ctrl-C) or SIGTERM (the Supervisor stopping the add-on).
async fn wait_for_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
