//! Service configuration (`service:` section of config.yaml + add-on options) and the runtime
//! settings the owner edits in the UI (persisted in /data/settings.json).

use ha_thermal_core::guard::{CoolPermission, GuardCfg};
use ha_thermal_core::policy::heating::HeatingParams;
use ha_thermal_core::presence::PresenceCfg;
use ha_thermal_core::season::SeasonCfg;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Ingress web server.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HttpCfg {
    /// Listening port (the add-on manifest's `ingress_port`).
    pub port: u16,
    /// accept requests from anywhere (development); otherwise only the ingress proxy + localhost
    pub allow_any: bool,
}

impl Default for HttpCfg {
    fn default() -> Self {
        HttpCfg { port: 8099, allow_any: false }
    }
}

/// MQTT discovery (never used in observation mode).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct MqttCfg {
    /// Publish entities via MQTT discovery.
    pub enabled: bool,
    /// Home Assistant discovery prefix.
    pub discovery_prefix: String,
    /// Prefix of the state and command topics.
    pub topic_prefix: String,
    /// explicit broker (development); add-on: from the Supervisor services API
    pub host: Option<String>,
    /// Explicit broker port (development).
    pub port: Option<u16>,
    /// Explicit broker user (development).
    pub username: Option<String>,
    /// Explicit broker password (development).
    pub password: Option<String>,
}

impl Default for MqttCfg {
    fn default() -> Self {
        MqttCfg {
            enabled: true,
            discovery_prefix: "homeassistant".into(),
            topic_prefix: "ha_thermal".into(),
            host: None,
            port: None,
            username: None,
            password: None,
        }
    }
}

/// Monthly self-refit.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RefitCfg {
    /// Run the refit automatically.
    pub enabled: bool,
    /// day of month and KST hour for the monthly run
    pub day: u32,
    /// KST hour (decimal) of the monthly run.
    pub hour: f64,
    /// history window fetched from the recorder (days)
    pub days: u32,
    /// worker threads (low priority)
    pub threads: usize,
    /// Optimiser evaluations per room fit.
    pub fit_budget: usize,
    /// relative hold-out improvement needed to accept a new room model
    pub min_improvement: f64,
    /// Re-optimise the controller parameters after a refit.
    pub optimize: bool,
    /// Local-search rounds of the re-optimisation.
    pub opt_rounds: usize,
    /// Monte-Carlo scenarios per evaluation in the re-optimisation.
    pub opt_mc: usize,
}

impl Default for RefitCfg {
    fn default() -> Self {
        RefitCfg { enabled: true, day: 1, hour: 2.0, days: 10, threads: 2, fit_budget: 3000, min_improvement: 0.02, optimize: true, opt_rounds: 6, opt_mc: 6 }
    }
}

/// The `service:` section of config.yaml.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ServiceCfg {
    /// Observation mode: decide and log, never call services or publish (overridden by the add-on option).
    pub dry_run: bool,
    /// Web server.
    pub http: HttpCfg,
    /// MQTT discovery.
    pub mqtt: MqttCfg,
    /// Season lock.
    pub season: SeasonCfg,
    /// Command rules.
    pub guard: GuardCfg,
    /// Presence model.
    pub presence: PresenceCfg,
    /// Monthly refit.
    pub refit: RefitCfg,
    /// dry-run comparison: entity pattern of the legacy controller's target, `{room}` = room id
    pub compare_entity: Option<String>,
    /// adopt this entity's on/off as the initial kill-switch state on first start
    pub migrate_kill_switch_from: Option<String>,
    /// initial tuned heating parameters (HeatingParams JSON), imported on first start
    pub params_file: Option<String>,
    /// initial fitted models (models.json), imported on first start
    pub models_file: Option<String>,
    /// cooling study (cooling.json), imported on first start / when newer
    pub cooling_file: Option<String>,
    /// apply the production options (robust learner etc.) to imported parameters
    pub production_options: bool,
    /// on first start copy the legacy YAML package's helpers (preference score, manual hold,
    /// last command time/value per room) so behaviour and the 30-min budget continue seamlessly
    pub migrate_yaml_helpers: bool,
}

/// Helper entity patterns of the legacy YAML package (`{room}` = room id).
pub const YAML_PREF_SCORE: &str = "input_number.{room}_heating_pref_score";
/// Legacy manual-hold end (`input_datetime`, KST local time).
pub const YAML_HOLD_UNTIL: &str = "input_datetime.{room}_heating_hold_until";
/// Legacy last command time (`input_datetime`, KST local time).
pub const YAML_LAST_CMD: &str = "input_datetime.{room}_heating_last_cmd";
/// Legacy last command setpoint (`input_number`, °C).
pub const YAML_LAST_CMD_VALUE: &str = "input_number.{room}_heating_last_cmd_value";

