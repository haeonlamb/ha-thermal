//! A mock Home Assistant Core WebSocket server for integration tests.
//!
//! Speaks the subset of the protocol the service uses (auth, subscribe_events, get_states,
//! call_service, history, statistics, ping), over an in-memory pipe ([`MockHa::memory`], for
//! deterministic tests on a paused tokio clock) or TCP. Device behaviour: a climate service call
//! changes the entity after `echo_s` (virtual seconds) with the call's context, like the real
//! MQTT climate entities; entities listed in `no_echo` ignore commands (to provoke verification
//! failures). [`MockHa::disconnect`] drops every session and [`MockHa::refuse`] makes Home
//! Assistant unreachable (reconnect tests). All timing uses the service's virtual clock.

#![allow(dead_code)]

use futures_util::{SinkExt, StreamExt};
use ha_thermal_service::clock::Clock;
use ha_thermal_service::ha::{Dialer, Endpoint, HaConn, iso};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;

#[derive(Debug, Clone)]
pub struct Call {
    /// wall-clock time (quiet hours, season, holds)
    pub ts: f64,
    /// monotonic clock seconds (budgets and spacing are real time, whatever the wall clock does)
    pub mono: f64,
    pub domain: String,
    pub service: String,
    pub entity: String,
    pub data: Value,
}

#[derive(Default)]
pub struct MockState {
    pub states: HashMap<String, Value>,
    pub calls: Vec<Call>,
    pub no_echo: HashSet<String>,
    /// report an away entry like a slow wall pad: preset first, setpoint 10 three seconds later,
    /// both without our context
    pub split_away_echo: bool,
    subs: Vec<(u64, String, mpsc::UnboundedSender<String>)>,
    ctx_n: u64,
}

#[derive(Clone)]
pub struct MockHa {
    pub st: Arc<Mutex<MockState>>,
    pub clock: Clock,
    pub url: String,
    pub echo_s: f64,
    kick: Arc<Notify>,
    refusing: Arc<AtomicBool>,
}

fn ctx(id: &str, parent: Option<&str>, user: Option<&str>) -> Value {
    json!({"id": id, "parent_id": parent, "user_id": user})
}

impl MockHa {
    fn new(clock: Clock, url: String) -> MockHa {
        MockHa {
            st: Arc::new(Mutex::new(MockState::default())),
            clock,
            url,
            echo_s: 2.0,
            kick: Arc::new(Notify::new()),
            refusing: Arc::new(AtomicBool::new(false)),
        }
    }

    /// A mock reached over in-memory pipes (no sockets; deterministic on a paused clock).
    pub fn memory(clock: Clock) -> MockHa {
        MockHa::new(clock, String::new())
    }

    /// How the service connects to this mock.
    pub fn conn(&self) -> HaConn {
        let endpoint = if self.url.is_empty() { Endpoint::Memory(self.dialer()) } else { Endpoint::Url(self.url.clone()) };
        HaConn { endpoint, token: "test".into() }
    }

    fn dialer(&self) -> Dialer {
        let m = self.clone();
        Arc::new(move || {
            if m.refusing.load(Ordering::SeqCst) {
                return None;
            }
            let (client, server) = tokio::io::duplex(1 << 22);
            let m2 = m.clone();
            tokio::spawn(async move {
                let ws = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
                m2.session(ws).await;
            });
            Some(client)
        })
    }

    /// Drop every open session (Home Assistant restarts / the network blips).
    pub fn disconnect(&self) {
        self.kick.notify_waiters();
    }

    /// Refuse (true) or accept new connections.
    pub fn refuse(&self, on: bool) {
        self.refusing.store(on, Ordering::SeqCst);
        if on {
            self.disconnect();
        }
    }

    pub async fn start(clock: Clock) -> MockHa {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let m = MockHa::new(clock, format!("ws://{addr}/api/websocket"));
        let mm = m.clone();
        tokio::spawn(async move {
            while let Ok((s, _)) = l.accept().await {
                let m2 = mm.clone();
                tokio::spawn(async move {
                    if let Ok(ws) = tokio_tungstenite::accept_async(s).await {
                        m2.session(ws).await;
                    }
                });
            }
        });
        m
    }

