//! The next-12-hour plan: the production policy (a clone of the live one) is run forward on a
//! synthetic observation stream (presence as now, no new activity, outdoor from yesterday's
//! profile shifted to today's level) against the fitted room models and the thermostat rule.
//! Same code as the controller, so the plan shows what the controller will actually do.

use ha_thermal_core::model::{self, DiscCache, Input};
use ha_thermal_core::policy::heating::{HeatingPolicy, Occ, RoomTarget};
use ha_thermal_core::policy::{Delivery, HeaterObs, IntentKind, Observation};
use ha_thermal_core::thermostat::Rule;
use ha_thermal_sim::scenarios::StoredModels;
use serde::Serialize;

/// A planned change of target or setpoint.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Change {
    /// When (unix seconds).
    pub ts: i64,
    /// Target after the change (°C).
    pub target: Option<f64>,
    /// Heater setpoint after the change (°C).
    pub setpoint: Option<i32>,
    /// Korean label (sleep stage, occupancy, or "설정 a→b").
    pub label: String,
}

/// The plan of one room for the next hours.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RoomPlan {
    /// 5-minute time grid (unix seconds).
    pub t: Vec<i64>,
    /// Predicted thermostat temperature (°C, from the fitted model).
    pub reading: Vec<Option<f32>>,
    /// Planned setpoint (°C).
    pub setpoint: Vec<Option<f32>>,
    /// Planned target (°C).
    pub target: Vec<Option<f32>>,
    /// Change points.
    pub changes: Vec<Change>,
}

fn label(t: &RoomTarget, ts: i64) -> String {
    let h = ha_thermal_core::time::kst_hour(ts);
    let night = !(NIGHT_END_H..NIGHT_START_H).contains(&h);
    match (t.occ, t.stage) {
        (Occ::Asleep, "early") => "수면 시작".into(),
        (Occ::Asleep, "deep") => "깊은 수면".into(),
        (Occ::Asleep, _) => "기상 준비".into(),
        (Occ::Away, _) => "집 비움".into(),
        (Occ::Absent | Occ::Idle, _) if night => "밤 절약".into(),
        (Occ::Absent, _) => "방 비어 있음".into(),
        (Occ::Unknown, _) => "재실 확인 중".into(),
        (Occ::Active, _) => "활동".into(),
        (Occ::Idle, _) => "평소".into(),
    }
}

/// Local hours bounding the night setback of unused rooms (same as the policy default).
const NIGHT_START_H: f64 = 23.0;
const NIGHT_END_H: f64 = 7.0;

/// One room's simulated plant and plan while the forecast runs.
struct RoomSim {
    /// the room's fitted model (looked up by room id), if any
    params: Option<ha_thermal_core::model::Params>,
    cache: DiscCache,
    /// model state (°C)
    x: [f64; 2],
    /// the heater calls for heat
    on: bool,
    /// (target, setpoint, label) at the previous minute
    last: (Option<f64>, Option<i32>, String),
    plan: RoomPlan,
}

impl RoomSim {
    fn temp(&self) -> Option<f64> {
        self.x[0].is_finite().then_some(self.x[0])
    }

    /// Advance the room model by one minute (the thermostat rule decides the heat call);
    /// `n_on` = rooms heating in the previous minute, this one included.
    fn physics(&mut self, rule: Rule, sp: Option<f64>, n_on: usize, inp: Input) {
        let (Some(p), Some(t)) = (&self.params, self.temp()) else { return };
        let others = n_on.saturating_sub(usize::from(self.on)) as f64;
        self.on = sp.is_some_and(|s| rule.step(self.on, t.round(), s));
        let inp = Input { u: if self.on { 1.0 } else { 0.0 }, n_other: others, ..inp };
        if inp.t_out.is_finite() {
            let d = self.cache.get(p, inp.wind);
            let f = p.forcing(&inp);
            let mut xn = model::step_mean(d, p.n(), &self.x, &f);
            if p.n() == 1 {
                xn[1] = xn[0];
            }
            self.x = xn;
        }
    }

    /// Record the minute: change points always, the 5-minute grid every fifth step.
    fn record(&mut self, k: i64, ts: i64, t: &RoomTarget, spi: Option<i32>) {
        let lab = label(t, ts);
        let changed = self.last.0 != t.target || self.last.1 != spi;
        if k > 0 && changed {
            let why =
                if self.last.1 != spi && self.last.0 == t.target { format!("설정 {}→{}", self.last.1.unwrap_or(0), spi.unwrap_or(0)) } else { lab.clone() };
            self.plan.changes.push(Change { ts, target: t.target, setpoint: spi, label: why });
        }
        self.last = (t.target, spi, lab);
        if k % 5 == 0 {
            self.plan.t.push(ts);
            self.plan.reading.push(self.temp().map(|v| v as f32));
            self.plan.setpoint.push(spi.map(|v| v as f32));
            self.plan.target.push(t.target.map(|v| v as f32));
        }
    }
}

/// Apply an intent to the simulated heater (as the device would).
fn apply(heater: &mut HeaterObs, kind: IntentKind) {
    match kind {
        IntentKind::SetTemp(v) => {
            heater.sp = v;
            heater.sp_raw = v;
        }
        IntentKind::AwayOn => {
            heater.away = true;
            heater.sp = 10;
        }
        IntentKind::AwayOff => {
            heater.away = false;
            heater.sp = heater.sp_raw;
        }
    }
}

