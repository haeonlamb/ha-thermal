//! MQTT discovery: the add-on's entities in Home Assistant.
//!
//! * `switch.smart_heating_enabled`            kill switch (replaces input_boolean.smart_heating_enabled)
//! * `sensor.<room>_heating_target`            target + attributes (reason, occupancy, sleep_state, plan, status, hold_until)
//! * `switch.<room>_smart_heating`             per-room heating on/off
//! * `select.<room>_smart_cooling`             per-room cooling mode off/assist/auto (rooms with an aircon)
//! * `sensor.<room>_cooling_target`            recommended aircon setpoint (rooms with an aircon)
//! * `sensor.smart_heating_last_change`        last applied change (logbook-friendly text)
//! * `binary_sensor.smart_heating_safety_stop` latched safety stop
//!
//! Broker credentials come from the Supervisor services API (`services: mqtt:need`). In
//! observation mode (dry run) the MQTT task is never started: nothing is published.
//!
//! The task never waits on the broker: the rumqttc event loop is polled in its own task, messages
//! are handed over with `try_publish`, and everything not yet accepted waits in an [`Outbox`]
//! coalesced by topic (latest value wins), so memory stays bounded by the number of topics while
//! the broker is down. After every (re)connect the discovery configs and the last state of every
//! topic are published again.

use crate::app::{ControlMsg, Shared};
use crate::clock::Clock;
use ha_thermal_core::guard::CoolPermission;
use rumqttc::{AsyncClient, Event, EventLoop, LastWill, MqttOptions, Packet, QoS};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

/// Requests rumqttc buffers before `try_publish` reports it is full.
pub const REQUEST_CAP: usize = 256;
/// Wait after a connection error before the event loop retries (s).
pub const RECONNECT_S: f64 = 5.0;
/// Retry interval for messages the client did not accept yet (s).
pub const FLUSH_RETRY_S: f64 = 1.0;
/// Unique-id prefix of the shadow entities an earlier version published in dry run; their
/// retained discovery configs are removed on connect.
const LEGACY_SHADOW_UID: &str = "ha_thermal_dryrun";

/// One MQTT message to publish.
#[derive(Debug, Clone, PartialEq)]
pub struct Out {
    /// Topic.
    pub topic: String,
    /// Payload (empty = remove a retained message).
    pub payload: String,
    /// Retain flag.
    pub retain: bool,
}

/// Broker connection details.
#[derive(Debug, Clone)]
pub struct Broker {
    /// Host name.
    pub host: String,
    /// TCP port.
    pub port: u16,
    /// User name.
    pub username: Option<String>,
    /// Password (never logged).
    pub password: Option<String>,
}

