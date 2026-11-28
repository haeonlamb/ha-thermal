//! One controller evaluation: clock -> presence -> season -> safety -> heating/cooling policy -> queue.

use crate::controller::Controller;
use crate::observe;
use crate::queue::{Expected, Item};
use crate::timeline::Sample;
use ha_thermal_core::cooling::{AirconObs, CoolIntent, CoolRoomObs, CoolingObservation};
use ha_thermal_core::guard::{Command, CoolPermission};
use ha_thermal_core::policy::heating::RoomTarget;
use ha_thermal_core::policy::{Intent, IntentKind, Observation, PersonObs, Presence};
use ha_thermal_core::season::Mode;
use std::collections::VecDeque;

/// Heating commands stay paused this long after an unavailable heater recovers (s).
pub const RECOVERY_PAUSE_S: i64 = 1800;
/// This many heaters unavailable at once latches the safety stop (bus / controller fault).
pub const UNAVAILABLE_TRIP_COUNT: usize = 2;
/// After a (re)connect or a Home Assistant start, missing or unknown heaters do not count toward
/// the safety trip for this long (s): Home Assistant restores the states while it starts.
pub const SAFETY_GRACE_S: i64 = 300;
/// The 12-hour plan is recomputed at least this often (s).
pub const FORECAST_EVERY_S: i64 = 600;
/// Runtime state is written to /data at least this often (s).
pub const PERSIST_EVERY_S: i64 = 300;
/// Outdoor temperature sampling for the 24-h mean and the forecast profile (s).
pub const OUTDOOR_SAMPLE_S: i64 = 300;
/// Outdoor history kept (s).
pub const OUTDOOR_KEEP_S: i64 = 26 * 3600;
/// Samples needed before the 24-h outdoor mean decides the season on overlap days; until then
/// the previous season is kept.
pub const OUTDOOR_MIN_SAMPLES: usize = 12;
const DAY_S: i64 = 86_400;

/// Mean outdoor temperature of the 24 h before `now`; NaN with fewer than
/// [`OUTDOOR_MIN_SAMPLES`] samples (the season resolver then keeps the previous season).
pub fn outdoor_mean_24h(hist: &VecDeque<(i64, f64)>, now: i64) -> f64 {
    let day: Vec<f64> = hist.iter().filter(|x| now - x.0 <= DAY_S).map(|x| x.1).collect();
    if day.len() >= OUTDOOR_MIN_SAMPLES { day.iter().sum::<f64>() / day.len() as f64 } else { f64::NAN }
}

impl Controller {
    /// One evaluation: presence, season, anomalies, heating and cooling policies, queue, snapshots.
    pub fn step(&mut self) {
        let sh = self.sh.clone();
        let now_f = sh.now();
        let now = now_f.floor() as i64;
        self.check_clock(now);
        sh.retry_safety_persist();
        crate::app::write(&sh.store).prune(now_f);
        if !sh.ha.is_connected() || crate::app::read(&sh.store).ents.is_empty() {
            self.publish(now, None);
            sh.beat();
            return;
        }
        let persons = self.presence(now_f);
        let (t_out, wind, rh) = observe::outdoor(&sh.cfg, &crate::app::read(&sh.store));
        let mode = self.season(now, t_out);
        let paused = self.heater_anomalies(now, mode);
        let control = self.settings.kill_switch && sh.safety_stop().is_none() && now >= self.control_pause_until;
        let obs = self.step_heating(now_f, &persons, mode, control && !paused, (t_out, wind));
        self.step_cooling(now, &persons, &obs, (t_out, rh), mode == Mode::Cooling, control);
        // ---- timeline, forecast, snapshots, persistence
        if crate::app::read(&sh.timeline).due(now) {
            let samples = self.samples(now, &obs, t_out);
            crate::app::write(&sh.timeline).push(now, samples);
        }
        if now - self.last_forecast >= FORECAST_EVERY_S {
            self.forecast(&obs);
            self.last_forecast = now;
        }
        self.publish(now, Some((&obs, t_out, wind, rh)));
        if now - self.last_persist >= PERSIST_EVERY_S {
            self.persist();
        }
        self.maybe_refit(now);
        sh.beat();
    }

