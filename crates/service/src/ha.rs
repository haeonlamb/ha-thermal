//! Home Assistant Core WebSocket client.
//!
//! As an add-on: `ws://supervisor/core/websocket` with `SUPERVISOR_TOKEN`. In development:
//! any `ws://host:8123/api/websocket` with a long-lived token; in tests an in-memory pipe. One
//! connection; requests are matched to results by id; `state_changed`, `automation_triggered`,
//! `script_started` and `homeassistant_started` events are forwarded to the controller. The
//! connection is re-established with back-off; while it is down the queue refuses to send.

use crate::clock::Clock;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};

/// Reconnect back-off: first wait and cap (s).
pub const BACKOFF_MIN_S: f64 = 2.0;
/// Upper bound of the reconnect back-off (s).
pub const BACKOFF_MAX_S: f64 = 60.0;
/// Keep-alive ping period and its timeout (s).
pub const PING_EVERY_S: f64 = 30.0;
/// Time to wait for a pong before the session is considered dead (s).
pub const PING_TIMEOUT_S: f64 = 20.0;
/// call_service result timeout (s).
pub const CALL_TIMEOUT_S: f64 = 20.0;
/// Recorder history / statistics request timeout (s).
pub const HISTORY_TIMEOUT_S: f64 = 300.0;
/// Subscription / snapshot request timeout during session setup (s).
pub const SETUP_TIMEOUT_S: f64 = 30.0;
/// Events the service subscribes to.
pub const EVENTS: [&str; 4] = ["state_changed", "automation_triggered", "script_started", "homeassistant_started"];

/// Opens a fresh in-memory pipe to Home Assistant for every (re)connect; None = refused.
pub type Dialer = Arc<dyn Fn() -> Option<tokio::io::DuplexStream> + Send + Sync>;

/// The transport to Home Assistant.
#[derive(Clone)]
pub enum Endpoint {
    /// A WebSocket URL (`ws://supervisor/core/websocket` in the add-on).
    Url(String),
    /// The WebSocket protocol over an in-memory pipe (deterministic tests without sockets).
    Memory(Dialer),
}

/// Where and how to connect.
#[derive(Clone)]
pub struct HaConn {
    /// The transport.
    pub endpoint: Endpoint,
    /// Access token (`SUPERVISOR_TOKEN` or a long-lived token); never logged.
    pub token: String,
}

/// Events forwarded to the controller.
#[derive(Debug)]
pub enum HaEvent {
    /// (re)connected; full state snapshot from get_states
    Connected(Vec<Value>),
    /// The connection dropped (the queue refuses to send until reconnected).
    Disconnected,
    /// the `data` of a state_changed event
    StateChanged(Value),
    /// any other subscribed event: (event_type, context)
    Other(String, Value),
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// Shared client handle (requests from any task).
pub struct HaClient {
    out: Mutex<Option<mpsc::UnboundedSender<String>>>,
    pending: Pending,
    next_id: AtomicU64,
    /// Authenticated, subscribed and snapshot loaded.
    pub connected: AtomicBool,
    /// number of authenticated sessions since start (1 = never reconnected)
    pub sessions: AtomicU64,
    clock: Clock,
}

impl HaClient {
    /// A disconnected client; `run` connects it.
    pub fn new(clock: Clock) -> Arc<HaClient> {
        Arc::new(HaClient {
            out: Mutex::new(None),
            pending: Arc::new(Mutex::new(HashMap::new())),
            next_id: AtomicU64::new(1),
            connected: AtomicBool::new(false),
            sessions: AtomicU64::new(0),
            clock,
        })
    }

    /// Whether the connection is up.
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    /// Send a command and wait for its result (virtual-time timeout).
    pub async fn request(&self, mut msg: Value, timeout_s: f64) -> anyhow::Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        msg["id"] = json!(id);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        {
            let g = self.out.lock().await;
            let Some(out) = g.as_ref() else {
                self.pending.lock().await.remove(&id);
                anyhow::bail!("not connected");
            };
            out.send(msg.to_string()).map_err(|_| anyhow::anyhow!("connection closed"))?;
        }
        match tokio::time::timeout(self.clock.real_dur(timeout_s), rx).await {
            Ok(Ok(Ok(v))) => Ok(v),
            Ok(Ok(Err(e))) => anyhow::bail!("HA error: {e}"),
            Ok(Err(_)) => anyhow::bail!("connection closed"),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                anyhow::bail!("timeout")
            }
        }
    }

    /// climate.* service call. Returns the call's context id (to recognise our own changes).
    pub async fn call_service(&self, domain: &str, service: &str, entity_id: &str, data: Value) -> anyhow::Result<Option<String>> {
        let msg = json!({"type": "call_service", "domain": domain, "service": service, "target": {"entity_id": entity_id}, "service_data": data});
        let r = self.request(msg, CALL_TIMEOUT_S).await?;
        Ok(r.get("context").and_then(|c| c.get("id")).and_then(|v| v.as_str()).map(|s| s.to_string()))
    }

    /// Recorder history for a set of entities, as {entity_id: [state objects]}.
    pub async fn history(&self, entity_ids: &[String], start_iso: &str, end_iso: &str, attrs: bool) -> anyhow::Result<Value> {
        let msg = json!({
            "type": "history/history_during_period",
            "start_time": start_iso,
            "end_time": end_iso,
            "entity_ids": entity_ids,
            "include_start_time_state": true,
            "significant_changes_only": false,
            "minimal_response": !attrs,
            "no_attributes": !attrs,
        });
        self.request(msg, HISTORY_TIMEOUT_S).await
    }

    /// Hourly long-term statistics for the given ids, as {statistic_id: [rows]}.
    pub async fn statistics(&self, ids: &[String], start_iso: &str, end_iso: &str) -> anyhow::Result<Value> {
        let msg = json!({
            "type": "recorder/statistics_during_period",
            "start_time": start_iso,
            "end_time": end_iso,
            "statistic_ids": ids,
            "period": "hour",
            "types": ["mean", "min", "max", "state", "sum"],
        });
        self.request(msg, HISTORY_TIMEOUT_S).await
    }
}

