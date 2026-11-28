//! Live Home Assistant state -> policy observations (the same `Observation` the simulator builds).

use crate::store::{Ent, Store};
use ha_thermal_core::config::{Config, RoomCfg};
use ha_thermal_core::policy::{ActivityObs, HeaterObs, Observation, Origin, PersonObs, RoomObs};
use ha_thermal_core::presence::{self, PersonSignals, PresenceCfg, PresenceEstimate, PresenceTracker, Signal};

/// Per-room activity bookkeeping that needs events (on-transitions with origin).
#[derive(Debug, Clone, Default)]
pub struct ActivityTrack {
    /// most recent human off->on of a wake-signal entity
    pub last_wake_on: Option<i64>,
}

/// Outdoor temperature (°C), wind (km/h) and relative humidity (%); NaN when unknown.
pub fn outdoor(cfg: &Config, st: &Store) -> (f64, f64, f64) {
    let w = st.get(&cfg.weather_entity);
    let t = cfg
        .outdoor_temperature_sensor
        .as_ref()
        .and_then(|e| st.get(e))
        .and_then(|e| e.state_f())
        .or_else(|| w.and_then(|w| w.num("temperature")))
        .unwrap_or(f64::NAN);
    let wind = w
        .and_then(|w| {
            let v = w.num("wind_speed")?;
            Some(if w.str_attr("wind_speed_unit") == Some("m/s") { v * 3.6 } else { v })
        })
        .unwrap_or(f64::NAN);
    let rh = w.and_then(|w| w.num("humidity")).unwrap_or(f64::NAN);
    (t, wind, rh)
}

fn signal(st: &Store, e: &Option<String>, now: f64, age_from: fn(&Ent) -> f64) -> Option<Signal> {
    let ent = st.get(e.as_ref()?)?;
    Some(Signal { state: ent.state.clone(), age_s: now - age_from(ent) })
}

/// Instantaneous presence estimate of a person from their live signals.
pub fn person_estimate(c: &PresenceCfg, p: &ha_thermal_core::config::PersonCfg, st: &Store, now: f64) -> PresenceEstimate {
    let s = &p.sources;
    let sig = PersonSignals {
        force: signal(st, &s.force_switch, now, |e| e.last_changed),
        ssid: signal(st, &s.ssid_sensor, now, |e| e.last_reported.max(e.last_updated)),
        gps: signal(st, &s.gps_tracker, now, |e| e.last_updated),
        router: signal(st, &s.router_tracker, now, |e| e.last_updated),
        fallback: (!p.presence_entity.is_empty()).then(|| signal(st, &Some(p.presence_entity.clone()), now, |e| e.last_changed)).flatten(),
    };
    presence::evaluate(c, &s.home_ssids, &sig)
}

/// Activity of a room from its entities (automation-caused changes count as non-human).
pub fn activity(rc: &RoomCfg, st: &Store, now: f64, track: &ActivityTrack) -> ActivityObs {
    let mut a = ActivityObs { last_wake_on: track.last_wake_on, ..Default::default() };
    let mut last_any: Option<f64> = None;
    let mut last_human: Option<f64> = None;
    let mut since: Option<f64> = None;
    for ac in &rc.activity {
        let Some(e) = st.get(&ac.entity) else { continue };
        let on = e.state == "on";
        if !on && e.state != "off" {
            continue;
        }
        a.n_known += 1;
        let auto = st.is_automation(&e.ctx);
        let t = if on { now } else { e.last_changed };
        last_any = Some(last_any.map_or(t, |x| x.max(t)));
        a.on_any |= on;
        if !auto {
            last_human = Some(last_human.map_or(t, |x| x.max(t)));
            if on {
                a.on_human = true;
                since = Some(since.map_or(e.last_changed, |x| x.min(e.last_changed)));
            }
        }
    }
    a.auto_only = a.on_any && !a.on_human;
    a.last_on_any = last_any.map(|t| t.floor() as i64);
    a.last_on_human = last_human.map(|t| t.floor() as i64);
    a.on_since_human = since.map(|t| t.floor() as i64);
    a
}

/// Heater state and reading; (None, _) when the entity is unavailable.
pub fn heater(st: &Store, entity: &str) -> (Option<HeaterObs>, Option<i32>) {
    let Some(e) = st.get(entity) else { return (None, None) };
    if !e.available() {
        return (None, None);
    }
    let sp = e.num("temperature");
    let reading = e.num("current_temperature").map(|v| v.round() as i32);
    let heat = e.state == "heat";
    let Some(sp) = sp.or(if heat { None } else { Some(0.0) }) else { return (None, reading) };
    let spi = sp.round() as i32;
    let away = e.str_attr("preset_mode") == Some("away") || (heat && spi <= 10);
    (Some(HeaterObs { heat, away, sp: spi, sp_raw: spi }), reading)
}

/// Whether the room aircon is running (any mode but off).
pub fn aircon_on(st: &Store, entity: &Option<String>) -> bool {
    entity.as_ref().and_then(|e| st.get(e)).is_some_and(|e| e.available() && e.state != "off")
}

/// Build the heating observation.
pub fn heating_observation(
    cfg: &Config,
    st: &Store,
    now: f64,
    persons: &[PersonObs],
    tracks: &[ActivityTrack],
    origins: &[Option<Origin>],
    enabled: &[bool],
    heating_season: bool,
    control_enabled: bool,
) -> Observation {
    let (t_out, wind, _) = outdoor(cfg, st);
    let rooms = cfg
        .rooms
        .iter()
        .enumerate()
        .map(|(r, rc)| {
            let (h, reading) = heater(st, &rc.heater);
            RoomObs {
                heater: h,
                reading: h.and(reading),
                activity: tracks.get(r).map(|t| activity(rc, st, now, t)).unwrap_or_default(),
                aircon_on: aircon_on(st, &rc.aircon),
                sp_origin: origins.get(r).copied().flatten(),
                enabled: enabled.get(r).copied().unwrap_or(false),
            }
        })
        .collect();
    Observation { ts: now.floor() as i64, t_out, wind_kmh: wind, heating_season, control_enabled, persons: persons.to_vec(), rooms }
}

/// Presence for all persons (debounced trackers updated in place; `trackers` in person order).
pub fn persons(c: &PresenceCfg, cfg: &Config, st: &Store, now: f64, trackers: &mut [PresenceTracker]) -> Vec<PersonObs> {
    cfg.persons.iter().zip(trackers.iter_mut()).map(|(p, t)| t.update(c, now.floor() as i64, &person_estimate(c, p, st, now))).collect()
}