    /// A wall-clock jump (NTP correction, resume from suspend) pauses control for one controller
    /// period: every timer of the policy was measured on the old clock.
    fn check_clock(&mut self, now: i64) {
        if let Some(jump) = self.sh.clock.take_jump() {
            let period_s = self.heating.p.period_min.max(1) as i64 * 60;
            self.control_pause_until = now + period_s;
            if jump < 0.0 {
                // times recorded on the old clock would block devices until real time catches up
                crate::app::lock(&self.sh.ledger).clamp_future(now);
                self.heating.clamp_future(now);
                self.cooling.clamp_future(now);
            }
            tracing::warn!("wall clock jumped by {jump:.0} s; no control for {} min", period_s / 60);
            self.sh.push_log("system", None, format!("시계가 {:.0}초 이동함 - {}분간 제어 중지", jump, period_s / 60), Some(false));
        }
    }

    /// Presence of every person (debounced) and the arrival learners.
    fn presence(&mut self, now_f: f64) -> Vec<PersonObs> {
        let sh = self.sh.clone();
        let cfg = &sh.cfg;
        let persons = {
            let st = crate::app::read(&sh.store);
            observe::persons(&sh.svc.presence, cfg, &st, now_f, &mut self.p.trackers)
        };
        let now = now_f.floor() as i64;
        for ((po, arrival), pc) in persons.iter().zip(self.p.arrivals.iter_mut()).zip(&cfg.persons) {
            let v = match (po.state, po.trusted) {
                (Presence::Home, true) => Some(true),
                (Presence::Away, true) => Some(false),
                _ => None,
            };
            if let Some(h) = arrival.update(&self.arrival_cfg, now, v) {
                sh.push_log("learn", None, format!("{} 귀가 {}", pc.name_ko, ha_thermal_core::time::fmt_hhmm(h * 60.0)), None);
            }
        }
        persons
    }

    /// Record the outdoor temperature and resolve the season.
    fn season(&mut self, now: i64, t_out: f64) -> Mode {
        let sh = self.sh.clone();
        if t_out.is_finite() && self.outdoor_hist.back().is_none_or(|x| now - x.0 >= OUTDOOR_SAMPLE_S) {
            self.outdoor_hist.push_back((now, t_out));
            while self.outdoor_hist.front().is_some_and(|x| now - x.0 > OUTDOOR_KEEP_S) {
                self.outdoor_hist.pop_front();
            }
        }
        let flag = |e: &Option<String>| -> Option<Option<bool>> {
            let e = e.as_ref()?;
            let st = crate::app::read(&sh.store);
            Some(st.get(e).filter(|x| x.available()).map(|x| x.state == "on"))
        };
        let prev = self.p.mode;
        let season = &sh.svc.season;
        let mode = season.resolve(now, flag(&season.heating_entity), flag(&season.cooling_entity), outdoor_mean_24h(&self.outdoor_hist, now), prev);
        if mode != prev {
            sh.push_log("season", None, format!("시즌 전환: {} → {}", mode_ko(prev), mode_ko(mode)), None);
            self.p.mode = mode;
        }
        *crate::app::write(&sh.mode) = mode;
        mode
    }

    /// An unavailable heater pauses all heating commands (until 30 min after it recovers);
    /// several at once latch the safety stop, except within the grace after a (re)connect.
    /// Returns whether heating is paused.
    fn heater_anomalies(&mut self, now: i64, mode: Mode) -> bool {
        let sh = self.sh.clone();
        let mut n_unavail = 0;
        for (rc, since) in sh.cfg.rooms.iter().zip(self.unavailable_since.iter_mut()) {
            let avail = crate::app::read(&sh.store).get(&rc.heater).is_some_and(|e| e.available());
            if !avail {
                n_unavail += 1;
                if since.is_none() {
                    *since = Some(now);
                    sh.push_log("system", Some(&rc.id), format!("{} 보일러 응답 없음 - 난방 명령 일시 중지", rc.name_ko), Some(false));
                }
            } else if let Some(s) = since.take() {
                self.pause_until = self.pause_until.max(now + RECOVERY_PAUSE_S);
                sh.push_log("system", Some(&rc.id), format!("{} 보일러 복구 ({}분 후) - 30분 뒤 재개", rc.name_ko, (now - s) / 60), Some(true));
            }
        }
        let in_grace = now - self.connected_at < SAFETY_GRACE_S;
        if n_unavail >= UNAVAILABLE_TRIP_COUNT && mode == Mode::Heating && !in_grace {
            sh.trip(format!("보일러 {n_unavail}대 동시 응답 없음 (버스/조절기 이상 가능)"));
        }
        n_unavail > 0 || now < self.pause_until
    }