/// Minimal HTTP GET against the Supervisor (plain HTTP inside the add-on network).
pub async fn supervisor_get(path: &str, token: &str) -> anyhow::Result<Value> {
    let mut s = tokio::net::TcpStream::connect("supervisor:80").await?;
    let req = format!("GET {path} HTTP/1.1\r\nHost: supervisor\r\nAuthorization: Bearer {token}\r\nConnection: close\r\nAccept: application/json\r\n\r\n");
    s.write_all(req.as_bytes()).await?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await?;
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = text.split_once("\r\n\r\n").ok_or_else(|| anyhow::anyhow!("bad response"))?;
    anyhow::ensure!(head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200"), "supervisor: {}", head.lines().next().unwrap_or(""));
    let body = if head.to_ascii_lowercase().contains("transfer-encoding: chunked") { dechunk(body) } else { body.to_string() };
    Ok(serde_json::from_str(&body)?)
}

fn dechunk(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some((len, r)) = rest.split_once("\r\n") {
        let n = usize::from_str_radix(len.trim(), 16).unwrap_or(0);
        if n == 0 || r.len() < n {
            break;
        }
        out.push_str(&r[..n]);
        rest = r[n..].trim_start_matches("\r\n");
    }
    out
}

/// Broker credentials from the Supervisor services API (needs `services: mqtt:need`).
pub async fn broker_from_supervisor() -> anyhow::Result<Broker> {
    let token = std::env::var("SUPERVISOR_TOKEN")?;
    let v = supervisor_get("/services/mqtt", &token).await?;
    let d = &v["data"];
    Ok(Broker {
        host: d["host"].as_str().unwrap_or("core-mosquitto").to_string(),
        port: d["port"].as_u64().unwrap_or(1883) as u16,
        username: d["username"].as_str().map(|s| s.to_string()),
        password: d["password"].as_str().map(|s| s.to_string()),
    })
}

/// Topic layout and entity ids.
pub struct Names {
    /// State/command topic prefix.
    pub base: String,
    /// Discovery prefix.
    pub disc: String,
    /// Unique-id prefix and device identifier.
    pub uid: String,
}

impl Names {
    /// Names from the service configuration.
    pub fn new(sh: &Shared) -> Names {
        Names { base: sh.svc.mqtt.topic_prefix.clone(), disc: sh.svc.mqtt.discovery_prefix.clone(), uid: "ha_thermal".into() }
    }
    fn eid(&self, domain: &str, normal: &str) -> String {
        format!("{domain}.{normal}")
    }
    /// Availability topic (birth "online", last will "offline").
    pub fn status(&self) -> String {
        format!("{}/status", self.base)
    }
    /// Topic on which Home Assistant announces its own start ("online").
    fn ha_status(&self) -> String {
        format!("{}/status", self.disc)
    }
    fn config_topic(&self, uid: &str, component: &str, object: &str) -> String {
        format!("{}/{component}/{uid}/{object}/config", self.disc)
    }
}

/// One discovered entity.
struct Entity {
    component: &'static str,
    object: String,
    config: Value,
}

fn entities(sh: &Shared, n: &Names) -> Vec<Entity> {
    let dev = json!({"identifiers": [n.uid], "name": "스마트 난방", "manufacturer": "ha-thermal", "model": "Home Assistant add-on", "sw_version": env!("CARGO_PKG_VERSION")});
    let avail = json!([{"topic": n.status()}]);
    let mut out = Vec::new();
    let mut push = |component: &'static str, object: &str, config: Value| out.push(Entity { component, object: object.to_string(), config });
    push(
        "switch",
        "enabled",
        json!({
            "name": null, "unique_id": format!("{}_enabled", n.uid), "default_entity_id": n.eid("switch", "smart_heating_enabled"),
            "command_topic": format!("{}/enabled/set", n.base), "state_topic": format!("{}/enabled/state", n.base),
            "icon": "mdi:home-thermometer", "availability": avail, "device": dev,
        }),
    );
    push(
        "sensor",
        "last_change",
        json!({
            "name": "마지막 변경", "unique_id": format!("{}_last_change", n.uid), "default_entity_id": n.eid("sensor", "smart_heating_last_change"),
            "state_topic": format!("{}/last_change/state", n.base), "icon": "mdi:history", "availability": avail, "device": dev,
        }),
    );
    push(
        "binary_sensor",
        "safety_stop",
        json!({
            "name": "안전 정지", "unique_id": format!("{}_safety_stop", n.uid), "default_entity_id": n.eid("binary_sensor", "smart_heating_safety_stop"),
            "state_topic": format!("{}/safety/state", n.base), "json_attributes_topic": format!("{}/safety/attr", n.base),
            "device_class": "problem", "availability": avail, "device": dev,
        }),
    );
    for rc in &sh.cfg.rooms {
        let r = &rc.id;
        push(
            "sensor",
            &format!("{r}_heating_target"),
            json!({
                "name": format!("{} 난방 목표", rc.name_ko), "unique_id": format!("{}_{r}_heating_target", n.uid),
                "default_entity_id": n.eid("sensor", &format!("{r}_heating_target")),
                "state_topic": format!("{}/{r}/target/state", n.base), "json_attributes_topic": format!("{}/{r}/target/attr", n.base),
                "availability": [{"topic": n.status()}, {"topic": format!("{}/{r}/target/avail", n.base)}], "availability_mode": "all",
                "unit_of_measurement": "°C", "device_class": "temperature", "state_class": "measurement", "suggested_display_precision": 0,
                "icon": "mdi:thermostat-auto", "device": dev,
            }),
        );
        push(
            "switch",
            &format!("{r}_heating"),
            json!({
                "name": format!("{} 스마트 난방", rc.name_ko), "unique_id": format!("{}_{r}_heating", n.uid),
                "default_entity_id": n.eid("switch", &format!("{r}_smart_heating")),
                "command_topic": format!("{}/{r}/heating/set", n.base), "state_topic": format!("{}/{r}/heating/state", n.base),
                "icon": "mdi:radiator", "entity_category": "config", "availability": avail, "device": dev,
            }),
        );
        if rc.aircon.is_some() {
            push(
                "select",
                &format!("{r}_cooling"),
                json!({
                    "name": format!("{} 스마트 냉방", rc.name_ko), "unique_id": format!("{}_{r}_cooling", n.uid),
                    "default_entity_id": n.eid("select", &format!("{r}_smart_cooling")),
                    "command_topic": format!("{}/{r}/cooling/set", n.base), "state_topic": format!("{}/{r}/cooling/state", n.base),
                    "options": ["off", "assist", "auto"], "icon": "mdi:snowflake-thermometer", "entity_category": "config",
                    "availability": avail, "device": dev,
                }),
            );
            push(
                "sensor",
                &format!("{r}_cooling_target"),
                json!({
                    "name": format!("{} 냉방 목표", rc.name_ko), "unique_id": format!("{}_{r}_cooling_target", n.uid),
                    "default_entity_id": n.eid("sensor", &format!("{r}_cooling_target")),
                    "state_topic": format!("{}/{r}/cool_target/state", n.base), "json_attributes_topic": format!("{}/{r}/cool_target/attr", n.base),
                    "availability": [{"topic": n.status()}, {"topic": format!("{}/{r}/cool_target/avail", n.base)}], "availability_mode": "all",
                    "unit_of_measurement": "°C", "device_class": "temperature", "state_class": "measurement", "icon": "mdi:snowflake", "device": dev,
                }),
            );
        }
    }
    out
}

/// Retained discovery configs for every entity, and the birth message.
pub fn discovery(sh: &Shared, n: &Names) -> Vec<Out> {
    let mut out: Vec<Out> = entities(sh, n)
        .into_iter()
        .map(|e| Out { topic: n.config_topic(&n.uid, e.component, &e.object), payload: e.config.to_string(), retain: true })
        .collect();
    out.push(Out { topic: n.status(), payload: "online".into(), retain: true });
    out
}

/// Empty retained payloads that remove the shadow entities an earlier version published in dry
/// run (migration; harmless where they never existed).
pub fn legacy_shadow_cleanup(sh: &Shared, n: &Names) -> Vec<Out> {
    entities(sh, n)
        .into_iter()
        .map(|e| Out { topic: n.config_topic(LEGACY_SHADOW_UID, e.component, &e.object), payload: String::new(), retain: true })
        .collect()
}

/// Messages waiting for the MQTT client, coalesced by topic (latest wins), plus the last
/// published message per topic (republished after a reconnect). Both are bounded by the number
/// of distinct topics, however long the broker is away.
#[derive(Debug, Default)]
pub struct Outbox {
    pending: BTreeMap<String, Out>,
    published: HashMap<String, Out>,
}

impl Outbox {
    /// Queue a message; an unchanged value of an already published topic is skipped.
    pub fn push(&mut self, o: Out) {
        let unchanged = self.published.get(&o.topic).is_some_and(|p| *p == o);
        if unchanged && !self.pending.contains_key(&o.topic) {
            return;
        }
        self.pending.insert(o.topic.clone(), o);
    }

    /// After a reconnect: publish the last value of every topic again.
    pub fn requeue_published(&mut self) {
        for (topic, o) in self.published.drain() {
            self.pending.entry(topic).or_insert(o);
        }
    }

    /// Hand pending messages to `publish` until it refuses one; returns how many were taken.
    pub fn flush(&mut self, mut publish: impl FnMut(&Out) -> bool) -> usize {
        let mut taken = 0;
        while let Some((topic, o)) = self.pending.pop_first() {
            if !publish(&o) {
                self.pending.insert(topic, o);
                break;
            }
            self.published.insert(topic, o);
            taken += 1;
        }
        taken
    }

    /// Messages not yet accepted by the client.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }
}

/// Connection events from the event-loop task.
#[derive(Debug)]
enum Link {
    Up,
    Down(String),
    Message { topic: String, payload: String },
}

/// Poll the rumqttc event loop forever (its own task, so the publisher never waits on it).
async fn poll_events(mut ev: EventLoop, tx: mpsc::Sender<Link>, clock: Clock) {
    loop {
        let link = match ev.poll().await {
            Ok(Event::Incoming(Packet::ConnAck(_))) => Link::Up,
            Ok(Event::Incoming(Packet::Publish(p))) => {
                Link::Message { topic: p.topic.clone(), payload: String::from_utf8_lossy(&p.payload).trim().to_string() }
            }
            Ok(_) => continue,
            Err(e) => {
                let sent = tx.send(Link::Down(e.to_string())).await;
                clock.sleep(RECONNECT_S).await;
                if sent.is_err() {
                    return;
                }
                continue;
            }
        };
        if tx.send(link).await.is_err() {
            return;
        }
    }
}

fn options(n: &Names, broker: &Broker) -> MqttOptions {
    let mut opts = MqttOptions::new(format!("{}-{}", n.uid, std::process::id()), broker.host.clone(), broker.port);
    opts.set_keep_alive(Duration::from_secs(30));
    opts.set_max_packet_size(512 * 1024, 512 * 1024);
    if let (Some(u), Some(p)) = (&broker.username, &broker.password) {
        opts.set_credentials(u, p);
    }
    opts.set_last_will(LastWill::new(n.status(), "offline", QoS::AtLeastOnce, true));
    opts
}

/// A command received on one of our command topics.
fn command(n: &Names, topic: &str, payload: &str) -> Option<ControlMsg> {
    let on = payload.eq_ignore_ascii_case("on");
    if topic == format!("{}/enabled/set", n.base) {
        return Some(ControlMsg::KillSwitch(on, None));
    }
    let rest = topic.strip_prefix(&format!("{}/", n.base))?;
    match rest.split('/').collect::<Vec<_>>().as_slice() {
        [room, "heating", "set"] => Some(ControlMsg::RoomHeating(room.to_string(), on, None)),
        [room, "cooling", "set"] => {
            let mode = match payload {
                "off" => CoolPermission::Off,
                "assist" => CoolPermission::Assist,
                "auto" => CoolPermission::Auto,
                _ => return None,
            };
            Some(ControlMsg::RoomCooling(room.to_string(), mode, None))
        }
        _ => None,
    }
}

/// Forward a message to the controller without waiting (a busy controller drops it, logged).
fn tell(sh: &Shared, m: ControlMsg) {
    if sh.ctl.try_send(m).is_err() {
        tracing::warn!("controller busy; MQTT command dropped");
    }
}

fn on_link(sh: &Shared, n: &Names, client: &AsyncClient, outbox: &mut Outbox, link: Link) {
    match link {
        Link::Up => {
            sh.mqtt_connected.store(true, Ordering::SeqCst);
            tracing::info!("MQTT connected");
            let subs = [format!("{}/enabled/set", n.base), format!("{}/+/heating/set", n.base), format!("{}/+/cooling/set", n.base), n.ha_status()];
            for s in subs {
                if let Err(e) = client.try_subscribe(s, QoS::AtLeastOnce) {
                    tracing::warn!("MQTT subscribe: {e}");
                }
            }
            outbox.requeue_published();
            legacy_shadow_cleanup(sh, n).into_iter().chain(discovery(sh, n)).for_each(|o| outbox.push(o));
        }
        Link::Down(e) => {
            if sh.mqtt_connected.swap(false, Ordering::SeqCst) {
                tracing::warn!("MQTT disconnected: {e}");
            } else {
                tracing::debug!("MQTT: {e}");
            }
        }
        Link::Message { topic, payload } if topic == n.ha_status() => {
            if payload == "online" {
                discovery(sh, n).into_iter().for_each(|o| outbox.push(o));
                outbox.requeue_published();
                tell(sh, ControlMsg::Republish);
            }
        }
        Link::Message { topic, payload } => {
            if let Some(m) = command(n, &topic, &payload) {
                tell(sh, m);
            }
        }
    }
}

/// MQTT task: publish discovery and states, forward commands to the controller. Never blocks
/// on the broker.
pub async fn run(sh: Arc<Shared>, broker: Broker, mut rx: mpsc::Receiver<Out>) {
    let n = Names::new(&sh);
    let (client, ev) = AsyncClient::new(options(&n, &broker), REQUEST_CAP);
    let (link_tx, mut link_rx) = mpsc::channel(64);
    let poller = tokio::spawn(poll_events(ev, link_tx, sh.clock.clone()));
    let mut outbox = Outbox::default();
    loop {
        let retry = outbox.pending() > 0;
        tokio::select! {
            o = rx.recv() => match o {
                Some(o) => outbox.push(o),
                None => break,
            },
            l = link_rx.recv() => match l {
                Some(l) => on_link(&sh, &n, &client, &mut outbox, l),
                None => break,
            },
            _ = sh.clock.sleep(FLUSH_RETRY_S), if retry => {}
        }
        outbox.flush(|o| client.try_publish(o.topic.clone(), QoS::AtLeastOnce, o.retain, o.payload.clone()).is_ok());
    }
    poller.abort();
    tracing::error!("MQTT task stopped");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn out(topic: &str, payload: &str) -> Out {
        Out { topic: topic.into(), payload: payload.into(), retain: true }
    }

    #[test]
    fn the_outbox_coalesces_by_topic_and_republishes_after_a_reconnect() {
        let mut ob = Outbox::default();
        for i in 0..10_000 {
            ob.push(out(&format!("t/{}", i % 7), &i.to_string()));
        }
        assert_eq!(ob.pending(), 7, "bounded by the number of topics");
        assert_eq!(ob.flush(|_| false), 0, "client full: nothing taken, nothing lost");
        assert_eq!(ob.pending(), 7);
        let mut sent = Vec::new();
        assert_eq!(
            ob.flush(|o| {
                sent.push(o.clone());
                true
            }),
            7
        );
        assert!(sent.contains(&out("t/0", "9996")), "latest value wins");
        ob.push(out("t/0", "9996"));
        assert_eq!(ob.pending(), 0, "an unchanged value is not sent again");
        ob.requeue_published();
        assert_eq!(ob.pending(), 7, "reconnect: every topic again");
    }

    fn shared(dir: &str) -> Arc<Shared> {
        let (ctl, _rx) = mpsc::channel(8);
        let data = std::env::temp_dir().join(format!("hat-mqtt-{dir}-{}", std::process::id()));
        let cfg = Arc::new(ha_thermal_core::config::Config::default());
        Arc::new(Shared::new(Clock::real(), cfg, Arc::new(crate::settings::ServiceCfg::default()), data, HashSet::new(), ctl))
    }

    /// Regression: `publish().await` ran in the loop that polled the connection, so with the
    /// broker down the 256-slot request queue filled and the task hung for good.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hung_broker_never_blocks_the_task() {
        // a "broker" that accepts the TCP connection and never answers
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let hold = tokio::spawn(async move {
            let mut socks = Vec::new();
            while let Ok((s, _)) = l.accept().await {
                socks.push(s);
            }
        });
        let sh = shared("hung");
        let (tx, rx) = mpsc::channel(64);
        let task = tokio::spawn(run(sh.clone(), Broker { host: "127.0.0.1".into(), port, username: None, password: None }, rx));
        let flood = async {
            for i in 0..20_000 {
                tx.send(out(&format!("ha_thermal/{}/state", i % 50), &i.to_string())).await.unwrap();
            }
        };
        tokio::time::timeout(Duration::from_secs(20), flood).await.expect("the task keeps draining while the broker is down");
        assert!(!task.is_finished());
        assert!(!sh.mqtt_connected.load(Ordering::SeqCst));
        task.abort();
        hold.abort();
    }
}
