//! In-memory copy of the Home Assistant states the service watches, plus context bookkeeping to
//! tell our own changes from people and other automations.
//!
//! Origin of a change (heater/aircon setpoint, light activity):
//! 1. context id = one of our call_service contexts -> ours;
//! 2. the new state is (part of) the echo of a command we sent to that entity in the last 120 s
//!    -> ours. An echo moves only the attributes the command targets, and only from their value
//!    before the command to the commanded one (never back), leaving every other attribute
//!    (setpoint, preset, power, fan) as it was. A device may report the echo in several updates
//!    (a wall pad: preset first, then setpoint 10); the command is forgotten once its end state is
//!    complete, so a later change by a person is never ours;
//! 3. context has a parent, or is the run context of an automation/script -> automation;
//! 4. context has a user -> human (HA UI / app);
//! 5. otherwise (wall pad, physical switch, HomeKit) -> human.
//!
//! Location attributes are dropped on ingest (person / device_tracker / zone keep their state only).

use crate::ha::parse_iso;
use ha_thermal_core::policy::Origin;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

/// A device report equal to a command we sent within this window is our echo (s).
pub const ECHO_WINDOW_S: f64 = 120.0;
/// Our call_service context ids are remembered this long (s).
pub const OUR_CONTEXT_KEEP_S: f64 = 6.0 * 3600.0;
/// Automation / script run contexts are remembered this long (s).
pub const AUTOMATION_CONTEXT_KEEP_S: f64 = 3600.0;

/// Context of a state change.
#[derive(Debug, Clone, Default)]
pub struct Ctx {
    /// Context id.
    pub id: String,
    /// Parent context (set when caused by an automation triggered by an event).
    pub parent: Option<String>,
    /// User who caused the change (HA UI / app).
    pub user: Option<String>,
}

/// A watched entity state.
#[derive(Debug, Clone, Default)]
pub struct Ent {
    /// State string.
    pub state: String,
    /// Attributes (empty for person / device_tracker / zone).
    pub attrs: Value,
    /// Last state change (unix seconds).
    pub last_changed: f64,
    /// Last update of state or attributes (unix seconds).
    pub last_updated: f64,
    /// Last report, even without change (unix seconds).
    pub last_reported: f64,
    /// Context of the last change.
    pub ctx: Ctx,
}

impl Ent {
    /// Not unavailable / unknown.
    pub fn available(&self) -> bool {
        !matches!(self.state.as_str(), "unavailable" | "unknown" | "")
    }
    /// Numeric attribute.
    pub fn num(&self, k: &str) -> Option<f64> {
        self.attrs.get(k).and_then(|v| v.as_f64())
    }
    /// String attribute.
    pub fn str_attr(&self, k: &str) -> Option<&str> {
        self.attrs.get(k).and_then(|v| v.as_str())
    }
    /// Numeric state.
    pub fn state_f(&self) -> Option<f64> {
        self.state.parse::<f64>().ok().filter(|v| v.is_finite())
    }
}

/// What a command we sent should change on its entity.
#[derive(Debug, Clone, PartialEq)]
pub enum Expect {
    /// The setpoint (`temperature`) becomes this value.
    Setpoint(f64),
    /// The heater enters away (preset "away", or the wall-pad convention setpoint <= 10).
    AwayOn,
    /// The heater leaves away.
    AwayOff,
    /// The HVAC mode (entity state) becomes this.
    HvacMode(String),
    /// The `preset_mode` becomes this.
    Preset(String),
    /// The `fan_mode` becomes this.
    FanMode(String),
    /// A switch (e.g. wind-free) turns on (true) or off.
    Switch(bool),
}

/// The attributes of an entity right before a command (those the command does not target must
/// still have these values in its echo).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Baseline {
    /// State (HVAC mode / switch state).
    pub state: String,
    /// Setpoint (`temperature`).
    pub sp: Option<f64>,
    /// `preset_mode`.
    pub preset: Option<String>,
    /// `fan_mode`.
    pub fan: Option<String>,
}

impl Baseline {
    /// The baseline of an entity state (missing entity = empty baseline).
    pub fn of(e: Option<&Ent>) -> Baseline {
        e.map(|e| Baseline {
            state: e.state.clone(),
            sp: e.num("temperature"),
            preset: e.str_attr("preset_mode").map(str::to_string),
            fan: e.str_attr("fan_mode").map(str::to_string),
        })
        .unwrap_or_default()
    }
}

/// The attributes of an echo that are already at their commanded value.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Reached {
    state: bool,
    sp: bool,
    preset: bool,
    fan: bool,
}