    /// Heating policy step: observation, policy log, intents to the queue, target log.
    fn step_heating(&mut self, now_f: f64, persons: &[PersonObs], mode: Mode, control: bool, (t_out, wind): (f64, f64)) -> Observation {
        let sh = self.sh.clone();
        let cfg = &sh.cfg;
        let enabled: Vec<bool> = cfg.rooms.iter().map(|r| self.settings.heating_on(&r.id)).collect();
        let obs = {
            let st = crate::app::read(&sh.store);
            observe::heating_observation(cfg, &st, now_f, persons, &self.tracks, &self.origins, &enabled, mode == Mode::Heating, control)
        };
        self.origins.iter_mut().for_each(|o| *o = None);
        let (targets, intents) = self.heating.step(&obs);
        self.publish_holds();
        for l in std::mem::take(&mut self.heating.log) {
            let rc = l.room.and_then(|r| cfg.rooms.get(r));
            let kind = match l.kind.as_str() {
                k @ ("manual" | "learn" | "verify") => k,
                _ => "decision",
            };
            let name = rc.map(|rc| format!("{} ", rc.name_ko)).unwrap_or_default();
            sh.push_log(kind, rc.map(|rc| rc.id.as_str()), format!("{name}{}", ko_policy_log(&l.msg)), None);
        }
        for it in intents {
            if let Some(item) = self.heating_item(it, &obs, &targets) {
                self.enqueue(item);
            }
        }
        for ((t, last), rc) in targets.iter().zip(self.last_target_val.iter_mut()).zip(&cfg.rooms) {
            if t.target != *last {
                if let Some(v) = t.target {
                    let why = crate::snapshot::reason(t, t_out, wind, false);
                    sh.push_log("decision", Some(&rc.id), format!("{} 목표 {:.0}°C ({why})", rc.name_ko, v), None);
                }
                *last = t.target;
                self.last_forecast = 0;
            }
        }
        self.last_targets = targets;
        obs
    }

    /// A heating intent as a queue item (with the state it was decided on).
    fn heating_item(&self, it: Intent, obs: &Observation, targets: &[RoomTarget]) -> Option<Item> {
        let r = it.room;
        let rc = self.sh.cfg.rooms.get(r)?;
        let room = obs.rooms.get(r)?;
        let cmd = match it.kind {
            IntentKind::SetTemp(v) => Command::HeaterSetTemp { value: v },
            IntentKind::AwayOn => Command::HeaterAwayOn,
            IntentKind::AwayOff => Command::HeaterAwayOff,
        };
        let reason = match it.kind {
            IntentKind::SetTemp(v) => {
                format!("{}→{}°C {}", it.from_sp.unwrap_or(0), v, targets.get(r).map(|t| crate::snapshot::occ_ko(t.occ)).unwrap_or_default())
            }
            IntentKind::AwayOn => "집 비움 → 외출".into(),
            IntentKind::AwayOff => "귀가 → 외출 해제".into(),
        };
        Some(Item {
            room: r,
            entity: rc.heater.clone(),
            target_entity: None,
            cmd,
            reason,
            aircon_on_by_person: false,
            other_active: room.aircon_on,
            expected: Expected { sp: it.from_sp.map(f64::from), mode: "heat".into() },
            target_since: it.target_since,
            heating: Some(it),
            cooling: None,
        })
    }

    /// Publish the policies' current hold per device for the queue, which checks it when an
    /// item's turn comes (not when it was queued).
    pub(crate) fn publish_holds(&self) {
        let cfg = &self.sh.cfg;
        let heaters = cfg.rooms.iter().zip(&self.heating.st.rooms).map(|(rc, s)| (rc.heater.clone(), Some(s.hold_until)));
        let aircons = cfg.rooms.iter().zip(&self.cooling.st.rooms).filter_map(|(rc, s)| Some((rc.aircon.clone()?, s.hold_until)));
        let holds = heaters.chain(aircons).filter_map(|(e, h)| Some((e, h?))).collect();
        *crate::app::write(&self.sh.holds) = holds;
    }

    fn enqueue(&self, item: Item) {
        if self.queue_tx.try_send(item).is_err() {
            self.sh.push_log("system", None, "명령 큐가 가득 참 - 건너뜀".into(), Some(false));
        }
    }

