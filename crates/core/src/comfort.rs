//! Comfort model: ISO 7730 / ASHRAE 55 PMV for awake occupants (winter home clothing),
//! sleep-temperature literature for bedrooms, adapted to ondol (warm floor raises the mean
//! radiant temperature). Per-room targets and bands are read from the behavioural agent's
//! comfort_profile.json (heater-thermostat scale) when present.

use crate::config::Config;
use serde::{Deserialize, Serialize};

/// Predicted Mean Vote (ISO 7730:2005 Annex D algorithm).
/// ta, tr in C, vel in m/s, rh in %, met in met, clo in clo.
pub fn pmv(ta: f64, tr: f64, vel: f64, rh: f64, met: f64, clo: f64) -> f64 {
    let pa = rh * 10.0 * (16.6536 - 4030.183 / (ta + 235.0)).exp();
    let icl = 0.155 * clo;
    let m = met * 58.15;
    let w = 0.0;
    let mw = m - w;
    let fcl = if icl <= 0.078 { 1.0 + 1.29 * icl } else { 1.05 + 0.645 * icl };
    let hcf = 12.1 * vel.sqrt();
    let taa = ta + 273.0;
    let tra = tr + 273.0;
    let tcla = taa + (35.5 - ta) / (3.5 * icl + 0.1);
    let p1 = icl * fcl;
    let p2 = p1 * 3.96;
    let p3 = p1 * 100.0;
    let p4 = p1 * taa;
    let p5 = 308.7 - 0.028 * mw + p2 * (tra / 100.0).powi(4);
    let mut xn = tcla / 100.0;
    let mut xf = tcla / 50.0;
    let mut hc = hcf;
    for _ in 0..150 {
        if (xn - xf).abs() <= 0.00015 {
            break;
        }
        xf = (xf + xn) / 2.0;
        let hcn = 2.38 * (100.0 * xf - taa).abs().powf(0.25);
        hc = hcf.max(hcn);
        xn = (p5 + p4 * hc - p2 * xf.powi(4)) / (100.0 + p3 * hc);
    }
    let tcl = 100.0 * xn - 273.0;
    let hl1 = 3.05 * 0.001 * (5733.0 - 6.99 * mw - pa);
    let hl2 = if mw > 58.15 { 0.42 * (mw - 58.15) } else { 0.0 };
    let hl3 = 1.7 * 0.00001 * m * (5867.0 - pa);
    let hl4 = 0.0014 * m * (34.0 - ta);
    let hl5 = 3.96 * fcl * (xn.powi(4) - (tra / 100.0).powi(4));
    let hl6 = fcl * hc * (tcl - ta);
    let ts = 0.303 * (-0.036 * m).exp() + 0.028;
    ts * (mw - hl1 - hl2 - hl3 - hl4 - hl5 - hl6)
}

pub fn ppd(pmv: f64) -> f64 {
    100.0 - 95.0 * (-0.03353 * pmv.powi(4) - 0.2179 * pmv.powi(2)).exp()
}

