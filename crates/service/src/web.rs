//! Ingress web server: embedded UI + JSON API (docs/api.md), and `GET /healthz` for the
//! Supervisor watchdog.

use crate::app::{ControlMsg, Shared};
use axum::Router;
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use ha_thermal_core::guard::CoolPermission;
use serde::Deserialize;
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::oneshot;

mod assets {
    include!(concat!(env!("OUT_DIR"), "/web_assets.rs"));
}

const PLACEHOLDER: &str = "<!doctype html><meta charset=utf-8><title>스마트 난방</title><body style='font-family:system-ui;padding:2rem'><h1>스마트 난방</h1><p>UI가 빌드되지 않았습니다 (web/ 에서 <code>deno task build</code>). API는 <a href='api/state'>api/state</a> 에서 동작합니다.</p>";

fn asset(path: &str) -> Option<(&'static [u8], &'static str)> {
    let p = path.trim_start_matches('/');
    let p = if p.is_empty() { "index.html" } else { p };
    assets::ASSETS.iter().find(|(n, _, _)| *n == p).map(|(_, b, m)| (*b, *m))
}

async fn static_handler(req: Request) -> Response {
    let path = req.uri().path().to_string();
    if let Some((b, m)) = asset(&path) {
        let cache = if path.contains("/assets/") { "public, max-age=31536000, immutable" } else { "no-cache" };
        return ([(header::CONTENT_TYPE, HeaderValue::from_static(m)), (header::CACHE_CONTROL, HeaderValue::from_static(cache))], b).into_response();
    }
    // SPA fallback
    match asset("index.html") {
        Some((b, m)) => {
            ([(header::CONTENT_TYPE, HeaderValue::from_static(m)), (header::CACHE_CONTROL, HeaderValue::from_static("no-cache"))], b).into_response()
        }
        None => ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], PLACEHOLDER).into_response(),
    }
}

/// `GET /healthz`: 200 while the controller loop completes steps, 503 when it has not completed
/// one within [`crate::app::HEALTHY_WITHIN_S`]. Outside the IP guard (the Supervisor watchdog
/// calls it on the add-on's own address); it reveals nothing but liveness.
async fn healthz(State(sh): State<Arc<Shared>>) -> Response {
    if sh.healthy() { (StatusCode::OK, "ok").into_response() } else { (StatusCode::SERVICE_UNAVAILABLE, "controller stalled").into_response() }
}