    /// Cooling policy step (assist / auto) - only ever active in the cooling season.
    fn step_cooling(&mut self, now: i64, persons: &[PersonObs], obs: &Observation, (t_out, rh): (f64, f64), season: bool, control: bool) {
        let cobs = self.cooling_observation(now, persons, t_out, rh, season, control);
        self.cool_origins.iter_mut().for_each(|o| *o = None);
        let (targets, intents) = self.cooling.step(&cobs);
        self.publish_holds();
        for ci in intents {
            if let Some(item) = self.cooling_item(ci, obs) {
                self.enqueue(item);
            }
        }
        self.cool_targets = targets;
    }

    /// A cooling intent as a queue item; None for a wind-free command in a room without a switch.
    fn cooling_item(&self, ci: CoolIntent, obs: &Observation) -> Option<Item> {
        let r = ci.room;
        let aircon = self.sh.cfg.rooms.get(r)?.aircon.clone()?;
        let room = obs.rooms.get(r)?;
        let heater_calling = room.heater.is_some_and(|h| h.heat && !h.away) && room.reading.zip(room.heater).is_some_and(|(c, h)| c < h.sp);
        let target_entity = match &ci.cmd {
            Command::AirconPreset { .. } => Some(self.wind_free_entity(r)?),
            _ => None,
        };
        Some(Item {
            room: r,
            entity: aircon,
            target_entity,
            cmd: ci.cmd.clone(),
            reason: ci.reason.clone(),
            aircon_on_by_person: self.aircon_by_person.get(r).copied().unwrap_or(false),
            other_active: heater_calling,
            expected: Expected { sp: ci.from_sp, mode: ci.from_mode.clone() },
            target_since: None,
            heating: None,
            cooling: Some(ci),
        })
    }

    #[allow(clippy::needless_update)]
    fn cooling_observation(&self, now: i64, persons: &[PersonObs], t_out: f64, rh: f64, season: bool, control: bool) -> CoolingObservation {
        let sh = &self.sh;
        let cfg = &sh.cfg;
        let st = crate::app::read(&sh.store);
        let rooms = cfg
            .rooms
            .iter()
            .enumerate()
            .map(|(r, rc)| {
                let aircon = rc.aircon.as_ref().and_then(|e| st.get(e)).map(|e| AirconObs {
                    available: e.available(),
                    hvac_mode: e.state.clone(),
                    sp: e.num("temperature"),
                    current: e.num("current_temperature"),
                    humidity: rc.humidity_sensor.as_ref().and_then(|h| st.get(h)).and_then(|h| h.state_f()).or(e.num("current_humidity")),
                    fan_mode: e.str_attr("fan_mode").map(|s| s.to_string()),
                    preset: e.str_attr("preset_mode").map(|s| s.to_string()),
                    on_by_person: self.aircon_by_person.get(r).copied().unwrap_or(false),
                    change_origin: self.cool_origins.get(r).copied().flatten(),
                    // after a restart the switch-on time is the state's last change
                    on_since: self.aircon_on_since.get(r).copied().flatten().or_else(|| (e.available() && e.state != "off").then_some(e.last_changed as i64)),
                    wind_free: self.wind_free_entity(r).and_then(|w| st.get(&w).cloned()).filter(|w| w.available()).map(|w| w.state == "on"),
                    ..Default::default()
                });
                let permission = if rc.aircon.is_some() { self.settings.cool_mode(&rc.id) } else { CoolPermission::Off };
                let sleep_window = self.heating.p.rooms.get(&rc.id).filter(|p| p.sleep).map(|_| {
                    let we = ha_thermal_core::time::kst_weekday(now + if ha_thermal_core::time::kst_hour(now) >= 12.0 { 86_400 } else { 0 }) >= 5;
                    self.heating.bed_wake(r, we)
                });
                let occ: Vec<_> = rc.occupants.iter().filter_map(|p| cfg.person_index(p)).collect();
                // unknown presence of any occupant -> None: AUTO never switches off on it
                let occupied = if occ.iter().any(|&i| persons.get(i).is_some_and(|p| p.state == Presence::Home)) {
                    Some(true)
                } else if !occ.is_empty() && occ.iter().all(|&i| persons.get(i).is_some_and(|p| p.state == Presence::Away)) {
                    Some(false)
                } else {
                    None
                };
                let sleeper_home = rc.sleeper.as_ref().and_then(|p| cfg.person_index(p)).and_then(|i| persons.get(i)).map(|p| p.state == Presence::Home);
                CoolRoomObs {
                    aircon,
                    activity: self.tracks.get(r).map(|t| observe::activity(rc, &st, now as f64, t)).unwrap_or_default(),
                    permission,
                    sleep_window,
                    occupied,
                    sleeper_home,
                    has_wind_free: self.wind_free_entity(r).is_some(),
                    comfort_offset: self.cool_site.offset(&rc.id),
                    ..Default::default()
                }
            })
            .collect();
        let arrival_eta = cfg
            .rooms
            .iter()
            .map(|rc| {
                let we = ha_thermal_core::time::is_weekend_kst(now);
                let day0 = ha_thermal_core::time::kst_midnight_of_day(ha_thermal_core::time::kst_day_index(now));
                rc.occupants
                    .iter()
                    .filter_map(|p| cfg.person_index(p))
                    .filter_map(|i| self.p.arrivals.get(i)?.estimate(&self.arrival_cfg, we))
                    .map(|e| day0 + (e.median * 3600.0) as i64)
                    .filter(|t| *t > now)
                    .min()
            })
            .collect();
        CoolingObservation { ts: now, t_out, rh_out: rh, cooling_season: season, control_enabled: control, persons: persons.to_vec(), rooms, arrival_eta }
    }