/// Air temperature at which PMV = target, with tr = ta + dmrt.
pub fn solve_ta(target: f64, dmrt: f64, vel: f64, rh: f64, met: f64, clo: f64) -> f64 {
    let (mut lo, mut hi) = (10.0, 35.0);
    for _ in 0..60 {
        let mid = 0.5 * (lo + hi);
        if pmv(mid, mid + dmrt, vel, rh, met, clo) < target {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceBand {
    pub case: String,
    pub met: f64,
    pub clo: f64,
    pub dmrt: f64,
    pub neutral_air: f64,
    pub lo_air: f64,
    pub hi_air: f64,
}

/// Evidence-based awake comfort temperatures (air, occupied zone).
pub fn evidence_bands() -> Vec<EvidenceBand> {
    let cases = [
        ("앉아서 휴식/PC (met 1.0, clo 1.0, 온돌 MRT +1.0)", 1.0, 1.0, 1.0),
        ("가벼운 가사활동 (met 1.2, clo 0.9, 온돌 MRT +1.0)", 1.2, 0.9, 1.0),
        ("앉아서 휴식, 바닥난방 꺼짐 (met 1.0, clo 1.0, MRT -0.5)", 1.0, 1.0, -0.5),
        ("얇은 실내복 (met 1.1, clo 0.7, 온돌 MRT +1.0)", 1.1, 0.7, 1.0),
    ];
    cases
        .iter()
        .map(|(name, met, clo, dmrt)| EvidenceBand {
            case: name.to_string(),
            met: *met,
            clo: *clo,
            dmrt: *dmrt,
            neutral_air: solve_ta(0.0, *dmrt, 0.1, 40.0, *met, *clo),
            lo_air: solve_ta(-0.5, *dmrt, 0.1, 40.0, *met, *clo),
            hi_air: solve_ta(0.5, *dmrt, 0.1, 40.0, *met, *clo),
        })
        .collect()
}

/// Comfort specification of one room on the heater-thermostat scale.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomComfort {
    pub room: String,
    pub awake: f64,
    pub band: (f64, f64),
    pub idle: f64,
    pub deep: Option<f64>,
    pub sleep_band: Option<(f64, f64)>,
    pub lead_per_1c_min: f64,
    pub source: String,
}

pub fn load_profile(cfg: &Config) -> Vec<RoomComfort> {
    let prof: Option<serde_json::Value> = std::fs::read_to_string(&cfg.comfort_profile_path).ok().and_then(|s| serde_json::from_str(&s).ok());
    let off = cfg.assumptions.thermostat_to_air_offset;
    let ev = evidence_bands();
    let (e_lo, e_mid, e_hi) = (ev[0].lo_air - off, ev[0].neutral_air - off, ev[0].hi_air - off);
    cfg.rooms
        .iter()
        .map(|rc| {
            let def = RoomComfort {
                room: rc.id.clone(),
                awake: e_mid.round(),
                band: (e_lo.round(), e_hi.round()),
                idle: (e_mid - 1.0).round(),
                deep: rc.sleeper.as_ref().map(|_| 18.0),
                sleep_band: rc.sleeper.as_ref().map(|_| (17.0, 19.0)),
                lead_per_1c_min: 60.0,
                source: "evidence default (PMV, clo 1.0, met 1.0, MRT +1 C) minus thermostat offset".into(),
            };
            let Some(r) = prof.as_ref().and_then(|p| p.get("rooms")).and_then(|r| r.get(&rc.id)) else {
                return def;
            };
            let num = |k: &str| r.get(k).and_then(|v| v.as_f64());
            let pair = |v: Option<&serde_json::Value>| -> Option<(f64, f64)> {
                let a = v?.as_array()?;
                Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?))
            };
            let sleep = r.get("sleep").filter(|s| !s.is_null());
            RoomComfort {
                room: rc.id.clone(),
                awake: num("awake").unwrap_or(def.awake),
                band: pair(r.get("band")).unwrap_or(def.band),
                idle: num("idle").unwrap_or(def.idle),
                deep: sleep.and_then(|s| s.get("deep")).and_then(|v| v.as_f64()).or(if sleep.is_some() { def.deep } else { None }),
                sleep_band: sleep.and_then(|s| pair(s.get("band"))),
                lead_per_1c_min: num("lead_per_1C_min").unwrap_or(def.lead_per_1c_min),
                source: "comfort_profile.json (behavioural agent)".into(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pmv_reference_values() {
        // ISO 7730 Table D.1 example: ta=tr=22, v=0.1, rh=60, met=1.2, clo=0.5 -> PMV ~ -0.75
        let p = pmv(22.0, 22.0, 0.1, 60.0, 1.2, 0.5);
        assert!((p - (-0.75)).abs() < 0.1, "{p}");
        // ta=tr=27, v=0.1, rh=60, met 1.2, clo 0.5 -> ~0.77
        let p2 = pmv(27.0, 27.0, 0.1, 60.0, 1.2, 0.5);
        assert!((p2 - 0.77).abs() < 0.1, "{p2}");
        assert!((ppd(0.0) - 5.0).abs() < 1e-9);
        let n = solve_ta(0.0, 1.0, 0.1, 40.0, 1.0, 1.0);
        assert!(n > 19.0 && n < 24.0, "{n}");
    }
}
