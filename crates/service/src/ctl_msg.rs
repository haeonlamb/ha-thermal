//! Control messages (UI / MQTT), queue feedback, first-start seeding, refit orchestration.

use crate::app::ControlMsg;
use crate::controller::{Controller, Version, data, save};
use crate::queue::Executed;
use crate::settings::{RoomComfort, Settings};
use ha_thermal_core::guard::CoolPermission;
use serde_json::{Value, json};

impl Controller {
    /// Handle one control message.
    pub fn on_msg(&mut self, m: ControlMsg) {
        let sh = self.sh.clone();
        match m {
            ControlMsg::KillSwitch(on, tx) => {
                if self.settings.kill_switch != on {
                    self.settings.kill_switch = on;
                    sh.push_log("system", None, format!("스마트 난방 {}", if on { "켜짐" } else { "꺼짐(명령 중지)" }), None);
                    self.save_settings();
                }
                self.step();
                self.reply(tx, Ok(Value::Null));
            }
            ControlMsg::RoomHeating(room, on, tx) => {
                if sh.cfg.room_index(&room).is_none() {
                    return self.reply(tx, Err(format!("unknown room {room}")));
                }
                self.settings.heating_enabled.insert(room.clone(), on);
                sh.push_log("system", Some(&room), format!("{} 스마트 난방 {}", room_name(&sh, &room), if on { "켜짐" } else { "꺼짐" }), None);
                self.save_settings();
                self.step();
                self.reply(tx, Ok(Value::Null));
            }
            ControlMsg::RoomCooling(room, mode, tx) => {
                let Some(rc) = sh.cfg.rooms.iter().find(|r| r.id == room) else { return self.reply(tx, Err(format!("unknown room {room}"))) };
                if rc.aircon.is_none() {
                    return self.reply(tx, Err("이 방에는 에어컨이 없습니다".into()));
                }
                self.settings.cool_modes.insert(room.clone(), mode);
                sh.push_log("system", Some(&room), format!("{} 냉방 모드: {}", room_name(&sh, &room), cool_ko(mode)), None);
                self.save_settings();
                self.step();
                self.reply(tx, Ok(Value::Null));
            }
            ControlMsg::Settings(v, tx) => {
                let r = self.apply_settings(&v);
                match r {
                    Ok(()) => {
                        self.save_settings();
                        self.step();
                        let _ = tx.send(Ok(self.settings_json()));
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                    }
                }
            }
            ControlMsg::SafetyReset(tx) => {
                sh.reset_safety();
                self.pause_until = 0;
                sh.push_log("system", None, "안전 정지 해제".into(), Some(true));
                self.step();
                self.reply(Some(tx), Ok(Value::Null));
            }
            ControlMsg::Refit(tx) => {
                self.start_refit();
                self.reply(Some(tx), Ok(Value::Null));
            }
            ControlMsg::Rollback(id, tx) => {
                let r = self.rollback(&id);
                self.step();
                self.reply(Some(tx), r.map(|_| Value::Null));
            }
            ControlMsg::Executed(ex) => self.on_executed(ex),
            ControlMsg::Seeded(s) => self.on_seed(*s),
            ControlMsg::RefitDone(o) => self.on_refit(*o),
            ControlMsg::Shutdown(tx) => {
                self.persist();
                let tl = crate::app::read(&sh.timeline).clone();
                save(&sh.data_dir.join("timeline.json"), &tl);
                sh.push_log("system", None, "종료 (상태 저장 완료)".into(), None);
                let _ = tx.send(Ok(Value::Null));
                self.stopping = true;
            }
            ControlMsg::Republish => self.dirty = true,
        }
    }