/// Run the policy `hours` ahead: `t_out(ts)` gives the outdoor forecast, `solar(ts)` the
/// irradiance (kW/m²); room models are looked up by room id.
pub fn plan(
    live: &HeatingPolicy,
    obs: &Observation,
    models: Option<&StoredModels>,
    hours: f64,
    t_out: &dyn Fn(i64) -> f64,
    solar: &dyn Fn(i64) -> f64,
) -> Vec<RoomPlan> {
    let mut pol = live.clone();
    pol.log_cap = 10;
    let start = (obs.ts.div_euclid(60) + 1) * 60;
    let steps = (hours * 60.0) as i64;
    let rule = models.map(|m| m.rule).unwrap_or(Rule::LT_GE);
    let mut rooms: Vec<RoomSim> = live
        .layout
        .rooms
        .iter()
        .zip(&obs.rooms)
        .map(|(room, ro)| RoomSim {
            params: models.and_then(|m| m.models.iter().find(|x| x.room == room.id)).map(|m| m.params.clone()),
            cache: DiscCache::new(1.0 / 60.0, false),
            x: ro.reading.map(|v| [v as f64, v as f64 + 0.5]).unwrap_or([f64::NAN; 2]),
            on: false,
            last: (None, None, String::new()),
            plan: RoomPlan::default(),
        })
        .collect();
    let mut o = obs.clone();
    for k in 0..=steps {
        let ts = start + k * 60;
        o.ts = ts;
        o.t_out = t_out(ts);
        for (ro, sim) in o.rooms.iter_mut().zip(&rooms) {
            ro.sp_origin = None;
            ro.activity.on_any = false;
            ro.activity.on_human = false;
            ro.activity.auto_only = false;
            if let Some(t) = sim.temp() {
                ro.reading = Some(t.round() as i32);
            }
        }
        let (targets, intents) = pol.step(&o);
        for it in &intents {
            if let Some(h) = o.rooms.get_mut(it.room).and_then(|r| r.heater.as_mut()) {
                apply(h, it.kind);
            }
        }
        pol.feedback(ts, &intents.iter().map(|i| (i.clone(), Delivery::Applied)).collect::<Vec<_>>());
        let n_on = rooms.iter().filter(|r| r.on).count();
        let temps: Vec<f64> = rooms.iter().filter_map(RoomSim::temp).collect();
        let mean_all = temps.iter().sum::<f64>() / rooms.len().max(1) as f64;
        let inp =
            Input { t_out: o.t_out, wind: if o.wind_kmh.is_finite() { o.wind_kmh / 3.6 } else { 3.0 }, solar: solar(ts), t_oth: mean_all, ..Input::default() };
        for ((sim, ro), t) in rooms.iter_mut().zip(&o.rooms).zip(&targets) {
            sim.physics(rule, ro.heater.filter(|h| h.heat).map(|h| h.sp as f64), n_on, inp);
            sim.record(k, ts, t, ro.heater.map(|h| h.sp));
        }
    }
    rooms.into_iter().map(|r| r.plan).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ha_thermal_core::policy::heating::{HeatingParams, PolicyLayout, PolicyRoom};
    use ha_thermal_core::policy::{PersonObs, Presence, RoomObs};
    use ha_thermal_sim::scenarios::StoredModel;

    fn layout(ids: &[&str]) -> PolicyLayout {
        let rooms = ids
            .iter()
            .map(|id| PolicyRoom {
                id: id.to_string(),
                occupants: vec![0],
                trust: vec![0],
                presence: Default::default(),
                has_pc: false,
                shared: false,
                sleeper: None,
            })
            .collect();
        PolicyLayout { rooms, persons: vec!["p".into()], house_empty_persons: vec![] }
    }

    /// Regression: models were picked by position, so a models file in another room order
    /// planned each room with a different room's physics.
    #[test]
    fn room_models_are_matched_by_id() {
        let ids = ["a", "b"];
        let pol = HeatingPolicy::new(HeatingParams::generic(&[("a".into(), false), ("b".into(), false)]), layout(&ids));
        let room = RoomObs { heater: Some(HeaterObs::simple(true, false, 20)), reading: Some(20), enabled: true, ..Default::default() };
        let obs = Observation {
            ts: ha_thermal_core::time::parse_kst("2026-12-01 18:00").unwrap_or_default(),
            t_out: 0.0,
            wind_kmh: 5.0,
            heating_season: true,
            control_enabled: true,
            persons: vec![PersonObs { state: Presence::Home, trusted: true }],
            rooms: vec![room.clone(), room],
        };
        // only room "b" has a model, listed first
        let fitted = ha_thermal_core::fit::synthetic_room(3, 1.0, false).1;
        let models = StoredModels {
            rule: Rule::LT_GE,
            models: vec![StoredModel { room: "b".into(), params: fitted, channels: Default::default(), theta: vec![], cov_theta: vec![] }],
        };
        let plans = plan(&pol, &obs, Some(&models), 2.0, &|_| 0.0, &|_| 0.0);
        let moved = |p: &RoomPlan| p.reading.iter().flatten().any(|v| (*v - 20.0).abs() > 0.01);
        assert!(!moved(&plans[0]), "room a has no model: no prediction of its own");
        assert!(moved(&plans[1]), "room b uses its model");
    }
}
