//! Per-person presence and trust.
//!
//! Signal priority (same as the household's template sensors): a force switch, then the phone's
//! reported home Wi-Fi SSID, then the GPS zone, then the router/AP client tracker; an existing
//! presence binary_sensor is the last fallback. Trust comes from the freshness of the deciding
//! signal (exponential half-life per source) and agreement with the others. Coordinates are
//! never read: zone states are enough and keep location details out of the service.

#![warn(missing_docs)]

use crate::policy::{PersonObs, Presence};
use serde::{Deserialize, Serialize};

/// Presence model settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PresenceCfg {
    /// freshness half-life of the SSID report (h)
    pub ssid_half_life_h: f64,
    /// Freshness half-life of the GPS zone state (hours).
    pub gps_half_life_h: f64,
    /// Freshness half-life of an away router/AP tracker state (hours).
    pub router_half_life_h: f64,
    /// below this trust the state is Unknown (rooms that depend on the person do nothing)
    pub min_trust: f64,
    /// trust needed for whole-house decisions
    pub house_trust: f64,
    /// presence off is applied only after this many seconds (Wi-Fi / GPS flicker)
    pub off_delay_s: i64,
}

impl Default for PresenceCfg {
    fn default() -> Self {
        PresenceCfg { ssid_half_life_h: 6.0, gps_half_life_h: 8.0, router_half_life_h: 12.0, min_trust: MIN_TRUST, house_trust: 0.5, off_delay_s: 120 }
    }
}

/// One live signal: entity state and age (seconds since last report/update).
#[derive(Debug, Clone)]
pub struct Signal {
    /// Entity state as reported (e.g. "home", "not_home", an SSID, "unavailable").
    pub state: String,
    /// Seconds since the entity last reported or updated.
    pub age_s: f64,
}

impl Signal {
    fn ok(&self) -> bool {
        !matches!(self.state.as_str(), "unknown" | "unavailable" | "")
    }
}

/// The live signals of one person (None = not configured / not available).
#[derive(Debug, Clone, Default)]
pub struct PersonSignals {
    /// Force-home switch.
    pub force: Option<Signal>,
    /// Phone-reported Wi-Fi SSID sensor.
    pub ssid: Option<Signal>,
    /// GPS device tracker (zone state).
    pub gps: Option<Signal>,
    /// Router / access-point client tracker.
    pub router: Option<Signal>,
    /// Existing presence binary_sensor, used only when nothing else is available.
    pub fallback: Option<Signal>,
}

/// Instantaneous presence of one person.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresenceEstimate {
    /// Home / away / unknown.
    pub state: Presence,
    /// Confidence 0..1 (whole-house decisions and learning need at least `house_trust`).
    pub trust: f64,
    /// deciding source: force | ssid | gps | router | fallback | none
    pub source: String,
}

fn fresh(age_s: f64, half_life_h: f64) -> f64 {
    if !age_s.is_finite() || age_s < 0.0 {
        return 0.0;
    }
    0.5f64.powf(age_s / 3600.0 / half_life_h.max(0.01))
}

fn is_home(s: &Signal) -> bool {
    matches!(s.state.as_str(), "home" | "on")
}

/// Default trust below which a person counts as unknown: a phone that stopped reporting days
/// ago must not read as "away". The JSON layer uses the same threshold for display.
pub const MIN_TRUST: f64 = 0.5;