fn ws_config() -> WebSocketConfig {
    let mut cfg = WebSocketConfig::default();
    cfg.max_message_size = Some(256 << 20);
    cfg.max_frame_size = Some(64 << 20);
    cfg
}

/// Connect over the endpoint and run one session until it ends.
async fn connect_and_serve(conn: &HaConn, client: &Arc<HaClient>, events: &mpsc::Sender<HaEvent>) -> anyhow::Result<()> {
    match &conn.endpoint {
        Endpoint::Url(url) => {
            let (ws, _) = tokio_tungstenite::connect_async_with_config(url.as_str(), Some(ws_config()), false).await?;
            session(ws, &conn.token, client, events).await
        }
        Endpoint::Memory(dial) => {
            let io = dial().ok_or_else(|| anyhow::anyhow!("in-memory endpoint refused the connection"))?;
            let ws = WebSocketStream::from_raw_socket(io, Role::Client, Some(ws_config())).await;
            session(ws, &conn.token, client, events).await
        }
    }
}

/// Connection manager: connect, authenticate, subscribe, snapshot, forward events; reconnect.
pub async fn run(conn: HaConn, client: Arc<HaClient>, events: mpsc::Sender<HaEvent>) {
    let mut backoff = BACKOFF_MIN_S;
    loop {
        match connect_and_serve(&conn, &client, &events).await {
            Ok(()) => tracing::warn!("HA websocket closed"),
            Err(e) => tracing::warn!("HA websocket error: {e:#}"),
        }
        client.connected.store(false, Ordering::SeqCst);
        *client.out.lock().await = None;
        for (_, tx) in client.pending.lock().await.drain() {
            let _ = tx.send(Err("disconnected".into()));
        }
        let _ = events.send(HaEvent::Disconnected).await;
        client.clock.sleep(backoff).await;
        backoff = (backoff * 2.0).min(BACKOFF_MAX_S);
    }
}