/// Everything loaded at start.
pub struct Loaded {
    /// Site configuration.
    pub site: ha_thermal_core::config::Config,
    /// Service configuration.
    pub svc: ServiceCfg,
    /// The file that was loaded.
    pub config_path: Option<PathBuf>,
}

/// Load config: the explicit path, else /config/config.yaml (add-on config dir), else
/// /data/config.yaml. Add-on options (/data/options.json) override `dry_run` / `log_level`.
pub fn load(path: Option<&Path>, data_dir: &Path) -> anyhow::Result<Loaded> {
    let candidates: Vec<PathBuf> = match path {
        Some(p) => vec![p.to_path_buf()],
        None => vec![PathBuf::from("/config/config.yaml"), data_dir.join("config.yaml")],
    };
    let p = candidates
        .iter()
        .find(|p| p.exists())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no config file found (tried {candidates:?}); see examples/config.example.yaml"))?;
    let s = std::fs::read_to_string(&p)?;
    let v: serde_json::Value = serde_norway::from_str(&s)?;
    let mut site = ha_thermal_core::config::Config::from_yaml_str(&s)?;
    if let Some(base) = p.parent() {
        site.resolve_relative(base);
    }
    site.validate()?;
    let mut svc: ServiceCfg = match v.get("service") {
        Some(x) => serde_json::from_value(x.clone())?,
        None => ServiceCfg { production_options: true, ..Default::default() },
    };
    if v.get("service").and_then(|x| x.get("production_options")).is_none() {
        svc.production_options = true;
    }
    if let Some(o) = std::fs::read_to_string(data_dir.join("options.json")).ok().and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()) {
        if let Some(d) = o.get("dry_run").and_then(|x| x.as_bool()) {
            svc.dry_run = d;
        }
        if let Some(f) = o.get("refit_enabled").and_then(|x| x.as_bool()) {
            svc.refit.enabled = f;
        }
    }
    Ok(Loaded { site, svc, config_path: Some(p) })
}

/// Comfort targets of one room (°C, heater-thermostat scale).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomComfort {
    /// Target while active.
    pub awake: f64,
    /// Target while idle by day.
    pub idle: f64,
    /// Deep-sleep / night target.
    pub deep: f64,
    /// Awake comfort band (lo, hi); targets must lie inside, the band inside the safe bounds.
    pub band: (f64, f64),
    /// Sleep comfort band (lo, hi) for sleeping rooms.
    pub sleep_band: Option<(f64, f64)>,
}

/// Owner-editable cooling options (applied on top of the validated cooling parameters).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CoolingOptions {
    /// Night setpoint offset after bedtime (°C above the person's setpoint).
    pub sleep_offset_early: f64,
    /// Offset later in the night (°C above the person's setpoint).
    pub sleep_offset_deep: f64,
    /// Pre-cool before a predicted arrival (auto rooms only).
    pub precool: bool,
    /// Auto rooms: turn the aircon off after the room has been empty this long (minutes).
    pub off_after_empty_min: f64,
}

impl Default for CoolingOptions {
    fn default() -> Self {
        CoolingOptions { sleep_offset_early: 1.0, sleep_offset_deep: 2.0, precool: false, off_after_empty_min: 30.0 }
    }
}

/// Owner-editable runtime settings.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Settings {
    /// Master switch.
    pub kill_switch: bool,
    /// The legacy kill switch state has been imported once.
    pub kill_switch_migrated: bool,
    /// Per-room heating switch (missing = on).
    pub heating_enabled: BTreeMap<String, bool>,
    /// Per-room cooling mode (missing = assist).
    pub cool_modes: BTreeMap<String, CoolPermission>,
    /// Per-room comfort targets.
    pub comfort: BTreeMap<String, RoomComfort>,
    /// Cooling options.
    pub cooling: CoolingOptions,
    /// Edited tariff parameters (null = the cooling study's defaults).
    pub tariff: serde_json::Value,
}

/// Safe bounds for heating comfort settings (°C).
/// Safe range for heating comfort bands (°C, heater-thermostat scale).
pub const HEAT_SAFE: (f64, f64) = (16.0, 24.0);
/// Range every heating target must lie in (°C); the policy clamps to the same range.
pub const HEAT_TARGETS: (f64, f64) = (18.0, 23.0);
/// The deep-sleep target may exceed the sleep band by this much (°C), as in the optimiser.
pub const DEEP_ABOVE_BAND_C: f64 = 1.0;
/// Safe bounds for cooling setpoints (°C).
pub const COOL_SAFE: (f64, f64) = (24.0, 28.0);

impl Settings {
    /// Whether heating control is on for a room.
    pub fn heating_on(&self, room: &str) -> bool {
        self.heating_enabled.get(room).copied().unwrap_or(true)
    }
    /// Cooling mode of a room.
    pub fn cool_mode(&self, room: &str) -> CoolPermission {
        self.cool_modes.get(room).copied().unwrap_or(CoolPermission::Assist)
    }

