//! Snapshots for the web API and MQTT state publishing.

use crate::controller::Controller;
use crate::mqtt::{Names, Out};
use crate::snapshot::{self, hhmm, iso_opt};
use ha_thermal_core::policy::heating::Occ;
use ha_thermal_core::policy::{Observation, Presence};
use ha_thermal_core::presence::PresenceTracker;
use ha_thermal_core::time;
use serde_json::{Value, json};

/// Observe-mode agreement with the legacy YAML controller for one room.
///
/// The snapshot is refreshed on every controller step and on events, so counting per call
/// would weight busy minutes more than quiet ones. Each minute counts at most once, and
/// minutes in away mode are skipped (both controllers just hold the away preset there).
#[derive(Debug, Clone, Default)]
pub struct Agreement {
    /// Minutes where both targets were known and agreed within ±0.5 °C.
    pub matches: u32,
    /// Minutes compared.
    pub samples: u32,
    /// Last minute counted (unix minutes).
    last_minute: Option<i64>,
}

impl Agreement {
    /// Record one comparison at `now` (unix seconds); later calls in the same minute are ignored.
    pub fn record(&mut self, now: i64, agree: bool) {
        let minute = now.div_euclid(60);
        if self.last_minute == Some(minute) {
            return;
        }
        self.last_minute = Some(minute);
        self.samples += 1;
        if agree {
            self.matches += 1;
        }
    }

    /// Share of agreeing minutes in percent; None before the first comparison.
    pub fn pct(&self) -> Option<f64> {
        (self.samples > 0).then(|| 100.0 * f64::from(self.matches) / f64::from(self.samples))
    }
}

/// Presence as the UI may show it: home, away, or unknown when the signal is below the trust the
/// policy needs. Trust, signal source and timing stay inside the service (family privacy rule).
fn presence_state(t: &PresenceTracker, min_trust: f64) -> &'static str {
    match t.state {
        Presence::Home if t.trust >= min_trust => "home",
        Presence::Away if t.trust >= min_trust => "away",
        _ => "unknown",
    }
}