async fn session<S>(ws: WebSocketStream<S>, token: &str, client: &Arc<HaClient>, events: &mpsc::Sender<HaEvent>) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sink, mut stream) = ws.split();
    // auth
    let first = next_json(&mut stream).await?;
    anyhow::ensure!(first["type"] == "auth_required", "unexpected greeting {first}");
    sink.send(Message::Text(json!({"type": "auth", "access_token": token}).to_string().into())).await?;
    let auth = next_json(&mut stream).await?;
    anyhow::ensure!(auth["type"] == "auth_ok", "authentication failed ({})", auth["type"]);
    tracing::info!("connected to Home Assistant {}", auth["ha_version"].as_str().unwrap_or("?"));
    client.sessions.fetch_add(1, Ordering::SeqCst);
    // writer
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    *client.out.lock().await = Some(tx);
    let writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if sink.send(Message::Text(m.into())).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    });
    // reader
    let pending = client.pending.clone();
    let ev = events.clone();
    let reader = tokio::spawn(async move {
        loop {
            let v = match next_json(&mut stream).await {
                Ok(v) => v,
                Err(e) => return Err::<(), anyhow::Error>(e),
            };
            match v["type"].as_str() {
                Some("pong") => {
                    if let Some(id) = v["id"].as_u64()
                        && let Some(tx) = pending.lock().await.remove(&id)
                    {
                        let _ = tx.send(Ok(Value::Null));
                    }
                }
                Some("result") => {
                    if let Some(id) = v["id"].as_u64()
                        && let Some(tx) = pending.lock().await.remove(&id)
                    {
                        let r = if v["success"].as_bool() == Some(true) {
                            Ok(v.get("result").cloned().unwrap_or(Value::Null))
                        } else {
                            Err(v["error"]["message"].as_str().unwrap_or("error").to_string())
                        };
                        let _ = tx.send(r);
                    }
                }
                Some("event") => {
                    let e = &v["event"];
                    let et = e["event_type"].as_str().unwrap_or("");
                    let msg =
                        if et == "state_changed" { HaEvent::StateChanged(e["data"].clone()) } else { HaEvent::Other(et.to_string(), e["context"].clone()) };
                    if ev.send(msg).await.is_err() {
                        return Ok(());
                    }
                }
                None | Some(_) => {}
            }
        }
    });
    // subscriptions + snapshot
    let setup = async {
        for et in EVENTS {
            client.request(json!({"type": "subscribe_events", "event_type": et}), SETUP_TIMEOUT_S).await?;
        }
        let states = client.request(json!({"type": "get_states"}), 60.0).await?;
        anyhow::Ok(states)
    };
    let states = match setup.await {
        Ok(s) => s,
        Err(e) => {
            reader.abort();
            writer.abort();
            return Err(e);
        }
    };
    client.connected.store(true, Ordering::SeqCst);
    let _ = events.send(HaEvent::Connected(states.as_array().cloned().unwrap_or_default())).await;
    // keep-alive ping every 30 s; any failure ends the session
    let mut ping = {
        let c = client.clone();
        tokio::spawn(async move {
            loop {
                c.clock.sleep(PING_EVERY_S).await;
                if c.request(json!({"type": "ping"}), PING_TIMEOUT_S).await.is_err() {
                    return;
                }
            }
        })
    };
    let mut reader = reader;
    tokio::select! {
        r = &mut reader => { ping.abort(); writer.abort(); r.map_err(|e| anyhow::anyhow!(e))??; }
        _ = &mut ping => { reader.abort(); writer.abort(); anyhow::bail!("ping failed"); }
    }
    Ok(())
}

async fn next_json<S>(stream: &mut S) -> anyhow::Result<Value>
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        match stream.next().await {
            Some(Ok(Message::Text(t))) => return Ok(serde_json::from_str(&t)?),
            Some(Ok(Message::Binary(b))) => return Ok(serde_json::from_slice(&b)?),
            Some(Ok(Message::Close(_))) | None => anyhow::bail!("closed"),
            Some(Ok(_)) => continue,
            Some(Err(e)) => return Err(e.into()),
        }
    }
}

/// Unix seconds -> ISO-8601 UTC ("2026-11-27T15:20:00.000000+00:00").
pub fn iso(ts: f64) -> String {
    let c = ha_thermal_core::time::utc_civil(ts.floor() as i64);
    let us = ((ts - ts.floor()) * 1e6).round() as i64;
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}+00:00", c.year, c.month, c.day, c.hour, c.minute, c.second, us.min(999_999))
}

/// Parse Home Assistant ISO timestamps ("2026-11-27T15:20:00.468584+00:00", "...Z", offsets).
pub fn parse_iso(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.len() < 19 {
        return None;
    }
    let y: i64 = s.get(0..4)?.parse().ok()?;
    let mo: u32 = s.get(5..7)?.parse().ok()?;
    let d: u32 = s.get(8..10)?.parse().ok()?;
    let h: i64 = s.get(11..13)?.parse().ok()?;
    let mi: i64 = s.get(14..16)?.parse().ok()?;
    let se: i64 = s.get(17..19)?.parse().ok()?;
    let mut rest = &s[19..];
    let mut frac = 0.0;
    if let Some(r) = rest.strip_prefix('.') {
        let n = r.find(|c: char| !c.is_ascii_digit()).unwrap_or(r.len());
        frac = format!("0.{}", &r[..n]).parse().unwrap_or(0.0);
        rest = &r[n..];
    }
    let off = if rest.is_empty() || rest == "Z" {
        0
    } else {
        let sign = if rest.starts_with('-') { -1 } else { 1 };
        let r = &rest[1..];
        let oh: i64 = r.get(0..2)?.parse().ok()?;
        let om: i64 = r.get(3..5).or(r.get(2..4)).and_then(|x| x.parse().ok()).unwrap_or(0);
        sign * (oh * 3600 + om * 60)
    };
    let days = ha_thermal_core::time::days_from_civil(y, mo, d);
    Some((days * 86_400 + h * 3600 + mi * 60 + se - off) as f64 + frac)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn iso_roundtrip() {
        let t = parse_iso("2026-11-27T15:20:00.468584+00:00").unwrap();
        assert!((t - 1795792800.468584).abs() < 1e-5);
        assert_eq!(parse_iso("2026-11-28T00:20:00+09:00").unwrap().floor(), 1795792800.0);
        assert_eq!(parse_iso("2026-11-27T15:20:00Z").unwrap(), 1795792800.0);
        assert!((parse_iso(&iso(t)).unwrap() - t).abs() < 1e-5);
    }
}