impl Reached {
    /// Every attribute reached in `earlier` is still reached (an echo never moves back).
    fn keeps(&self, earlier: &Reached) -> bool {
        (self.state || !earlier.state) && (self.sp || !earlier.sp) && (self.preset || !earlier.preset) && (self.fan || !earlier.fan)
    }
}

/// A command we sent (to recognise its echo when Home Assistant reports it without our context).
#[derive(Debug, Clone)]
pub struct SentCmd {
    /// Entity called.
    pub entity: String,
    /// When (unix seconds).
    pub ts: f64,
    /// What the command changes.
    pub expect: Expect,
    /// The entity right before the command.
    pub before: Baseline,
    /// targeted attributes already reported at their commanded value
    reached: Reached,
}

fn same_sp(a: Option<f64>, b: Option<f64>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => (x - y).abs() < 0.01,
        (None, None) => true,
        _ => false,
    }
}

impl SentCmd {
    /// A sent command whose echo is still to come.
    pub fn new(entity: String, ts: f64, expect: Expect, before: Baseline) -> SentCmd {
        SentCmd { entity, ts, expect, before, reached: Reached::default() }
    }

    /// Judge a state update. `Some((reached, done))` if it is (part of) this command's echo:
    /// every targeted attribute is at its baseline or its commanded value, none that was already
    /// reached moved back, and no other attribute changed; `done` = the commanded end state is
    /// complete. Only an away entry may move the setpoint (wall pads report 10 while in away),
    /// and it may arrive in two updates (preset, then setpoint).
    fn judge(&self, new: &Ent) -> Option<(Reached, bool)> {
        let b = &self.before;
        let sp = new.num("temperature");
        let preset = new.str_attr("preset_mode");
        let fan = new.str_attr("fan_mode");
        let keep = Reached { state: new.state == b.state, sp: same_sp(sp, b.sp), preset: preset == b.preset.as_deref(), fan: fan == b.fan.as_deref() };
        let at = match &self.expect {
            Expect::Setpoint(v) => Reached { sp: same_sp(sp, Some(*v)), ..Reached::default() },
            Expect::AwayOn => Reached { preset: preset == Some("away"), sp: sp.is_some_and(|v| v <= 10.0), ..Reached::default() },
            Expect::AwayOff => Reached { preset: preset != Some("away"), ..Reached::default() },
            Expect::HvacMode(m) => Reached { state: new.state == *m, ..Reached::default() },
            Expect::Preset(p) => Reached { preset: preset == Some(p.as_str()), ..Reached::default() },
            Expect::FanMode(f) => Reached { fan: fan == Some(f.as_str()), ..Reached::default() },
            Expect::Switch(on) => Reached { state: (new.state == "on") == *on, ..Reached::default() },
        };
        let target = self.targets();
        let allowed = |t: bool, at: bool, kept: bool| if t { at || kept } else { kept };
        let ok = allowed(target.state, at.state, keep.state)
            && allowed(target.sp, at.sp, keep.sp)
            && allowed(target.preset, at.preset, keep.preset)
            && allowed(target.fan, at.fan, keep.fan);
        let done = (!target.state || at.state) && (!target.sp || at.sp) && (!target.preset || at.preset) && (!target.fan || at.fan);
        (ok && at.keeps(&self.reached)).then_some((at, done))
    }

    /// The attributes the command targets.
    fn targets(&self) -> Reached {
        match &self.expect {
            Expect::Setpoint(_) => Reached { sp: true, ..Reached::default() },
            Expect::AwayOn => Reached { preset: true, sp: true, ..Reached::default() },
            Expect::AwayOff | Expect::Preset(_) => Reached { preset: true, ..Reached::default() },
            Expect::HvacMode(_) | Expect::Switch(_) => Reached { state: true, ..Reached::default() },
            Expect::FanMode(_) => Reached { fan: true, ..Reached::default() },
        }
    }
}

/// The service's copy of the watched states.
#[derive(Default)]
pub struct Store {
    /// Entity states by id.
    pub ents: HashMap<String, Ent>,
    /// Entities kept (everything else is ignored).
    pub watched: HashSet<String>,
    /// Context ids of our own service calls (with time).
    pub ours: HashMap<String, f64>,
    /// Run contexts of automations and scripts (with time).
    pub automation_ctx: HashMap<String, f64>,
    /// Recent commands for echo recognition.
    pub sent: Vec<SentCmd>,
}