/// Instantaneous estimate from the signals (no debounce).
///
/// The state follows the priority chain; it is `Unknown` when no signal is available or trust
/// falls below `min_trust` ([`MIN_TRUST`] by default). Phones report the SSID only when it
/// changes, so an old "home" SSID is still good evidence; trust (used for whole-house decisions
/// and learning) comes from agreement between sources and the freshness of away signals.
pub fn evaluate(c: &PresenceCfg, home_ssids: &[String], s: &PersonSignals) -> PresenceEstimate {
    if let Some(f) = &s.force
        && f.state == "on"
    {
        return PresenceEstimate { state: Presence::Home, trust: 1.0, source: "force".into() };
    }
    let gps = s.gps.as_ref().filter(|g| g.ok());
    let gps_home = gps.is_some_and(is_home);
    let gps_trust = gps.map(|g| fresh(g.age_s, c.gps_half_life_h)).unwrap_or(0.0);
    let router = s.router.as_ref().filter(|r| r.ok());
    let router_home = router.map(is_home);
    if let Some(ss) = s.ssid.as_ref().filter(|x| x.ok()) {
        let on_home_wifi = home_ssids.iter().any(|h| h == &ss.state);
        if on_home_wifi {
            let trust = match router_home {
                Some(true) => HOME_AGREE_TRUST,
                // the phone may have dropped Wi-Fi for power saving; still home, but less sure
                Some(false) => HOME_CONFLICT_TRUST,
                None => HOME_SSID_ONLY_TRUST.max(fresh(ss.age_s, c.ssid_half_life_h * 4.0)),
            };
            return finish(c, true, trust, "ssid");
        }
        // another network / not connected: home only if the GPS zone says so
        let t = fresh(ss.age_s, c.ssid_half_life_h).max(gps_trust);
        let agree = router_home == Some(gps_home);
        return finish(c, gps_home, (t + if agree { AGREE_BONUS } else { 0.0 }).min(1.0), "ssid");
    }
    if let Some(r) = router {
        let home = is_home(r) || gps_home;
        let t = if is_home(r) { ROUTER_HOME_TRUST } else { fresh(r.age_s, c.router_half_life_h).max(if gps.is_some() && !gps_home { gps_trust } else { 0.0 }) };
        return finish(c, home, t, "router");
    }
    if let Some(g) = gps {
        return finish(c, is_home(g), gps_trust, "gps");
    }
    if let Some(f) = s.fallback.as_ref().filter(|x| x.ok()) {
        return finish(c, is_home(f), FALLBACK_TRUST, "fallback");
    }
    PresenceEstimate { state: Presence::Unknown, trust: 0.0, source: "none".into() }
}

/// Trust when the phone is on the home Wi-Fi and the router sees it.
pub const HOME_AGREE_TRUST: f64 = 0.95;
/// Home Wi-Fi reported, but the router does not see the phone.
pub const HOME_CONFLICT_TRUST: f64 = 0.55;
/// Home Wi-Fi reported, no router tracker configured (floor; fresher reports score higher).
pub const HOME_SSID_ONLY_TRUST: f64 = 0.7;
/// Router tracker reports the phone connected.
pub const ROUTER_HOME_TRUST: f64 = 0.9;
/// Only the legacy presence sensor is available.
pub const FALLBACK_TRUST: f64 = 0.5;
/// Bonus when two independent sources agree.
pub const AGREE_BONUS: f64 = 0.15;

fn finish(c: &PresenceCfg, home: bool, trust: f64, src: &str) -> PresenceEstimate {
    let state = if trust < c.min_trust {
        Presence::Unknown
    } else if home {
        Presence::Home
    } else {
        Presence::Away
    };
    PresenceEstimate { state, trust, source: src.into() }
}

/// Debounced tracker per person: arrival is immediate, departure needs `off_delay_s`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PresenceTracker {
    /// Debounced presence.
    pub state: Presence,
    /// Trust of the latest estimate (0..1).
    pub trust: f64,
    /// Signal that decided the latest estimate.
    pub source: String,
    /// Since when (unix seconds) the signals say away while the debounced state is still home.
    pub away_candidate_since: Option<i64>,
    /// When the debounced state last changed (unix seconds).
    pub changed_ts: i64,
}