impl Controller {
    /// Refresh the web snapshots and publish MQTT states.
    pub fn publish(&mut self, now: i64, live: Option<(&Observation, f64, f64, f64)>) {
        let sh = self.sh.clone();
        let cfg = sh.cfg.clone();
        let st = crate::app::read(&sh.store);
        let mut rooms = Vec::new();
        let mut mqtt: Vec<Out> = Vec::new();
        let n = Names::new(&sh);
        let (t_out, wind, rh) = live.map(|x| (x.1, x.2, x.3)).unwrap_or((f64::NAN, f64::NAN, f64::NAN));
        for (r, rc) in cfg.rooms.iter().enumerate() {
            let t = self.last_targets.get(r);
            let he = st.get(&rc.heater);
            let sp = he.and_then(|e| e.num("temperature"));
            let away = he.is_some_and(|e| e.str_attr("preset_mode") == Some("away") || sp.is_some_and(|v| v <= 10.0));
            let reading = he.and_then(|e| e.num("current_temperature"));
            let fine = rc.fine_sensor.as_ref().and_then(|e| st.get(e)).and_then(|e| e.state_f());
            let hum = rc.humidity_sensor.as_ref().and_then(|e| st.get(e)).and_then(|e| e.state_f());
            let status = t.map(|t| t.status).unwrap_or(ha_thermal_core::policy::heating::Status::Unavailable);
            let reason = t.map(|t| snapshot::reason(t, t_out, wind, away)).unwrap_or_default();
            let plan = self.plans.get(r);
            let changes: Vec<Value> = plan
                .map(|p| p.changes.iter().take(8).map(|c| json!({"ts": c.ts, "target": c.target, "setpoint": c.setpoint, "label": c.label})).collect())
                .unwrap_or_default();
            let next = plan.and_then(|p| p.changes.iter().find(|c| c.target != t.and_then(|t| t.target) || c.setpoint != sp.map(|v| v as i32)));
            let next_v = next.map(|c| json!({"ts": c.ts, "to": c.target, "setpoint": c.setpoint, "why": c.label})).unwrap_or(Value::Null);
            let ac = rc.aircon.as_ref().and_then(|e| st.get(e)).map(|e| {
                json!({"available": e.available(), "mode": e.state, "setpoint": e.num("temperature"), "current": e.num("current_temperature"),
                       "target": self.cool_targets.get(r).and_then(|c| c.setpoint), "status": self.cool_targets.get(r).map(|c| c.status.clone()),
                       "status_text": self.cool_targets.get(r).map(|c| cool_status_ko(&c.status)), "reason": self.cool_targets.get(r).map(|c| c.reason.clone())})
            });
            let compare = sh.svc.compare_entity.as_ref().filter(|_| sh.dry_run).map(|pat| {
                let yv = st.get(&pat.replace("{room}", &rc.id)).and_then(|x| x.state_f());
                // wall-pad away or whole-house away: not compared (both sides hold the preset)
                let room_away = away || t.is_some_and(|t| t.occ == Occ::Away);
                let ours = t.and_then(|t| t.target).filter(|_| !room_away);
                let a = &mut self.compare[r];
                if let (Some(y), Some(o)) = (yv, ours) {
                    a.record(now, (y - o).abs() < 0.5);
                }
                json!({"yaml_target": yv, "ours": ours, "away": room_away, "samples": a.samples, "agree_pct": a.pct().map(f64::round)})
            });
            let tj = json!({
                "id": rc.id, "name": rc.name_ko,
                "heating_enabled": self.settings.heating_on(&rc.id),
                "cool_mode": if rc.aircon.is_some() { json!(self.settings.cool_mode(&rc.id)) } else { Value::Null },
                "reading": reading, "fine": fine, "humidity": hum, "setpoint": sp,
                "target": t.and_then(|t| t.target),
                "heater": he.map(|e| json!({"available": e.available(), "mode": e.state, "preset": e.str_attr("preset_mode")})),
                "aircon": ac,
                "occupancy": t.map(|t| t.occ.as_str()), "stage": t.map(|t| t.stage),
                "status": snapshot::status_key(status), "status_text": snapshot::status_text(status),
                "reason": reason,
                "hold_until": t.and_then(|t| t.hold_until),
                "bed_est": hhmm(t.and_then(|t| t.bed_est)), "wake_est": hhmm(t.and_then(|t| t.wake_est)),
                "next_change": next_v, "plan": changes, "compare": compare,
            });
            // MQTT target sensor (state = heater setpoint while in away, like the legacy sensor)
            let state_v = if away { sp } else { t.and_then(|t| t.target) };
            mqtt.push(Out {
                topic: format!("{}/{}/target/avail", n.base, rc.id),
                payload: if state_v.is_some() { "online".into() } else { "offline".into() },
                retain: true,
            });
            if let Some(v) = state_v {
                mqtt.push(Out { topic: format!("{}/{}/target/state", n.base, rc.id), payload: format!("{v:.0}"), retain: true });
            }
            let attrs = json!({
                "reason": tj["reason"], "occupancy": tj["occupancy"], "sleep_state": tj["stage"], "status": tj["status"], "status_text": tj["status_text"],
                "plan": changes.iter().take(6).map(|c| json!({"at": time::fmt_kst_short(c["ts"].as_i64().unwrap_or(0)), "target": c["target"], "label": c["label"]})).collect::<Vec<_>>(),
                "next_change": next.map(|c| format!("{} → {}°C ({})", time::fmt_kst_short(c.ts), c.target.map(|v| format!("{v:.0}")).unwrap_or("?".into()), c.label)),
                "hold_until": iso_opt(t.and_then(|t| t.hold_until)),
                "heater_setpoint": sp, "heater_current": reading,
                "bed_estimate": tj["bed_est"], "wake_estimate": tj["wake_est"],
                "controller_enabled": self.settings.kill_switch && self.settings.heating_on(&rc.id),
                "dry_run": sh.dry_run,
            });
            mqtt.push(Out { topic: format!("{}/{}/target/attr", n.base, rc.id), payload: attrs.to_string(), retain: true });
            mqtt.push(Out {
                topic: format!("{}/{}/heating/state", n.base, rc.id),
                payload: if self.settings.heating_on(&rc.id) { "ON".into() } else { "OFF".into() },
                retain: true,
            });
            if rc.aircon.is_some() {
                let mode = match self.settings.cool_mode(&rc.id) {
                    ha_thermal_core::guard::CoolPermission::Off => "off",
                    ha_thermal_core::guard::CoolPermission::Assist => "assist",
                    ha_thermal_core::guard::CoolPermission::Auto => "auto",
                };
                mqtt.push(Out { topic: format!("{}/{}/cooling/state", n.base, rc.id), payload: mode.to_string(), retain: true });
                let cs = self.cool_targets.get(r).and_then(|c| c.setpoint);
                mqtt.push(Out {
                    topic: format!("{}/{}/cool_target/avail", n.base, rc.id),
                    payload: if cs.is_some() { "online".into() } else { "offline".into() },
                    retain: true,
                });
                if let Some(v) = cs {
                    mqtt.push(Out { topic: format!("{}/{}/cool_target/state", n.base, rc.id), payload: format!("{v:.0}"), retain: true });
                }
                if let Some(c) = self.cool_targets.get(r) {
                    mqtt.push(Out {
                        topic: format!("{}/{}/cool_target/attr", n.base, rc.id),
                        payload: json!({"status": c.status, "stage": c.stage, "reason": c.reason, "mode": c.mode}).to_string(),
                        retain: true,
                    });
                }
            }
            rooms.push(tj);
        }
        let safety = sh.safety_stop();
        mqtt.push(Out {
            topic: format!("{}/enabled/state", n.base),
            payload: if self.settings.kill_switch { "ON".into() } else { "OFF".into() },
            retain: true,
        });
        mqtt.push(Out { topic: format!("{}/safety/state", n.base), payload: if safety.is_some() { "ON".into() } else { "OFF".into() }, retain: true });
        mqtt.push(Out {
            topic: format!("{}/safety/attr", n.base),
            payload: json!({"reason": safety.as_ref().map(|s| s.reason.clone()), "since": iso_opt(safety.as_ref().map(|s| s.since))}).to_string(),
            retain: true,
        });
        if let Some((ts, text)) = &self.p.last_change {
            let _ = ts;
            mqtt.push(Out { topic: format!("{}/last_change/state", n.base), payload: text.chars().take(250).collect(), retain: true });
        }
        // the same trust the policy needs before it acts on a person's presence
        let min_trust = sh.svc.presence.house_trust;
        let persons: Vec<Value> =
            cfg.persons.iter().zip(&self.p.trackers).map(|(p, t)| json!({"id": p.id, "name": p.name_ko, "state": presence_state(t, min_trust)})).collect();
        drop(st);
        let refit_next = self.next_refit(now);
        let state = json!({
            "version": env!("CARGO_PKG_VERSION"), "dry_run": sh.dry_run, "now": now,
            "mode": self.p.mode, "kill_switch": self.settings.kill_switch,
            "safety_stop": safety,
            "connection": {"ha": sh.ha.is_connected(), "mqtt": sh.mqtt_connected.load(std::sync::atomic::Ordering::SeqCst), "mqtt_enabled": self.mqtt_tx.is_some()},
            "outdoor": {"t": t_out.is_finite().then_some(t_out), "wind_kmh": wind.is_finite().then_some(wind), "rh": rh.is_finite().then_some(rh)},
            "persons": persons, "rooms": rooms,
            "last_change": self.p.last_change.as_ref().map(|(ts, t)| json!({"ts": ts, "text": t})),
            "queue": {"pending": self.queue_tx.max_capacity() - self.queue_tx.capacity()},
            "refit": {"last": self.p.refit_last, "next": refit_next, "running": self.refit_running},
        });
        let learning = self.learning_json();
        let model = self.model_json(refit_next);
        let settings = self.settings_json();
        {
            let mut s = crate::app::write(&sh.snap);
            s.state = state;
            s.learning = learning;
            s.model = model;
            s.settings = settings;
        }
        if let Some(tx) = &self.mqtt_tx {
            for o in mqtt {
                let _ = tx.try_send(o);
            }
        }
    }