    /// A mock without a network listener (offline replica); state_changed events go to `local`.
    pub fn local(clock: Clock) -> (MockHa, mpsc::UnboundedReceiver<String>) {
        let m = MockHa::new(clock, String::new());
        let (tx, rx) = mpsc::unbounded_channel();
        m.st.lock().unwrap().subs.push((0, "state_changed".into(), tx));
        (m, rx)
    }

    /// Apply a recorded call to the device state right now (offline echo).
    pub fn apply_now(&self, c: &Call, ctx_id: &str) {
        self.apply(c, ctx_id);
    }

    pub fn new_ctx(&self) -> String {
        self.next_ctx()
    }

    fn next_ctx(&self) -> String {
        let mut s = self.st.lock().unwrap();
        s.ctx_n += 1;
        format!("CTX{:08}", s.ctx_n)
    }

    /// Set (or create) an entity state and broadcast state_changed.
    pub fn set(&self, entity: &str, state: &str, attrs: Value, parent: Option<&str>, user: Option<&str>) {
        let id = self.next_ctx();
        self.set_ctx(entity, state, attrs, ctx(&id, parent, user));
    }

    pub fn set_ctx(&self, entity: &str, state: &str, attrs: Value, context: Value) {
        let now = self.clock.now_f();
        let mut s = self.st.lock().unwrap();
        let old = s.states.get(entity).cloned();
        let changed = old.as_ref().is_none_or(|o| o["state"] != state);
        let lc = if changed { iso(now) } else { old.as_ref().and_then(|o| o["last_changed"].as_str()).unwrap_or("").to_string() };
        let new = json!({"entity_id": entity, "state": state, "attributes": attrs, "last_changed": lc, "last_updated": iso(now), "last_reported": iso(now), "context": context});
        s.states.insert(entity.to_string(), new.clone());
        let ev = json!({"type": "event", "event": {"event_type": "state_changed", "data": {"entity_id": entity, "old_state": old, "new_state": new}, "context": context, "time_fired": iso(now)}});
        s.subs.retain(|(id, et, tx)| {
            if et != "state_changed" {
                return true;
            }
            let mut e = ev.clone();
            e["id"] = json!(id);
            tx.send(e.to_string()).is_ok()
        });
    }

    /// Change only attributes of an entity (keeps state).
    pub fn set_attrs(&self, entity: &str, f: impl FnOnce(&mut Value), parent: Option<&str>, user: Option<&str>) {
        let (state, mut attrs) = {
            let s = self.st.lock().unwrap();
            let e = s.states.get(entity).cloned().unwrap_or(json!({"state": "unknown", "attributes": {}}));
            (e["state"].as_str().unwrap_or("unknown").to_string(), e["attributes"].clone())
        };
        f(&mut attrs);
        self.set(entity, &state, attrs, parent, user);
    }

    pub fn calls(&self) -> Vec<Call> {
        self.st.lock().unwrap().calls.clone()
    }

    pub fn get(&self, entity: &str) -> Option<Value> {
        self.st.lock().unwrap().states.get(entity).cloned()
    }

    /// Fire a bus event (e.g. `homeassistant_started`) to the subscribers.
    pub fn fire(&self, event_type: &str) {
        let now = self.clock.now_f();
        let id = self.next_ctx();
        let mut s = self.st.lock().unwrap();
        let ev = json!({"type": "event", "event": {"event_type": event_type, "data": {}, "context": ctx(&id, None, None), "time_fired": iso(now)}});
        s.subs.retain(|(id, et, tx)| {
            if et != event_type {
                return true;
            }
            let mut e = ev.clone();
            e["id"] = json!(id);
            tx.send(e.to_string()).is_ok()
        });
    }

