//! Korean texts and JSON snapshots for the UI / MQTT.

use ha_thermal_core::policy::heating::{Occ, RoomTarget, Status};
use ha_thermal_core::time;
use serde_json::{Value, json};

/// API key of a status.
pub fn status_key(s: Status) -> &'static str {
    match s {
        Status::Applied => "applied",
        Status::Commanded => "commanded",
        Status::RoomWarm => "room_warm",
        Status::ManualHold => "manual_hold",
        Status::Away => "away",
        Status::Waiting => "waiting",
        Status::QuietHours => "quiet_hours",
        Status::MildOutside => "mild_outside",
        Status::Uncertain => "uncertain",
        Status::Unavailable => "unavailable",
        Status::AirconOn => "aircon_on",
        Status::Disabled => "disabled",
    }
}

/// Korean text of a status.
pub fn status_text(s: Status) -> &'static str {
    match s {
        Status::Applied => "적용됨",
        Status::Commanded => "방금 조정",
        Status::RoomWarm => "방이 따뜻해 그대로",
        Status::ManualHold => "직접 바꾼 설정 유지",
        Status::Away => "외출 모드",
        Status::Waiting => "곧 조정",
        Status::QuietHours => "밤 조용한 시간",
        Status::MildOutside => "바깥이 따뜻함",
        Status::Uncertain => "재실 확인 중",
        Status::Unavailable => "장치 응답 없음",
        Status::AirconOn => "에어컨 가동 중",
        Status::Disabled => "꺼짐",
    }
}

/// Korean name of a sleep stage.
pub fn stage_ko(s: &str) -> &'static str {
    match s {
        "early" => "잠든 직후",
        "deep" => "깊은 잠",
        "prewake" => "일어날 준비",
        _ => "",
    }
}

/// Korean name of an occupancy class.
pub fn occ_ko(o: Occ) -> &'static str {
    match o {
        Occ::Unknown => "재실 확인 중",
        Occ::Away => "집 비움",
        Occ::Absent => "방 비어 있음",
        Occ::Asleep => "자는 중",
        Occ::Active => "활동 중",
        Occ::Idle => "조용함",
    }
}

/// Whole degrees with a real minus sign ("−3°").
fn deg(v: f64) -> String {
    let r = v.round();
    if r < 0.0 { format!("−{:.0}°", -r) } else { format!("{r:.0}°") }
}

/// Why a room has its target, as one sentence a family member can read: the situation and its
/// base temperature, then the outdoor and preference adjustments, then the final target if those
/// (or the safety limits) moved it. `_wind` is kept for the signature: wind only matters through
/// the outdoor adjustment the policy already applied.
pub fn reason(t: &RoomTarget, t_out: f64, _wind: f64, heater_away: bool) -> String {
    if heater_away {
        return match t.target {
            Some(v) => format!("월패드가 외출 모드라 그대로 둬요 (평소라면 {})", deg(v)),
            None => "월패드가 외출 모드라 그대로 둬요".into(),
        };
    }
    let situation = match t.occ {
        Occ::Unknown => return "집에 누가 있는지 확실하지 않아 그대로 둬요".into(),
        Occ::Away => return "모두 외출해서 외출 모드(10°)로 둬요".into(),
        Occ::Asleep => match t.stage {
            "early" => "잠든 직후라",
            "deep" => "깊이 자는 시간이라",
            _ => "곧 일어날 시간이라",
        },
        Occ::Active => "방을 쓰는 중이라",
        Occ::Idle => "집에 있지만 방이 조용해서",
        Occ::Absent => "방이 비어 있어서",
    };
    let mut parts = vec![format!("{situation} {}", deg(t.base))];
    if t.comp > 0.0 {
        let out = if t_out.is_finite() { format!("바깥이 {}로 추워서", deg(t_out)) } else { "바깥이 추워서".into() };
        parts.push(format!("{out} +{}", deg(t.comp)));
    } else if t_out.is_finite() {
        parts.push(format!("바깥 {}라 보정 없음", deg(t_out)));
    }
    if t.nudge > 0.0 {
        parts.push(format!("평소 직접 올리는 편이라 +{}", deg(t.nudge)));
    } else if t.nudge < 0.0 {
        parts.push(format!("평소 직접 내리는 편이라 {}", deg(t.nudge)));
    }
    let mut s = parts.join(", ");
    if let Some(v) = t.target.filter(|v| (v - t.base).abs() >= 0.5) {
        s.push_str(&format!(" → 추천 {}", deg(v)));
    }
    s
}

/// Decimal hours as "HH:MM" (null if unknown).
pub fn hhmm(h: Option<f64>) -> Value {
    match h {
        Some(v) if v.is_finite() => json!(time::fmt_hhmm(v * 60.0)),
        _ => Value::Null,
    }
}

/// Unix seconds as ISO-8601 (null if None).
pub fn iso_opt(ts: Option<i64>) -> Value {
    match ts {
        Some(t) => json!(crate::ha::iso(t as f64)),
        None => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(occ: Occ, stage: &'static str, base: f64, comp: f64, nudge: f64) -> RoomTarget {
        RoomTarget {
            target: Some(base + comp + nudge),
            occ,
            stage,
            base,
            comp,
            nudge,
            status: Status::Waiting,
            hold_until: None,
            bed_est: None,
            wake_est: None,
            lead_min: 0.0,
            quiet_min: 0.0,
            present: true,
        }
    }

    #[test]
    fn reason_reads_as_a_sentence() {
        assert_eq!(reason(&target(Occ::Idle, "awake", 20.0, 0.0, 0.0), 9.2, 10.0, false), "집에 있지만 방이 조용해서 20°, 바깥 9°라 보정 없음");
        assert_eq!(
            reason(&target(Occ::Active, "awake", 20.0, 1.0, 1.0), -8.4, 30.0, false),
            "방을 쓰는 중이라 20°, 바깥이 −8°로 추워서 +1°, 평소 직접 올리는 편이라 +1° → 추천 22°"
        );
        assert_eq!(reason(&target(Occ::Asleep, "deep", 19.0, 0.0, 0.0), f64::NAN, f64::NAN, false), "깊이 자는 시간이라 19°");
        assert_eq!(reason(&target(Occ::Active, "awake", 20.0, 0.0, 0.0), 3.0, 5.0, true), "월패드가 외출 모드라 그대로 둬요 (평소라면 20°)");
    }
}