    /// Next scheduled monthly refit (unix seconds), None if disabled.
    pub fn next_refit(&self, now: i64) -> Option<i64> {
        let rc = &self.sh.svc.refit;
        if !rc.enabled {
            return None;
        }
        let c = time::kst_civil(now);
        let mk = |y: i64, m: u32| time::days_from_civil(y, m, rc.day.clamp(1, 28)) * 86_400 - time::KST_OFFSET_S + (rc.hour * 3600.0) as i64;
        let this = mk(c.year, c.month);
        if this > now && self.p.refit_last.is_none_or(|l| l < this - 20 * 86_400) {
            return Some(this);
        }
        let (y, m) = if c.month == 12 { (c.year + 1, 1) } else { (c.year, c.month + 1) };
        Some(mk(y, m))
    }

    fn learning_json(&self) -> Value {
        let cfg = &self.sh.cfg;
        let slc = self.heating.p.sleep_learn.clone().unwrap_or_default();
        let mut sleep = Vec::new();
        for (r, rc) in cfg.rooms.iter().enumerate() {
            if !self.heating.p.rooms.get(&rc.id).is_some_and(|p| p.sleep) {
                continue;
            }
            let s = &self.heating.st.rooms[r].sleep;
            let (bed_wd, wake_wd) = self.heating.bed_wake(r, false);
            let (bed_we, wake_we) = self.heating.bed_wake(r, true);
            let one = |est: f64, vals: &[f64], onset: bool, we: bool| {
                let e = s.estimate(&slc, we, onset, est, 0.0);
                json!({"est": time::fmt_hhmm(est * 60.0), "n": e.n, "learned": e.learned, "values": vals})
            };
            sleep.push(json!({
                "room": rc.id, "name": rc.name_ko,
                "person": rc.sleeper.as_ref().and_then(|p| cfg.persons.iter().find(|x| &x.id == p)).map(|p| p.name_ko.clone()),
                "onset": {"weekday": one(bed_wd, &s.onset_wd, true, false), "weekend": one(bed_we, &s.onset_we, true, true)},
                "wake": {"weekday": one(wake_wd - 24.0, &s.wake_wd, false, false), "weekend": one(wake_we - 24.0, &s.wake_we, false, true)},
                "events": s.events.iter().rev().take(60).map(|(ts, k, v)| json!({"ts": ts, "kind": k, "value": v})).collect::<Vec<_>>(),
            }));
        }
        let arrival: Vec<Value> = cfg
            .persons
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let a = &self.p.arrivals[i];
                let e = |we: bool| {
                    a.estimate(&self.arrival_cfg, we)
                        .map(|x| json!({"median": x.median, "p20": x.p20, "p80": x.p80, "n": x.n, "values": if we { &a.weekend } else { &a.weekday }}))
                };
                json!({"person": p.id, "name": p.name_ko, "weekday": e(false), "weekend": e(true)})
            })
            .collect();
        json!({"sleep": sleep, "arrival": arrival})
    }

    fn model_json(&self, next: Option<i64>) -> Value {
        let cfg = &self.sh.cfg;
        let mut rooms = Vec::new();
        if let Some(m) = &self.models {
            for sm in &m.models {
                let name = cfg.rooms.iter().find(|r| r.id == sm.room).map(|r| r.name_ko.clone()).unwrap_or_default();
                let free = ha_thermal_core::model::Params::free(sm.params.kind, sm.channels);
                let params: serde_json::Map<String, Value> = free
                    .iter()
                    .filter(|k| !ha_thermal_core::model::is_meas(**k))
                    .map(|k| (format!("{k:?}").to_lowercase(), json!((sm.params.get(*k) * 1000.0).round() / 1000.0)))
                    .collect();
                let tc = ha_thermal_core::model::time_constants(&sm.params, 3.0);
                let fs = self.fit_summary.get(&sm.room).cloned().unwrap_or(Value::Null);
                let hist: Vec<Value> =
                    self.p
                        .refit_history
                        .iter()
                        .filter_map(|h| {
                            h["rooms"].as_array()?.iter().find(|x| x["room"] == sm.room.as_str()).map(
                                |x| json!({"ts": h["ts"], "accepted": x["accepted"], "rmse_old": x["rmse_old"], "rmse_new": x["rmse_new"], "note": x["note"]}),
                            )
                        })
                        .collect();
                rooms.push(json!({
                    "room": sm.room, "name": name, "kind": sm.params.kind.name(), "params": params,
                    "derived": {"tau_fast_h": tc.first(), "tau_slow_h": tc.get(1), "heatup_c_per_h": fs["heatup_c_per_h"], "equilibrium_0c": fs["equilibrium_0c"]},
                    "validation": fs["validation"], "history": hist,
                }));
            }
        }
        json!({
            "heating": {
                "rule": self.models.as_ref().map(|m| m.rule.name()),
                "last_refit": self.p.refit_last, "next_refit": next, "running": self.refit_running,
                "rooms": rooms,
                "policy": {"summary": policy_summary(&self.heating.p), "versions": self.p.versions.iter().map(|v| json!({"id": v.id, "ts": v.ts, "note": v.note, "current": Some(&v.id) == self.p.current_version.as_ref()})).collect::<Vec<_>>()},
                "simulation": self.fit_summary.get("_simulation").cloned().unwrap_or(Value::Null),
                "refit_log": self.p.refit_history.iter().rev().take(12).cloned().collect::<Vec<_>>(),
            },
            "cooling": if self.cooling_study.is_null() { Value::Null } else { self.cooling_study.clone() },
        })
    }

    /// `api/settings` JSON.
    pub fn settings_json(&self) -> Value {
        let cfg = &self.sh.cfg;
        let heat: Vec<Value> = cfg
            .rooms
            .iter()
            .filter_map(|rc| {
                let c = self.settings.comfort.get(&rc.id)?;
                Some(json!({"room": rc.id, "name": rc.name_ko, "enabled": self.settings.heating_on(&rc.id), "awake": c.awake, "idle": c.idle, "deep": c.deep, "band": [c.band.0, c.band.1], "sleep_band": c.sleep_band.map(|b| [b.0, b.1]), "sleep_room": rc.sleeper.is_some()}))
            })
            .collect();
        let trade = self.cooling_study.get("tradeoff");
        let cool: Vec<Value> = cfg
            .rooms
            .iter()
            .filter(|rc| rc.aircon.is_some())
            .map(|rc| json!({"room": rc.id, "name": rc.name_ko, "mode": self.settings.cool_mode(&rc.id), "tradeoff": trade.and_then(|t| t.get(&rc.id)).cloned().unwrap_or(Value::Null)}))
            .collect();
        let tariff = if self.settings.tariff.is_null() {
            self.cooling_study.get("tariff_defaults").cloned().unwrap_or(Value::Null)
        } else {
            self.settings.tariff.clone()
        };
        json!({
            "safe_bounds": {"heating": [crate::settings::HEAT_SAFE.0, crate::settings::HEAT_SAFE.1], "cooling": [crate::settings::COOL_SAFE.0, crate::settings::COOL_SAFE.1]},
            "heating": {"rooms": heat},
            "cooling": {"rooms": cool, "sleep_offset_early": self.settings.cooling.sleep_offset_early, "sleep_offset_deep": self.settings.cooling.sleep_offset_deep, "precool": self.settings.cooling.precool, "off_after_empty_min": self.settings.cooling.off_after_empty_min},
            "tariff": tariff,
        })
    }
}