    async fn session<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(&self, ws: WebSocketStream<S>) {
        let (mut sink, mut stream) = ws.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let writer = tokio::spawn(async move {
            while let Some(m) = rx.recv().await {
                if sink.send(Message::Text(m.into())).await.is_err() {
                    break;
                }
            }
        });
        let _ = tx.send(json!({"type": "auth_required", "ha_version": "mock"}).to_string());
        let kicked = self.kick.notified();
        tokio::pin!(kicked);
        kicked.as_mut().enable();
        loop {
            let msg = tokio::select! {
                m = stream.next() => match m {
                    Some(Ok(m)) => m,
                    _ => break,
                },
                _ = &mut kicked => break,
            };
            let Message::Text(t) = msg else { continue };
            let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
            let id = v["id"].as_u64().unwrap_or(0);
            let res = |r: Value| json!({"id": id, "type": "result", "success": true, "result": r}).to_string();
            match v["type"].as_str().unwrap_or("") {
                "auth" => {
                    let _ = tx.send(json!({"type": "auth_ok", "ha_version": "mock"}).to_string());
                }
                "subscribe_events" => {
                    let et = v["event_type"].as_str().unwrap_or("").to_string();
                    self.st.lock().unwrap().subs.push((id, et, tx.clone()));
                    let _ = tx.send(res(Value::Null));
                }
                "get_states" => {
                    let all: Vec<Value> = self.st.lock().unwrap().states.values().cloned().collect();
                    let _ = tx.send(res(Value::Array(all)));
                }
                "ping" => {
                    let _ = tx.send(json!({"id": id, "type": "pong"}).to_string());
                }
                "call_service" => {
                    let c = self.next_ctx();
                    let entity = v["target"]["entity_id"].as_str().unwrap_or("").to_string();
                    let call = Call {
                        ts: self.clock.now_f(),
                        mono: self.clock.mono_s(),
                        domain: v["domain"].as_str().unwrap_or("").into(),
                        service: v["service"].as_str().unwrap_or("").into(),
                        entity: entity.clone(),
                        data: v["service_data"].clone(),
                    };
                    self.st.lock().unwrap().calls.push(call.clone());
                    let _ = tx.send(res(json!({"context": ctx(&c, None, None)})));
                    let (echo, split) = {
                        let st = self.st.lock().unwrap();
                        (!st.no_echo.contains(&entity), st.split_away_echo && call.data["preset_mode"] == "away")
                    };
                    if echo {
                        let me = self.clone();
                        tokio::spawn(async move {
                            me.clock.sleep(me.echo_s).await;
                            if split {
                                me.split_away(&call.entity).await;
                            } else {
                                me.apply(&call, &c);
                            }
                        });
                    }
                }
                "history/history_during_period" | "recorder/statistics_during_period" => {
                    let _ = tx.send(res(json!({})));
                }
                _ => {
                    let _ =
                        tx.send(json!({"id": id, "type": "result", "success": false, "error": {"code": "unknown_command", "message": "unknown"}}).to_string());
                }
            }
        }
        writer.abort();
        // the session's subscriptions end with it
        self.st.lock().unwrap().subs.retain(|(_, _, t)| !t.same_channel(&tx));
    }

    async fn split_away(&self, entity: &str) {
        self.set_attrs(
            entity,
            |a| {
                a["saved_temperature"] = a["temperature"].clone();
                a["preset_mode"] = json!("away");
            },
            None,
            None,
        );
        self.clock.sleep(3.0).await;
        self.set_attrs(entity, |a| a["temperature"] = json!(10.0), None, None);
    }

    fn apply(&self, c: &Call, ctx_id: &str) {
        let Some(cur) = self.get(&c.entity) else { return };
        let mut attrs = cur["attributes"].clone();
        let mut state = cur["state"].as_str().unwrap_or("").to_string();
        match c.service.as_str() {
            "set_temperature" => attrs["temperature"] = c.data["temperature"].clone(),
            "set_preset_mode" => {
                let p = c.data["preset_mode"].as_str().unwrap_or("none");
                attrs["preset_mode"] = json!(p);
                if p == "away" {
                    attrs["saved_temperature"] = attrs["temperature"].clone();
                    attrs["temperature"] = json!(10.0);
                } else if let Some(t) = attrs.get("saved_temperature").cloned() {
                    attrs["temperature"] = t;
                }
            }
            "set_hvac_mode" => state = c.data["hvac_mode"].as_str().unwrap_or("off").to_string(),
            _ => {}
        }
        self.set_ctx(&c.entity, &state, attrs, ctx(ctx_id, None, None));
    }
}

/// A heater state as the household's MQTT climate entities report it.
pub fn heater_attrs(sp: f64, cur: f64) -> Value {
    json!({"hvac_modes": ["off", "heat"], "min_temp": 5.0, "max_temp": 30.0, "target_temp_step": 1.0, "preset_modes": ["none", "away"],
           "current_temperature": cur, "temperature": sp, "preset_mode": "none"})
}