    /// Defaults from the heating parameters (A/I/D) and the comfort profile bands.
    pub fn fill_defaults(&mut self, p: &HeatingParams, bands: &[(String, (f64, f64), Option<(f64, f64)>)]) {
        for (id, band, sb) in bands {
            if let Some(r) = p.rooms.get(id) {
                self.comfort.entry(id.clone()).or_insert(RoomComfort { awake: r.awake, idle: r.idle, deep: r.deep, band: *band, sleep_band: *sb });
            }
        }
    }

    /// Validate a comfort entry against its band and the safe bounds.
    pub fn validate_comfort(room: &str, c: &RoomComfort) -> Result<(), String> {
        let (slo, shi) = HEAT_SAFE;
        let inb = |v: f64, (lo, hi): (f64, f64)| v >= lo - 1e-9 && v <= hi + 1e-9;
        if c.band.0 > c.band.1 || !inb(c.band.0, HEAT_SAFE) || !inb(c.band.1, HEAT_SAFE) {
            return Err(format!("{room}: 쾌적 범위 {}–{}°C 가 안전 범위 {slo}–{shi}°C 밖입니다", c.band.0, c.band.1));
        }
        for (name, v) in [("활동", c.awake), ("비활동", c.idle)] {
            if !inb(v, c.band) {
                return Err(format!("{room}: {name} 목표 {v}°C 가 쾌적 범위 {}–{}°C 밖입니다", c.band.0, c.band.1));
            }
            if v.fract() != 0.0 {
                return Err(format!("{room}: 목표는 1°C 단위여야 합니다"));
            }
        }
        if let Some(sb) = c.sleep_band
            && (sb.0 >= sb.1 || !inb(sb.0, HEAT_SAFE) || !inb(sb.1, HEAT_SAFE))
        {
            return Err(format!("{room}: 수면 범위 {}–{}°C 가 안전 범위 {slo}–{shi}°C 밖입니다", sb.0, sb.1));
        }
        let sb = c.sleep_band.unwrap_or(c.band);
        if !inb(c.deep, (sb.0, sb.1 + DEEP_ABOVE_BAND_C)) || c.deep.fract() != 0.0 {
            return Err(format!("{room}: 수면 목표 {}°C 가 수면 범위 {}–{}°C(+{DEEP_ABOVE_BAND_C}°C) 밖입니다", c.deep, sb.0, sb.1));
        }
        for (name, v) in [("활동", c.awake), ("비활동", c.idle), ("수면", c.deep)] {
            if !inb(v, HEAT_TARGETS) {
                return Err(format!("{room}: {name} 목표 {v}°C 는 {}–{}°C 안이어야 합니다", HEAT_TARGETS.0, HEAT_TARGETS.1));
            }
        }
        if c.deep > c.awake {
            return Err(format!("{room}: 수면 목표는 활동 목표보다 높을 수 없습니다"));
        }
        Ok(())
    }

    /// Apply the comfort targets to the heating parameters.
    pub fn apply(&self, p: &mut HeatingParams) {
        for (id, c) in &self.comfort {
            if let Some(r) = p.rooms.get_mut(id) {
                r.awake = c.awake;
                r.idle = c.idle;
                r.deep = c.deep;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn comfort_validation() {
        let ok = RoomComfort { awake: 20.0, idle: 20.0, deep: 19.0, band: (19.0, 22.0), sleep_band: Some((17.0, 19.0)) };
        assert!(Settings::validate_comfort("r", &ok).is_ok());
        let mut b = ok.clone();
        b.band = (15.0, 22.0);
        assert!(Settings::validate_comfort("r", &b).is_err(), "band outside safe bounds");
        // a deep target 1 C above the sleep band is allowed (optimiser space), 2 C is not
        let mut b = ok.clone();
        b.awake = 21.0;
        b.deep = 20.0;
        assert!(Settings::validate_comfort("r", &b).is_ok());
        b.deep = 21.0;
        assert!(Settings::validate_comfort("r", &b).is_err());
        // targets stay within the clamp range even if the band is wider
        let mut b = ok.clone();
        b.band = (16.0, 22.0);
        b.idle = 17.0;
        assert!(Settings::validate_comfort("r", &b).is_err());
        let mut b = ok.clone();
        b.awake = 23.0;
        assert!(Settings::validate_comfort("r", &b).is_err(), "target outside band");
        let mut b = ok.clone();
        b.deep = 21.0;
        assert!(Settings::validate_comfort("r", &b).is_err(), "deep outside sleep band + 1");
        let mut b = ok;
        b.awake = 20.5;
        assert!(Settings::validate_comfort("r", &b).is_err(), "1 C steps");
    }
}