/// Korean text of a cooling status code.
fn cool_status_ko(code: &str) -> String {
    match code {
        "off_season" => "냉방 시즌 아님",
        "off" => "에어컨 꺼짐",
        "idle" => "대기",
        "assist" => "보조 중",
        "auto" => "자동 조절 중",
        "applied" => "적용됨",
        "manual_hold" => "직접 바꾼 설정 유지",
        "waiting" => "곧 조정",
        "quiet_hours" => "밤 조용한 시간",
        "disabled" => "꺼짐",
        "unavailable" => "장치 응답 없음",
        other => other,
    }
    .to_string()
}

/// The tuned heating rules in plain Korean (Model view).
fn policy_summary(p: &ha_thermal_core::policy::heating::HeatingParams) -> String {
    use ha_thermal_core::policy::heating::SleepDetect;
    let sleep = match p.sleep_detect {
        SleepDetect::Window => "집에 있고 학습한 취침 시각이 지나면",
        SleepDetect::Activity => "취침 시간대에 방의 불과 기기가 꺼지면",
        SleepDetect::Hybrid => "취침 시간대에 불이 꺼지거나 취침 시각이 한참 지나면(PC가 꺼져 있을 때)",
    };
    let away = match p.away_min_outdoor {
        Some(t) => format!("모두 나가면 바깥이 {t}° 이상일 때만 외출 모드로 바꿔요"),
        None => "모두 나가면 외출 모드로 바꿔요".into(),
    };
    format!(
        "{sleep} 잠든 것으로 봐요. 새 추천은 {}분 동안 그대로일 때만 따라가고, 방 온도가 이미 설정보다 {}° 넘게 높으면 바꾸지 않아요. {}–{}에는 바꾸지 않고, 직접 바꾼 설정은 최대 {}시간 지켜요. {away}.",
        p.target_dwell_min,
        p.lazy_margin,
        time::fmt_hhmm(p.quiet_from * 60.0),
        time::fmt_hhmm(p.quiet_to * 60.0),
        p.hold_hours,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agreement_counts_each_minute_once() {
        let mut a = Agreement::default();
        // three refreshes in the same minute (step + two state events) count once
        a.record(600, true);
        a.record(610, false);
        a.record(659, false);
        assert_eq!((a.matches, a.samples), (1, 1));
        a.record(660, false);
        assert_eq!((a.matches, a.samples), (1, 2));
        assert_eq!(a.pct(), Some(50.0));
        assert_eq!(Agreement::default().pct(), None);
    }

    #[test]
    fn presence_below_trust_is_unknown() {
        let t = |state, trust| PresenceTracker { state, trust, ..Default::default() };
        assert_eq!(presence_state(&t(Presence::Home, 0.9), 0.5), "home");
        assert_eq!(presence_state(&t(Presence::Away, 0.9), 0.5), "away");
        assert_eq!(presence_state(&t(Presence::Away, 0.3), 0.5), "unknown");
        assert_eq!(presence_state(&t(Presence::Unknown, 1.0), 0.5), "unknown");
    }
}