/// An aircon state as Samsung SmartThings climate entities report it.
pub fn aircon_attrs(sp: f64, cur: f64) -> Value {
    json!({"hvac_modes": ["off", "cool", "dry", "fan_only"], "min_temp": 16.0, "max_temp": 30.0, "current_temperature": cur, "temperature": sp,
           "current_humidity": 60, "fan_mode": "auto", "preset_mode": "none"})
}

/// A generic site (no household data): three rooms with heaters, two with aircons, two persons.
pub const SITE: &str = r#"
site:
  weather_entity: weather.home
  persons:
    - { id: a, name: 가, sources: { gps_tracker: device_tracker.a_phone } }
    - { id: b, name: 나, sources: { gps_tracker: device_tracker.b_phone } }
  rooms:
    - { id: living, name: 거실, heater: climate.living_heater, aircon: climate.living_aircon, occupants: [a, b], shared: true, activity: [light.living_light] }
    - { id: bedroom, name: 침실, heater: climate.bedroom_heater, aircon: climate.bedroom_aircon, occupants: [a, b], sleeper: a, activity: [light.bedroom_light] }
    - { id: study, name: 서재, heater: climate.study_heater, occupants: [b], activity: [light.study_light] }
"#;
/// Room ids of [`SITE`].
pub const SITE_ROOMS: [&str; 3] = ["living", "bedroom", "study"];
/// Rooms of [`SITE`] with an aircon.
pub const SITE_AIRCONS: [&str; 2] = ["living", "bedroom"];
/// Persons of [`SITE`].
pub const SITE_PERSONS: [&str; 2] = ["a", "b"];

/// A fresh data folder for a test.
pub fn data_dir(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("hat-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Write `config.yaml` (the generic site plus a `service:` section) into `dir`.
pub fn write_site(dir: &std::path::Path, service: &str) -> std::path::PathBuf {
    let p = dir.join("config.yaml");
    let service = service.lines().map(|l| format!("  {l}")).collect::<Vec<_>>().join("\n");
    std::fs::write(&p, format!("{SITE}service:\n  season: {{ heating_entity: binary_sensor.heating_season, cooling_entity: binary_sensor.cooling_season }}\n  refit: {{ enabled: false }}\n{service}\n")).unwrap();
    p
}

/// Write the owner settings (kill switch, migration done).
pub fn arm(dir: &std::path::Path) {
    std::fs::write(dir.join("settings.json"), json!({"kill_switch": true, "kill_switch_migrated": true}).to_string()).unwrap();
}

/// Initial states of [`SITE`]: heaters heating at `heater_sp`, aircons off, lights off,
/// everybody home, `outdoor` °C, both season entities on.
pub fn seed_site(m: &MockHa, heater_sp: f64, outdoor: f64) {
    for r in SITE_ROOMS {
        m.set(&format!("climate.{r}_heater"), "heat", heater_attrs(heater_sp, 20.0), None, None);
        m.set(&format!("light.{r}_light"), "off", json!({}), None, None);
    }
    for r in SITE_AIRCONS {
        m.set(&format!("climate.{r}_aircon"), "off", aircon_attrs(25.0, 27.0), None, None);
    }
    for p in SITE_PERSONS {
        m.set(&format!("device_tracker.{p}_phone"), "home", json!({"source_type": "gps"}), None, None);
    }
    m.set("weather.home", "cloudy", json!({"temperature": outdoor, "wind_speed": 10.0, "wind_speed_unit": "km/h", "humidity": 60}), None, None);
    m.set("binary_sensor.heating_season", "on", json!({}), None, None);
    m.set("binary_sensor.cooling_season", "on", json!({}), None, None);
}

/// Start the service on `dir` against the mock.
pub async fn boot(dir: &std::path::Path, mock: &MockHa, dry_run: bool, mqtt: bool) -> ha_thermal_service::boot::Running {
    ha_thermal_service::boot::start(ha_thermal_service::boot::RunOpts {
        config: Some(dir.join("config.yaml")),
        data_dir: dir.to_path_buf(),
        dry_run: Some(dry_run),
        ha: mock.conn(),
        web: ha_thermal_service::boot::Web::Off,
        mqtt,
        clock: mock.clock.clone(),
    })
    .await
    .unwrap()
}