/// Only the Supervisor ingress proxy (and localhost) may talk to us unless `allow_any`.
async fn guard_ip(State(sh): State<Arc<Shared>>, ConnectInfo(addr): ConnectInfo<SocketAddr>, req: Request, next: Next) -> Response {
    let ip = addr.ip();
    let ok = sh.svc.http.allow_any || ip.is_loopback() || ip.to_string() == "172.30.32.2";
    if !ok {
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    next.run(req).await
}

fn json_resp(v: Value) -> Response {
    ([(header::CACHE_CONTROL, "no-store")], axum::Json(v)).into_response()
}

async fn api_state(State(sh): State<Arc<Shared>>) -> Response {
    json_resp(crate::app::read(&sh.snap).state.clone())
}

async fn api_learning(State(sh): State<Arc<Shared>>) -> Response {
    json_resp(crate::app::read(&sh.snap).learning.clone())
}

async fn api_model(State(sh): State<Arc<Shared>>) -> Response {
    json_resp(crate::app::read(&sh.snap).model.clone())
}

async fn api_settings(State(sh): State<Arc<Shared>>) -> Response {
    json_resp(crate::app::read(&sh.snap).settings.clone())
}

#[derive(Deserialize)]
struct TlQ {
    room: Option<String>,
    hours: Option<f64>,
}

async fn api_timeline(State(sh): State<Arc<Shared>>, Query(q): Query<TlQ>) -> Response {
    let r = q.room.as_deref().and_then(|id| sh.cfg.room_index(id)).unwrap_or(0);
    let now = sh.clock.now();
    let hours = q.hours.unwrap_or(48.0).clamp(1.0, 72.0);
    let mut v = crate::app::read(&sh.timeline).json(r, now - (hours * 3600.0) as i64, now);
    v["room"] = json!(sh.cfg.rooms.get(r).map(|x| x.id.clone()));
    v["forecast"] = crate::app::read(&sh.snap).forecast.get(r).cloned().unwrap_or(Value::Null);
    json_resp(v)
}

#[derive(Deserialize)]
struct LogQ {
    limit: Option<usize>,
    kind: Option<String>,
    room: Option<String>,
}

async fn api_log(State(sh): State<Arc<Shared>>, Query(q): Query<LogQ>) -> Response {
    let l = crate::app::lock(&sh.log);
    let lim = q.limit.unwrap_or(300).min(3000);
    let v: Vec<Value> = l
        .iter()
        .rev()
        .filter(|e| q.kind.as_deref().is_none_or(|k| k == "all" || e.kind == k))
        .filter(|e| q.room.as_deref().is_none_or(|r| r == "all" || e.room.as_deref() == Some(r)))
        .take(lim)
        .map(|e| serde_json::to_value(e).unwrap_or(Value::Null))
        .collect();
    json_resp(Value::Array(v))
}

async fn ask(sh: &Shared, f: impl FnOnce(oneshot::Sender<Result<Value, String>>) -> ControlMsg) -> Response {
    let (tx, rx) = oneshot::channel();
    if sh.ctl.send(f(tx)).await.is_err() {
        return (StatusCode::SERVICE_UNAVAILABLE, axum::Json(json!({"error": "controller not running"}))).into_response();
    }
    match tokio::time::timeout(std::time::Duration::from_secs(10), rx).await {
        Ok(Ok(Ok(v))) => json_resp(v),
        Ok(Ok(Err(e))) => (StatusCode::BAD_REQUEST, axum::Json(json!({"error": e}))).into_response(),
        _ => (StatusCode::GATEWAY_TIMEOUT, axum::Json(json!({"error": "timeout"}))).into_response(),
    }
}

#[derive(Deserialize)]
struct On {
    on: bool,
}

#[derive(Deserialize)]
struct ModeB {
    mode: CoolPermission,
}

#[derive(Deserialize)]
struct IdB {
    id: String,
}

async fn post_kill(State(sh): State<Arc<Shared>>, axum::Json(b): axum::Json<On>) -> Response {
    ask(&sh, |tx| ControlMsg::KillSwitch(b.on, Some(tx))).await
}

async fn post_room_heating(State(sh): State<Arc<Shared>>, Path(room): Path<String>, axum::Json(b): axum::Json<On>) -> Response {
    ask(&sh, |tx| ControlMsg::RoomHeating(room, b.on, Some(tx))).await
}

async fn post_room_cooling(State(sh): State<Arc<Shared>>, Path(room): Path<String>, axum::Json(b): axum::Json<ModeB>) -> Response {
    ask(&sh, |tx| ControlMsg::RoomCooling(room, b.mode, Some(tx))).await
}

async fn post_settings(State(sh): State<Arc<Shared>>, axum::Json(b): axum::Json<Value>) -> Response {
    ask(&sh, |tx| ControlMsg::Settings(b, tx)).await
}

async fn post_safety(State(sh): State<Arc<Shared>>) -> Response {
    ask(&sh, ControlMsg::SafetyReset).await
}

async fn post_refit(State(sh): State<Arc<Shared>>) -> Response {
    ask(&sh, ControlMsg::Refit).await
}

async fn post_rollback(State(sh): State<Arc<Shared>>, axum::Json(b): axum::Json<IdB>) -> Response {
    ask(&sh, |tx| ControlMsg::Rollback(b.id, tx)).await
}

/// The HTTP router: API + embedded UI restricted to the ingress proxy, plus the open `/healthz`.
pub fn router(sh: Arc<Shared>) -> Router {
    Router::new()
        .route("/api/state", get(api_state))
        .route("/api/timeline", get(api_timeline))
        .route("/api/learning", get(api_learning))
        .route("/api/model", get(api_model))
        .route("/api/settings", get(api_settings).post(post_settings))
        .route("/api/log", get(api_log))
        .route("/api/kill_switch", post(post_kill))
        .route("/api/room/{id}/heating", post(post_room_heating))
        .route("/api/room/{id}/cooling", post(post_room_cooling))
        .route("/api/safety_reset", post(post_safety))
        .route("/api/refit", post(post_refit))
        .route("/api/rollback", post(post_rollback))
        .fallback(static_handler)
        .layer(middleware::from_fn_with_state(sh.clone(), guard_ip))
        .route("/healthz", get(healthz))
        .with_state(sh)
}

/// First wait after the web server failed (s); doubles up to [`RETRY_MAX_S`].
pub const RETRY_MIN_S: f64 = 2.0;
/// Longest wait between web server attempts (s).
pub const RETRY_MAX_S: f64 = 60.0;

/// Serve forever: a port that cannot be bound (or a server error) is logged and retried with
/// back-off, so the controller keeps running and the process is not restarted in a loop;
/// `/healthz` answers for the controller as soon as the port is free.
pub async fn serve_forever(sh: Arc<Shared>, port: u16) {
    let mut wait = RETRY_MIN_S;
    loop {
        match serve(sh.clone(), port).await {
            Ok(()) => tracing::error!("web server on :{port} stopped; restarting in {wait:.0} s"),
            Err(e) => tracing::error!("web server on :{port}: {e:#}; retrying in {wait:.0} s"),
        }
        sh.clock.sleep(wait).await;
        wait = (wait * 2.0).min(RETRY_MAX_S);
    }
}

/// Serve the web UI and API on `port` (until an error).
pub async fn serve(sh: Arc<Shared>, port: u16) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    tracing::info!("web UI on :{port} (ui built: {})", assets::UI_BUILT);
    axum::serve(listener, router(sh).into_make_service_with_connect_info::<SocketAddr>()).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::Clock;
    use axum::body::Body;
    use std::collections::HashSet;
    use tower::ServiceExt;

    fn shared(clock: Clock) -> Arc<Shared> {
        let (ctl, _rx) = tokio::sync::mpsc::channel(8);
        let data = std::env::temp_dir().join(format!("hat-web-{}", std::process::id()));
        let cfg = Arc::new(ha_thermal_core::config::Config::default());
        Arc::new(Shared::new(clock, cfg, Arc::new(crate::settings::ServiceCfg::default()), data, HashSet::new(), ctl))
    }

    async fn get(sh: &Arc<Shared>, path: &str, from: [u8; 4]) -> StatusCode {
        let mut req = Request::builder().uri(path).body(Body::empty()).unwrap();
        req.extensions_mut().insert(ConnectInfo(SocketAddr::from((from, 40000))));
        router(sh.clone()).oneshot(req).await.unwrap().status()
    }

    /// Regression: a port that could not be bound ended the web task, which the supervisor
    /// turned into a restart loop.
    #[tokio::test]
    async fn a_busy_port_is_retried_until_it_is_free() {
        let blocker = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let port = blocker.local_addr().unwrap().port();
        let sh = shared(Clock::virtual_at(1_800_000_000.0, 100.0));
        let web = tokio::spawn(serve_forever(sh, port));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!web.is_finished(), "keeps retrying while the port is taken");
        drop(blocker);
        let mut status = String::new();
        for _ in 0..200 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            if let Ok(mut s) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                s.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").await.unwrap();
                s.read_to_string(&mut status).await.unwrap();
                break;
            }
        }
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
        web.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn healthz_reports_a_stalled_controller_and_is_reachable_by_the_supervisor() {
        let clock = Clock::virtual_at(1_800_000_000.0, 1.0);
        let sh = shared(clock.clone());
        let watchdog = [172, 30, 33, 4];
        assert_eq!(get(&sh, "/healthz", watchdog).await, StatusCode::OK, "start-up counts as alive");
        assert_eq!(get(&sh, "/api/state", watchdog).await, StatusCode::FORBIDDEN, "the API stays behind the ingress guard");
        clock.sleep(crate::app::HEALTHY_WITHIN_S + 1.0).await;
        assert_eq!(get(&sh, "/healthz", watchdog).await, StatusCode::SERVICE_UNAVAILABLE);
        sh.beat();
        assert_eq!(get(&sh, "/healthz", watchdog).await, StatusCode::OK);
    }
}