    fn apply_settings(&mut self, v: &Value) -> Result<(), String> {
        let mut s = self.settings.clone();
        if let Some(rooms) = v.pointer("/heating/rooms").and_then(|x| x.as_array()) {
            for r in rooms {
                let id = r["room"].as_str().ok_or("room missing")?.to_string();
                let Some(cur) = s.comfort.get(&id).cloned() else { continue };
                let f = |k: &str, d: f64| r.get(k).and_then(|x| x.as_f64()).unwrap_or(d);
                let pair = |k: &str, d: Option<(f64, f64)>| -> Option<(f64, f64)> {
                    match r.get(k) {
                        Some(Value::Array(a)) if a.len() == 2 => Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?)),
                        Some(Value::Null) => None,
                        _ => d,
                    }
                };
                let c = RoomComfort {
                    awake: f("awake", cur.awake),
                    idle: f("idle", cur.idle),
                    deep: f("deep", cur.deep),
                    band: pair("band", Some(cur.band)).unwrap_or(cur.band),
                    sleep_band: pair("sleep_band", cur.sleep_band),
                };
                Settings::validate_comfort(&room_name(&self.sh, &id), &c)?;
                s.comfort.insert(id.clone(), c);
                if let Some(on) = r.get("enabled").and_then(|x| x.as_bool()) {
                    s.heating_enabled.insert(id, on);
                }
            }
        }
        if let Some(c) = v.get("cooling") {
            if let Some(rooms) = c.get("rooms").and_then(|x| x.as_array()) {
                for r in rooms {
                    let id = r["room"].as_str().ok_or("room missing")?.to_string();
                    if let Some(m) = r.get("mode").and_then(|m| serde_json::from_value::<CoolPermission>(m.clone()).ok()) {
                        s.cool_modes.insert(id, m);
                    }
                }
            }
            let f = |k: &str| c.get(k).and_then(|x| x.as_f64());
            if let Some(x) = f("sleep_offset_early") {
                if !(0.0..=2.0).contains(&x) {
                    return Err("수면 초반 오프셋은 0–2°C 범위".into());
                }
                s.cooling.sleep_offset_early = x;
            }
            if let Some(x) = f("sleep_offset_deep") {
                if !(0.0..=3.0).contains(&x) {
                    return Err("깊은 수면 오프셋은 0–3°C 범위".into());
                }
                s.cooling.sleep_offset_deep = x;
            }
            if let Some(x) = c.get("precool").and_then(|x| x.as_bool()) {
                s.cooling.precool = x;
            }
            if let Some(x) = f("off_after_empty_min") {
                if !(10.0..=240.0).contains(&x) {
                    return Err("빈 방 끄기 시간은 10–240분 범위".into());
                }
                s.cooling.off_after_empty_min = x;
            }
        }
        if let Some(t) = v.get("tariff").filter(|t| t.is_object()) {
            s.tariff = t.clone();
        }
        self.settings = s;
        self.sh.push_log("system", None, "설정 변경 저장".into(), Some(true));
        Ok(())
    }

    fn on_executed(&mut self, ex: Executed) {
        let sh = self.sh.clone();
        let delivery = ex.outcome.delivery();
        if let Some(it) = &ex.item.heating {
            self.heating.feedback(ex.ts, &[(it.clone(), delivery.clone())]);
        }
        if let Some(ci) = &ex.item.cooling {
            self.cooling.feedback(&[(ci.clone(), delivery)]);
        }
        self.publish_holds();
        if ex.outcome.reached_bus() {
            if ex.outcome.applied() {
                let text = format!("{} {} {}", ha_thermal_core::time::fmt_kst_short(ex.ts), sh.room_name(ex.item.room), ex.item.reason);
                self.p.last_change = Some((ex.ts, if sh.dry_run { format!("[관찰] {text}") } else { text }));
            }
            crate::app::write(&sh.timeline).mark(crate::timeline::CmdMark {
                ts: ex.ts,
                room: ex.item.room,
                label: ex.item.cmd.label(),
                ok: ex.outcome.applied(),
                dry_run: sh.dry_run,
            });
        }
        self.persist();
        self.dirty = true;
    }

    /// First start: learn from the recorder history (sleep/arrival seeds, 72 h timeline).
    pub fn start_seed(&mut self) {
        let sh = self.sh.clone();
        let slc = self.heating.p.sleep_learn.clone().unwrap_or_default();
        let ac = self.arrival_cfg.clone();
        let sleep_rooms: Vec<bool> = sh.cfg.rooms.iter().map(|r| self.heating.p.rooms.get(&r.id).is_some_and(|p| p.sleep)).collect();
        let tx = sh.ctl.clone();
        tokio::spawn(async move {
            sh.push_log("system", None, "녹화 기록으로 초기 학습 시작 (최근 10일)".into(), None);
            let mem = match crate::refit::fetch(&sh, 10, 0).await {
                Ok(m) => m,
                Err(e) => {
                    sh.push_log("system", None, format!("초기 학습용 기록을 가져오지 못함: {e:#}"), Some(false));
                    return;
                }
            };
            let cfg = sh.cfg.clone();
            let r = tokio::task::spawn_blocking(move || {
                let ds = ha_thermal_core::extract::extract(&mem, &cfg)?;
                anyhow::Ok(crate::seed::build(&cfg, &ds, &slc, &ac, &sleep_rooms))
            })
            .await;
            match r {
                Ok(Ok(seed)) => {
                    let _ = tx.send(ControlMsg::Seeded(Box::new(seed))).await;
                }
                Ok(Err(e)) => sh.push_log("system", None, format!("초기 학습 실패: {e:#}"), Some(false)),
                Err(e) => sh.push_log("system", None, format!("초기 학습 실패: {e}"), Some(false)),
            }
        });
    }

    /// Adopt the first-start seeds (only where nothing has been learned yet).
    pub fn on_seed(&mut self, s: crate::seed::SeedData) {
        for (rec, room) in s.sleep.into_iter().zip(self.heating.st.rooms.iter_mut()) {
            if let Some(rec) = rec
                && room.sleep.onset_wd.is_empty()
                && room.sleep.onset_we.is_empty()
            {
                room.sleep = rec;
            }
        }
        for (mut a, cur) in s.arrivals.into_iter().zip(self.p.arrivals.iter_mut()) {
            if cur.weekday.is_empty() && cur.weekend.is_empty() {
                a.last_state = None;
                a.away_since = None;
                *cur = a;
            }
        }
        {
            let mut tl = crate::app::write(&self.sh.timeline);
            for (r, v) in s.timeline.into_iter().enumerate() {
                tl.backfill(r, v);
            }
        }
        self.p.seeded = true;
        self.sh.push_log("learn", None, format!("기록 {:.1}일로 수면·귀가 학습 초기화 완료", s.days), Some(true));
        self.persist();
        self.dirty = true;
    }

    /// Start a refit job in the background (no-op while one runs or without models). The start
    /// is persisted first, so a crash during the job does not restart it in a loop.
    pub fn start_refit(&mut self) {
        if self.refit_running {
            return;
        }
        let Some(models) = self.models.clone() else {
            self.sh.push_log("refit", None, "모델이 없어 재학습을 건너뜀 (models.json 가져오기 필요)".into(), Some(false));
            return;
        };
        self.refit_running = true;
        self.p.refit_last = Some(self.sh.clock.now());
        self.persist();
        let sh = self.sh.clone();
        let params = self.params.clone();
        let comfort: Vec<ha_thermal_core::comfort::RoomComfort> = sh
            .cfg
            .rooms
            .iter()
            .filter_map(|rc| {
                let c = self.settings.comfort.get(&rc.id)?;
                Some(ha_thermal_core::comfort::RoomComfort {
                    room: rc.id.clone(),
                    awake: c.awake,
                    band: c.band,
                    idle: c.idle,
                    deep: rc.sleeper.as_ref().map(|_| c.deep),
                    sleep_band: c.sleep_band,
                    lead_per_1c_min: 60.0,
                    source: "settings".into(),
                })
            })
            .collect();
        let tx = sh.ctl.clone();
        tokio::spawn(async move {
            sh.push_log("refit", None, "월간 재학습 시작".into(), None);
            let now = sh.clock.now();
            let mem = match crate::refit::fetch(&sh, sh.svc.refit.days, 220).await {
                Ok(m) => m,
                Err(e) => {
                    let o = crate::refit::Outcome { ts: now, note: format!("history fetch failed: {e:#}"), ..Default::default() };
                    let _ = tx.send(ControlMsg::RefitDone(Box::new(o))).await;
                    return;
                }
            };
            let cfg = sh.cfg.clone();
            let rc = sh.svc.refit.clone();
            // a panic aborts the process (release profile); a join error is a shutdown
            match tokio::task::spawn_blocking(move || crate::refit::compute(&cfg, &rc, &mem, &models, &params, &comfort, now)).await {
                Ok(o) => {
                    let _ = tx.send(ControlMsg::RefitDone(Box::new(o))).await;
                }
                Err(e) => tracing::warn!("refit job did not finish: {e}"),
            }
        });
    }

    fn on_refit(&mut self, o: crate::refit::Outcome) {
        self.refit_running = false;
        let sh = self.sh.clone();
        self.p.refit_last = Some(o.ts);
        let id = ha_thermal_core::time::fmt_kst(o.ts).replace([' ', ':'], "-");
        let mut changed = false;
        if let Some(m) = &o.models {
            save(&data(&sh, &format!("models/models-{id}.json")), m);
            save(&data(&sh, "models/current.json"), m);
            self.models = Some(m.clone());
            changed = true;
        }
        if let Some(p) = o.params.clone() {
            self.adopt_params(p, Some(data(&sh, &format!("params/params-{id}.json"))));
            changed = true;
        }
        if let Some(c) = &o.cooling {
            save(&data(&sh, "cooling.json"), c);
            self.cooling_study = c.clone();
        }
        if changed {
            // snapshot the previous current version too, so rollback always has a target
            self.p.versions.push(Version { id: id.clone(), ts: o.ts, note: o.note.clone() });
            self.p.current_version = Some(id);
        }
        let summary = json!({"ts": o.ts, "ok": o.ok, "note": o.note, "rooms": o.rooms, "opt": o.opt});
        self.p.refit_history.push(summary);
        let k = self.p.refit_history.len().saturating_sub(24);
        self.p.refit_history.drain(0..k);
        sh.push_log("refit", None, format!("재학습 완료: {}", o.note), Some(o.ok));
        self.persist();
        self.dirty = true;
    }

    fn rollback(&mut self, id: &str) -> Result<(), String> {
        let sh = self.sh.clone();
        let m: Option<ha_thermal_sim::scenarios::StoredModels> = crate::persist::read_json(&data(&sh, &format!("models/models-{id}.json")));
        let p: Option<ha_thermal_core::policy::heating::HeatingParams> = crate::persist::read_json(&data(&sh, &format!("params/params-{id}.json")));
        if m.is_none() && p.is_none() {
            return Err(format!("버전 {id} 을(를) 찾을 수 없음"));
        }
        if let Some(m) = m {
            save(&data(&sh, "models/current.json"), &m);
            self.models = Some(m);
        }
        if let Some(p) = p {
            self.adopt_params(p, None);
        }
        self.p.current_version = Some(id.to_string());
        sh.push_log("refit", None, format!("버전 {id} 로 되돌림"), Some(true));
        self.persist();
        Ok(())
    }

    /// Called every step: start the monthly refit when due.
    pub fn maybe_refit(&mut self, now: i64) {
        let rc = &self.sh.svc.refit;
        if !rc.enabled || self.refit_running || self.models.is_none() {
            return;
        }
        let c = ha_thermal_core::time::kst_civil(now);
        let slot = ha_thermal_core::time::days_from_civil(c.year, c.month, rc.day.clamp(1, 28)) * 86_400 - ha_thermal_core::time::KST_OFFSET_S
            + (rc.hour * 3600.0) as i64;
        if now >= slot && now - slot < 7 * 86_400 && self.p.refit_last.is_none_or(|l| l < slot) {
            self.start_refit();
        }
    }
}

fn room_name(sh: &crate::app::Shared, id: &str) -> String {
    sh.cfg.rooms.iter().find(|r| r.id == id).map(|r| r.name_ko.clone()).unwrap_or_else(|| id.to_string())
}

/// Korean name of a cooling mode.
pub fn cool_ko(m: CoolPermission) -> &'static str {
    match m {
        CoolPermission::Off => "끔",
        CoolPermission::Assist => "보조",
        CoolPermission::Auto => "자동",
    }
}