fn ctx_of(v: &Value) -> Ctx {
    match v {
        Value::String(s) => Ctx { id: s.clone(), ..Default::default() },
        Value::Object(_) => Ctx {
            id: v["id"].as_str().unwrap_or("").to_string(),
            parent: v["parent_id"].as_str().map(|s| s.to_string()),
            user: v["user_id"].as_str().map(|s| s.to_string()),
        },
        _ => Ctx::default(),
    }
}

/// Parse a Home Assistant state object (location attributes dropped).
pub fn parse_state(v: &Value) -> Option<(String, Ent)> {
    let id = v["entity_id"].as_str()?.to_string();
    let domain = id.split('.').next().unwrap_or("");
    let attrs = if matches!(domain, "person" | "device_tracker" | "zone") { Value::Object(Default::default()) } else { v["attributes"].clone() };
    let lc = v["last_changed"].as_str().and_then(parse_iso).unwrap_or(0.0);
    let lu = v["last_updated"].as_str().and_then(parse_iso).unwrap_or(lc);
    let lr = v["last_reported"].as_str().and_then(parse_iso).unwrap_or(lu);
    Some((
        id,
        Ent { state: v["state"].as_str().unwrap_or("").to_string(), attrs, last_changed: lc, last_updated: lu, last_reported: lr, ctx: ctx_of(&v["context"]) },
    ))
}

impl Store {
    /// An empty store for the given entities.
    pub fn new(watched: HashSet<String>) -> Store {
        Store { watched, ..Default::default() }
    }

    /// State of an entity.
    pub fn get(&self, id: &str) -> Option<&Ent> {
        self.ents.get(id)
    }

    /// Load a get_states snapshot.
    pub fn load_snapshot(&mut self, states: &[Value]) {
        for s in states {
            if let Some((id, e)) = parse_state(s)
                && self.watched.contains(&id)
            {
                self.ents.insert(id, e);
            }
        }
    }

    /// Apply a state_changed event; returns (entity_id, old, new) for watched entities.
    pub fn apply_event(&mut self, data: &Value) -> Option<(String, Option<Ent>, Option<Ent>)> {
        let id = data["entity_id"].as_str()?.to_string();
        if !self.watched.contains(&id) {
            return None;
        }
        let new = if data["new_state"].is_null() { None } else { parse_state(&data["new_state"]).map(|x| x.1) };
        let old = match &new {
            Some(n) => self.ents.insert(id.clone(), n.clone()),
            None => self.ents.remove(&id),
        };
        Some((id, old, new))
    }

    /// Remember the context of our own call.
    pub fn note_ours(&mut self, ctx_id: &str, ts: f64) {
        self.ours.insert(ctx_id.to_string(), ts);
    }

    /// Remember an automation/script run context.
    pub fn note_automation(&mut self, ctx: &Value, ts: f64) {
        let c = ctx_of(ctx);
        if !c.id.is_empty() {
            self.automation_ctx.insert(c.id, ts);
        }
    }

    /// Remember a command for echo recognition.
    pub fn note_sent(&mut self, s: SentCmd) {
        self.sent.push(s);
    }

    /// Forget old contexts and commands.
    pub fn prune(&mut self, now: f64) {
        self.ours.retain(|_, t| now - *t < OUR_CONTEXT_KEEP_S);
        self.automation_ctx.retain(|_, t| now - *t < AUTOMATION_CONTEXT_KEEP_S);
        self.sent.retain(|s| now - s.ts <= ECHO_WINDOW_S);
    }

    /// Was this context caused by an automation/script (not a person)?
    pub fn is_automation(&self, c: &Ctx) -> bool {
        c.parent.is_some() || self.automation_ctx.contains_key(&c.id)
    }

    /// Origin of the change that produced `new` on `entity`. A sent command whose echo this is
    /// is consumed (also when our context id already identifies the change), so it can match
    /// only once.
    pub fn classify(&mut self, entity: &str, new: &Ent, now: f64) -> Origin {
        let echo = self.take_echo(entity, new, now);
        if echo || self.ours.contains_key(&new.ctx.id) {
            Origin::Ours
        } else if self.is_automation(&new.ctx) {
            Origin::Automation
        } else {
            Origin::Human
        }
    }