    /// The room's wind-free switch (site config or room config).
    pub(crate) fn wind_free_entity(&self, r: usize) -> Option<String> {
        let rc = self.sh.cfg.rooms.get(r)?;
        self.cool_site.wind_free.get(&rc.id).cloned().or_else(|| rc.wind_free_entity.clone())
    }

    fn samples(&self, now: i64, obs: &Observation, t_out: f64) -> Vec<Sample> {
        let st = crate::app::read(&self.sh.store);
        self.sh
            .cfg
            .rooms
            .iter()
            .zip(&obs.rooms)
            .enumerate()
            .map(|(r, (rc, room))| {
                let t = self.last_targets.get(r);
                let h = room.heater;
                Sample {
                    ts: now,
                    reading: room.reading.map(|v| v as f32),
                    fine: rc.fine_sensor.as_ref().and_then(|e| st.get(e)).and_then(|e| e.state_f()).map(|v| v as f32),
                    setpoint: h.filter(|h| h.heat).map(|h| h.sp as f32),
                    target: t.and_then(|t| t.target).map(|v| v as f32),
                    outdoor: t_out.is_finite().then_some(t_out as f32),
                    asleep: t.is_some_and(|t| t.stage != "awake"),
                    away: h.is_some_and(|h| h.away),
                    hold: t.is_some_and(|t| t.hold_until.is_some()),
                    absent: t.is_some_and(|t| matches!(t.occ, ha_thermal_core::policy::heating::Occ::Absent | ha_thermal_core::policy::heating::Occ::Away)),
                }
            })
            .collect()
    }

    fn forecast(&mut self, obs: &Observation) {
        let hist: Vec<(i64, f64)> = self.outdoor_hist.iter().copied().collect();
        let now = obs.ts;
        let cur = obs.t_out;
        // yesterday's profile shifted to today's level (persistence if no history)
        let yesterday = |ts: i64| -> Option<f64> {
            hist.iter().min_by_key(|x| (x.0 - (ts - DAY_S)).abs()).filter(|x| (x.0 - (ts - DAY_S)).abs() < RECOVERY_PAUSE_S).map(|x| x.1)
        };
        let base_y = yesterday(now);
        let t_out = move |ts: i64| -> f64 {
            match (yesterday(ts), base_y) {
                (Some(a), Some(b)) if cur.is_finite() => cur + (a - b),
                _ => cur,
            }
        };
        let (lat, lon) = (self.sh.cfg.lat, self.sh.cfg.lon);
        let solar = move |ts: i64| -> f64 {
            let e = ha_thermal_core::solar::solar_position(ts, lat, lon).elevation;
            ha_thermal_core::solar::cloud_attenuated_ghi(e, 60.0) / 1000.0
        };
        self.plans = crate::forecast::plan(&self.heating, obs, self.models.as_ref(), 12.0, &t_out, &solar);
        let fc: Vec<serde_json::Value> =
            self.plans.iter().map(|p| serde_json::json!({"t": p.t, "reading": p.reading, "setpoint": p.setpoint, "target": p.target})).collect();
        crate::app::write(&self.sh.snap).forecast = fc;
    }
}