impl PresenceTracker {
    /// Feed one estimate at `now` (unix seconds); returns the debounced observation for the policy.
    pub fn update(&mut self, c: &PresenceCfg, now: i64, e: &PresenceEstimate) -> PersonObs {
        self.trust = e.trust;
        self.source = e.source.clone();
        let next = if self.state == Presence::Home && e.state == Presence::Away {
            let since = *self.away_candidate_since.get_or_insert(now);
            if now - since >= c.off_delay_s { Presence::Away } else { Presence::Home }
        } else {
            e.state
        };
        if e.state != Presence::Away {
            self.away_candidate_since = None;
        }
        if next != self.state {
            self.changed_ts = now;
            self.state = next;
            self.away_candidate_since = None;
        }
        PersonObs { state: self.state, trusted: self.state != Presence::Unknown && self.trust >= c.house_trust }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sig(s: &str, age_h: f64) -> Option<Signal> {
        Some(Signal { state: s.into(), age_s: age_h * 3600.0 })
    }

    #[test]
    fn priority_and_trust() {
        let c = PresenceCfg::default();
        let ss = vec!["home".to_string()];
        // fresh home SSID wins over a stale GPS away
        let e = evaluate(&c, &ss, &PersonSignals { ssid: sig("home", 0.2), gps: sig("not_home", 30.0), ..Default::default() });
        assert_eq!(e.state, Presence::Home);
        assert!(e.trust > 0.9);
        assert_eq!(e.source, "ssid");
        // other SSID + GPS away -> away, trusted when fresh
        let e = evaluate(&c, &ss, &PersonSignals { ssid: sig("office-wifi", 0.1), gps: sig("not_home", 0.1), ..Default::default() });
        assert_eq!(e.state, Presence::Away);
        assert!(e.trust > c.house_trust);
        // SSID unavailable -> router decides
        let e = evaluate(&c, &ss, &PersonSignals { ssid: sig("unavailable", 0.0), router: sig("home", 50.0), ..Default::default() });
        assert_eq!((e.state, e.source.as_str()), (Presence::Home, "router"));
        // a phone that stopped reporting days ago is unknown, not away
        let e = evaluate(&c, &ss, &PersonSignals { router: sig("not_home", 72.0), gps: sig("not_home", 72.0), ..Default::default() });
        assert_eq!(e.state, Presence::Unknown);
        assert!(e.trust < c.min_trust);
        // a fresh away signal is still away
        let e = evaluate(&c, &ss, &PersonSignals { router: sig("not_home", 0.5), gps: sig("not_home", 0.5), ..Default::default() });
        assert_eq!(e.state, Presence::Away);
        // home SSID reported 10 h ago (phones report on change only) is still home and trusted
        let e = evaluate(&c, &ss, &PersonSignals { ssid: sig("home", 10.0), ..Default::default() });
        assert_eq!(e.state, Presence::Home);
        assert!(e.trust >= c.house_trust);
        let e = evaluate(&c, &ss, &PersonSignals { ssid: sig("home", 10.0), router: sig("home", 3.0), ..Default::default() });
        assert!(e.trust > 0.9, "agreement");
        // nothing at all -> unknown
        let e = evaluate(&c, &ss, &PersonSignals::default());
        assert_eq!(e.state, Presence::Unknown);
        // force switch
        let e = evaluate(&c, &ss, &PersonSignals { force: sig("on", 100.0), ..Default::default() });
        assert_eq!(e.state, Presence::Home);
    }

    #[test]
    fn departure_is_debounced() {
        let c = PresenceCfg::default();
        let mut t = PresenceTracker::default();
        let home = PresenceEstimate { state: Presence::Home, trust: 1.0, source: "ssid".into() };
        let away = PresenceEstimate { state: Presence::Away, trust: 1.0, source: "ssid".into() };
        assert_eq!(t.update(&c, 0, &home).state, Presence::Home);
        assert_eq!(t.update(&c, 30, &away).state, Presence::Home, "flicker");
        assert_eq!(t.update(&c, 60, &home).state, Presence::Home);
        assert_eq!(t.update(&c, 100, &away).state, Presence::Home);
        assert_eq!(t.update(&c, 219, &away).state, Presence::Home);
        assert_eq!(t.update(&c, 221, &away).state, Presence::Away);
        assert_eq!(t.update(&c, 222, &home).state, Presence::Home, "arrival immediate");
    }
}