    /// Advance the newest pending command this update is (part of) the echo of; the command is
    /// forgotten once its end state is complete (or when its echo window expires).
    fn take_echo(&mut self, entity: &str, new: &Ent, now: f64) -> bool {
        let hit = self.sent.iter().enumerate().rev().find_map(|(i, s)| {
            let fresh = s.entity == entity && now - s.ts <= ECHO_WINDOW_S;
            fresh.then(|| s.judge(new)).flatten().map(|j| (i, j))
        });
        let Some((i, (reached, done))) = hit else { return false };
        if done {
            self.sent.remove(i);
        } else if let Some(s) = self.sent.get_mut(i) {
            s.reached = reached;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn st(t: f64, ctx: Value) -> Value {
        json!({"entity_id": "climate.x_heater", "state": "heat", "attributes": {"temperature": t, "preset_mode": "none"},
               "last_changed": "2026-11-27T15:20:00+00:00", "last_updated": "2026-11-27T15:20:00+00:00", "context": ctx})
    }

    fn sent(expect: Expect, before: &Value, ts: f64) -> SentCmd {
        let e = parse_state(before).map(|x| x.1);
        SentCmd::new("climate.x_heater".into(), ts, expect, Baseline::of(e.as_ref()))
    }

    fn heater(sp: f64, preset: &str, ctx: Value) -> Ent {
        let v = json!({"entity_id": "climate.x_heater", "state": "heat", "attributes": {"temperature": sp, "preset_mode": preset},
                       "last_changed": "2026-11-27T15:20:00+00:00", "context": ctx});
        parse_state(&v).map(|x| x.1).unwrap_or_default()
    }

    #[test]
    fn origin_classification() {
        let mut s = Store::new(["climate.x_heater".to_string()].into_iter().collect());
        let now = 1795792800.0;
        // our context id
        s.note_ours("C1", now);
        let (_, e) = parse_state(&st(20.0, json!({"id": "C1", "parent_id": null, "user_id": null}))).unwrap();
        assert_eq!(s.classify("climate.x_heater", &e, now), Origin::Ours);
        // device echo of our command with a fresh context
        s.note_sent(sent(Expect::Setpoint(21.0), &st(20.0, json!({"id": "C1"})), now - 5.0));
        let (_, e) = parse_state(&st(21.0, json!({"id": "C2"}))).unwrap();
        assert_eq!(s.classify("climate.x_heater", &e, now), Origin::Ours);
        // another value without a matching command: wall pad -> human
        let (_, e) = parse_state(&st(23.0, json!({"id": "C3"}))).unwrap();
        assert_eq!(s.classify("climate.x_heater", &e, now), Origin::Human);
        // HA app user
        let (_, e) = parse_state(&st(23.0, json!({"id": "C4", "user_id": "u"}))).unwrap();
        assert_eq!(s.classify("climate.x_heater", &e, now), Origin::Human);
        // automation: parent set, or a known automation run context
        let (_, e) = parse_state(&st(23.0, json!({"id": "C5", "parent_id": "P"}))).unwrap();
        assert_eq!(s.classify("climate.x_heater", &e, now), Origin::Automation);
        s.note_automation(&json!({"id": "C6", "parent_id": null, "user_id": null}), now);
        let (_, e) = parse_state(&st(23.0, json!({"id": "C6"}))).unwrap();
        assert_eq!(s.classify("climate.x_heater", &e, now), Origin::Automation);
        // stale command does not count as echo
        s.note_sent(sent(Expect::Setpoint(21.0), &st(20.0, json!({"id": "C1"})), now));
        let (_, e) = parse_state(&st(21.0, json!({"id": "C7"}))).unwrap();
        assert_eq!(s.classify("climate.x_heater", &e, now + 300.0), Origin::Human);
    }

    /// Regression: our away exit was recorded without a setpoint, so for 120 s any change with
    /// preset "none" counted as ours - a person raising the wall pad right after it was fought.
    #[test]
    fn a_person_changing_the_heater_right_after_our_away_exit_is_human() {
        let mut s = Store::new(["climate.x_heater".to_string()].into_iter().collect());
        let now = 1795792800.0;
        let in_away = json!({"entity_id": "climate.x_heater", "state": "heat", "attributes": {"temperature": 10, "preset_mode": "away"},
                             "last_changed": "2026-11-27T15:20:00+00:00", "context": {"id": "A"}});
        s.note_sent(sent(Expect::AwayOff, &in_away, now));
        // 90 s later a person turns the wall pad up to 23 (no context user/parent)
        let wallpad = heater(23.0, "none", json!({"id": "WALLPAD1", "parent_id": null, "user_id": null}));
        assert_eq!(s.classify("climate.x_heater", &wallpad, now + 90.0), Origin::Human);
    }

    #[test]
    fn an_echo_matches_once_and_only_on_the_targeted_attribute() {
        let mut s = Store::new(["climate.x_heater".to_string()].into_iter().collect());
        let now = 1795792800.0;
        // away kept the real setpoint (preset-only devices): exit echo = preset none, same setpoint
        let in_away = json!({"entity_id": "climate.x_heater", "state": "heat", "attributes": {"temperature": 20, "preset_mode": "away"},
                             "last_changed": "2026-11-27T15:20:00+00:00", "context": {"id": "A"}});
        s.note_sent(sent(Expect::AwayOff, &in_away, now));
        assert_eq!(s.classify("climate.x_heater", &heater(20.0, "none", json!({"id": "E1"})), now + 2.0), Origin::Ours, "the echo");
        assert_eq!(s.classify("climate.x_heater", &heater(20.0, "none", json!({"id": "E2"})), now + 30.0), Origin::Human, "consumed");
        // an echo recognised by our context id consumes the record too
        s.note_ours("C9", now);
        s.note_sent(sent(Expect::Setpoint(21.0), &st(20.0, json!({"id": "B"})), now));
        assert_eq!(s.classify("climate.x_heater", &heater(21.0, "none", json!({"id": "C9"})), now + 2.0), Origin::Ours);
        assert_eq!(s.classify("climate.x_heater", &heater(21.0, "none", json!({"id": "P1"})), now + 60.0), Origin::Human);
        // a preset command must not change the setpoint
        s.note_sent(sent(Expect::Preset("eco".into()), &st(20.0, json!({"id": "B"})), now));
        assert_eq!(s.classify("climate.x_heater", &heater(22.0, "eco", json!({"id": "P2"})), now + 2.0), Origin::Human);
        assert_eq!(s.classify("climate.x_heater", &heater(20.0, "eco", json!({"id": "P3"})), now + 3.0), Origin::Ours);
        // the wall-pad away convention: the setpoint may drop to 10 with the away entry
        s.note_sent(sent(Expect::AwayOn, &st(20.0, json!({"id": "B"})), now));
        assert_eq!(s.classify("climate.x_heater", &heater(10.0, "away", json!({"id": "P4"})), now + 2.0), Origin::Ours);
    }

    /// Regression: a wall pad reporting our away entry in two updates (preset, then setpoint 10)
    /// without our context had the first update consume the record; the second was taken for a
    /// person and set a 6-h manual-away hold.
    #[test]
    fn a_two_step_away_echo_is_ours_and_a_reversal_is_not() {
        let mut s = Store::new(["climate.x_heater".to_string()].into_iter().collect());
        let now = 1795792800.0;
        s.note_sent(sent(Expect::AwayOn, &st(20.0, json!({"id": "B"})), now));
        assert_eq!(s.classify("climate.x_heater", &heater(20.0, "away", json!({"id": "E1"})), now + 6.0), Origin::Ours, "part 1: preset");
        assert_eq!(s.classify("climate.x_heater", &heater(10.0, "away", json!({"id": "E2"})), now + 8.0), Origin::Ours, "part 2: setpoint 10");
        assert!(s.sent.is_empty(), "complete: forgotten");
        // a person undoing it between the two parts is not ours
        s.note_sent(sent(Expect::AwayOn, &st(20.0, json!({"id": "B"})), now));
        assert_eq!(s.classify("climate.x_heater", &heater(20.0, "away", json!({"id": "E3"})), now + 6.0), Origin::Ours);
        assert_eq!(s.classify("climate.x_heater", &heater(20.0, "none", json!({"id": "P1"})), now + 20.0), Origin::Human, "moved back");
        // an unfinished echo expires with its window
        assert_eq!(s.classify("climate.x_heater", &heater(10.0, "away", json!({"id": "P2"})), now + ECHO_WINDOW_S + 1.0), Origin::Human);
        // our setpoint echo may not come with a preset change
        s.note_sent(sent(Expect::Setpoint(21.0), &st(20.0, json!({"id": "B"})), now));
        assert_eq!(s.classify("climate.x_heater", &heater(21.0, "away", json!({"id": "P3"})), now + 2.0), Origin::Human);
    }

    #[test]
    fn location_attributes_are_dropped() {
        let v = json!({"entity_id": "device_tracker.p", "state": "home", "attributes": {"latitude": 1.0, "longitude": 2.0, "battery_level": 50},
                       "last_changed": "2026-11-27T15:20:00+00:00", "context": {"id": "x"}});
        let (_, e) = parse_state(&v).unwrap();
        assert!(e.attrs.as_object().unwrap().is_empty());
    }
}