/// Korean name of a season mode.
pub fn mode_ko(m: Mode) -> &'static str {
    match m {
        Mode::Heating => "난방",
        Mode::Cooling => "냉방",
        Mode::Neutral => "중립",
    }
}

/// Translate the policy's English log lines.
pub fn ko_policy_log(s: &str) -> String {
    let who = |rest: &str| -> Option<(&'static str, String)> {
        for (en, ko) in [("human ", "직접 변경"), ("manual ", "직접 변경"), ("automation ", "다른 자동화가 변경")] {
            if let Some(r) = rest.strip_prefix(en) {
                return Some((ko, r.to_string()));
            }
        }
        None
    };
    if let Some((ko, rest)) = who(s) {
        let rest = rest.replace(" (preference)", "");
        let (change, hold) = rest.split_once(" hold ").unwrap_or((rest.as_str(), ""));
        let hold = hold.trim_end_matches('h');
        let change = match change.strip_prefix("switch-on at ") {
            Some(sp) => format!("켬 {sp}°C"),
            None => change.replace("->", "→"),
        };
        return format!("{ko} {change} → {hold}시간 유지{}", if s.contains("(preference)") { " (선호 기록)" } else { "" });
    }
    if let Some(why) = s.strip_prefix("command rejected (").and_then(|r| r.strip_suffix(") -> 60 min hold")) {
        return format!("명령 보류({why}) → 60분 보류");
    }
    match s {
        "house empty -> away" => "집 비움 → 외출 모드".into(),
        "arrival -> away off" => "귀가 → 외출 해제".into(),
        "command not applied -> 60 min hold" => "명령 미반영 → 60분 보류".into(),
        "onset retracted (activity resumed)" => "수면 시작 기록 철회(활동 재개)".into(),
        _ => {
            if let Some(t) = s.strip_prefix("onset ") {
                format!("수면 시작 {t} 기록")
            } else if let Some(t) = s.strip_prefix("wake ") {
                format!("기상 {t} 기록")
            } else {
                s.to_string()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_log_lines_are_translated() {
        assert_eq!(ko_policy_log("human 20->22 hold 2.0h (preference)"), "직접 변경 20→22 → 2.0시간 유지 (선호 기록)");
        assert_eq!(ko_policy_log("manual switch-on at 22 hold 1.5h"), "직접 변경 켬 22°C → 1.5시간 유지");
        assert_eq!(ko_policy_log("automation 21->20 hold 2.0h"), "다른 자동화가 변경 21→20 → 2.0시간 유지");
        assert_eq!(ko_policy_log("command rejected (quiet_hours) -> 60 min hold"), "명령 보류(quiet_hours) → 60분 보류");
        assert_eq!(ko_policy_log("command not applied -> 60 min hold"), "명령 미반영 → 60분 보류");
    }

    /// Regression: after a restart the 24-h mean was the instantaneous temperature, so the
    /// season could flip on an overlap day; the history is persisted and the season is kept until
    /// enough samples exist.
    #[test]
    fn the_season_needs_a_day_of_outdoor_samples() {
        let now = 1_800_000_000;
        let few: VecDeque<(i64, f64)> = (0..11).map(|k| (now - k * 300, 30.0)).collect();
        assert!(outdoor_mean_24h(&few, now).is_nan());
        let cfg = ha_thermal_core::season::SeasonCfg::default();
        let overlap = ha_thermal_core::time::parse_kst("2026-10-20 12:00").unwrap_or_default();
        assert_eq!(cfg.resolve(overlap, None, None, outdoor_mean_24h(&few, now), Mode::Heating), Mode::Heating, "kept");
        let day: VecDeque<(i64, f64)> = (0..12).map(|k| (now - k * 300, 30.0)).collect();
        assert_eq!(outdoor_mean_24h(&day, now), 30.0);
        let stale: VecDeque<(i64, f64)> = (0..20).map(|k| (now - DAY_S - 600 - k * 300, 30.0)).collect();
        assert!(outdoor_mean_24h(&stale, now).is_nan(), "only the last 24 h count");
    }
}
