//! Site configuration: rooms, people, entity ids, sensors, documented assumptions and the
//! synthetic-household description used by the simulator.
//!
//! Nothing household-specific lives in the code. A site is described by one YAML (or JSON)
//! file; `examples/config.example.yaml` shows the shape with generic names. The same file
//! drives the analysis CLI and the add-on service (which adds a `service:` section).

#![warn(missing_docs)]

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// How a room decides whether "its people" are present.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PresenceMode {
    /// present = any occupant is home
    #[default]
    Occupants,
    /// presence is not used (the room runs on its clock/sleep window only)
    Always,
    /// treated as never present (room keeps its idle target)
    Never,
}

/// What kind of device an activity entity is (guessed from the entity id when not given).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    /// A light: on means someone is (probably) in the room.
    #[default]
    Light,
    /// A computer power sensor; also used by the hybrid sleep detection (a running PC vetoes "asleep").
    Pc,
    /// A TV / media power sensor.
    Tv,
    /// Anything else that is on while the room is used.
    Other,
}

/// An entity whose `on` state means someone awake is using the room.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "ActivityRepr")]
pub struct ActivityCfg {
    /// Entity id whose `on` state means activity.
    pub entity: String,
    /// Device kind (see [`ActivityKind`]).
    pub kind: ActivityKind,
    /// counts as a wake signal for the sleep learner (default true)
    pub wake: bool,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ActivityRepr {
    Id(String),
    Full {
        entity: String,
        #[serde(default)]
        kind: Option<ActivityKind>,
        #[serde(default)]
        wake: Option<bool>,
    },
}

fn guess_kind(e: &str) -> ActivityKind {
    if e.ends_with("_pc") || e.contains("_pc_") {
        ActivityKind::Pc
    } else if e.ends_with("_tv") || e.contains("_tv_") {
        ActivityKind::Tv
    } else if e.starts_with("light.") {
        ActivityKind::Light
    } else {
        ActivityKind::Other
    }
}

impl From<ActivityRepr> for ActivityCfg {
    fn from(r: ActivityRepr) -> Self {
        match r {
            ActivityRepr::Id(e) => ActivityCfg { kind: guess_kind(&e), entity: e, wake: true },
            ActivityRepr::Full { entity, kind, wake } => ActivityCfg { kind: kind.unwrap_or_else(|| guess_kind(&entity)), entity, wake: wake.unwrap_or(true) },
        }
    }
}

impl ActivityCfg {
    /// Activity entity from a bare id (kind guessed, counts as a wake signal).
    pub fn new(e: &str) -> Self {
        ActivityRepr::Id(e.to_string()).into()
    }
}

/// One room: its entities, who uses and sleeps in it, and how presence is judged.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomCfg {
    /// Room id (slug), unique; used in entity ids such as `sensor.<id>_heating_target`.
    pub id: String,
    /// display name (any language)
    #[serde(alias = "name")]
    pub name_ko: String,
    /// heating-controller room index on the RS485 bus (informational)
    #[serde(default)]
    pub bus_index: u8,
    /// climate entity of the floor-heating thermostat
    pub heater: String,
    /// 0.1 C room sensor (e.g. aircon intake); optional
    #[serde(default)]
    pub fine_sensor: Option<String>,
    /// additional reference sensor (e.g. an air-quality monitor); optional
    #[serde(default)]
    pub aux_sensor: Option<String>,
    /// climate entity of the room's aircon (cooling); optional
    #[serde(default)]
    pub aircon: Option<String>,
    /// Indoor relative humidity sensor (%), used by the cooling comfort model; optional.
    #[serde(default)]
    pub humidity_sensor: Option<String>,
    /// long-term statistic ids used by the cooling analysis
    #[serde(default)]
    pub cooling_request_stat: Option<String>,
    /// Long-term statistic id of the indoor unit's evaporator inlet temperature (°C); optional.
    #[serde(default)]
    pub eva_in_stat: Option<String>,
    /// optional switch/select that turns on a low-draught ("wind-free") mode
    #[serde(default)]
    pub wind_free_entity: Option<String>,
    /// person ids whose presence makes the room "present"
    #[serde(default)]
    pub occupants: Vec<String>,
    /// person ids whose presence must be KNOWN for this room to act (default: occupants)
    #[serde(default)]
    pub trust_persons: Option<Vec<String>>,
    /// How presence is derived for this room (see [`PresenceMode`]).
    #[serde(default)]
    pub presence: PresenceMode,
    /// activity entities (on = in use)
    #[serde(default)]
    pub activity: Vec<ActivityCfg>,
    /// person who sleeps in this room (None = not a sleeping room)
    #[serde(default)]
    pub sleeper: Option<String>,
    /// common room used by everybody (arrival comfort is evaluated here for everyone)
    #[serde(default)]
    pub shared: bool,
    /// heated floor area (m^2) for the energy proxy. ASSUMPTION.
    #[serde(default = "default_area")]
    pub floor_area_m2: f64,
    /// minute-of-day windows [from, to] in which `on` transitions of this room's activity are
    /// known automations (only used when reconstructing history from a snapshot without context
    /// information; the live service uses `context.parent_id` instead)
    #[serde(default)]
    pub history_automation_windows: Vec<(i64, i64)>,
}

fn default_area() -> f64 {
    10.0
}

impl RoomCfg {
    /// Persons whose presence must be known for the room to act (`trust_persons` or the occupants).
    pub fn trust(&self) -> Vec<String> {
        self.trust_persons.clone().unwrap_or_else(|| self.occupants.clone())
    }
    /// Whether one of the room's activity entities is a PC.
    pub fn has_pc(&self) -> bool {
        self.activity.iter().any(|a| a.kind == ActivityKind::Pc)
    }
}

/// The signals that tell whether a person is home, in priority order (force > SSID > GPS zone > router).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PresenceSources {
    /// phone-reported Wi-Fi SSID sensor (strongest signal)
    #[serde(default)]
    pub ssid_sensor: Option<String>,
    /// SSIDs that mean "home"
    #[serde(default)]
    pub home_ssids: Vec<String>,
    /// GPS device_tracker (zone state)
    #[serde(default)]
    pub gps_tracker: Option<String>,
    /// router / AP based device_tracker (e.g. an Omada client)
    #[serde(default)]
    pub router_tracker: Option<String>,
    /// input_boolean that forces "home"
    #[serde(default)]
    pub force_switch: Option<String>,
}

/// One household member and their presence signals.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersonCfg {
    /// Person id (slug), referenced by rooms (`occupants`, `sleeper`, `trust_persons`).
    pub id: String,
    /// Display name.
    #[serde(alias = "name")]
    pub name_ko: String,
    /// person.* entity (history fallback)
    #[serde(default)]
    pub person_entity: String,
    /// existing presence binary_sensor (history; optional live fallback)
    #[serde(default)]
    pub presence_entity: String,
    /// Live presence signals evaluated by the service (see [`PresenceSources`]).
    #[serde(default)]
    pub sources: PresenceSources,
    /// takes part in the whole-house-empty decision (default true)
    #[serde(default = "yes")]
    pub counts_for_house_empty: bool,
}

fn yes() -> bool {
    true
}

/// A period excluded from behaviour statistics (tests, maintenance).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Window {
    /// Start, KST "YYYY-MM-DD HH:MM".
    pub start: String,
    /// End, KST "YYYY-MM-DD HH:MM" (exclusive).
    pub end: String,
    /// Why the period is excluded (documentation only).
    pub reason: String,
}

/// Physical / economic assumptions of the energy proxy (documented, not measured).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Assumptions {
    /// Mean heat output of an open ondol loop per m^2 of floor (W/m^2).
    pub loop_w_per_m2: f64,
    /// Boiler seasonal efficiency.
    pub boiler_eff: f64,
    /// City gas heating value (kWh per m^3).
    pub gas_kwh_per_m3: f64,
    /// Gas price (KRW per m^3) for an indicative cost.
    pub gas_krw_per_m3: f64,
    /// Offset added to the heater-thermostat reading to approximate occupied-zone air temperature.
    pub thermostat_to_air_offset: f64,
}

impl Default for Assumptions {
    fn default() -> Self {
        Assumptions { loop_w_per_m2: 100.0, boiler_eff: 0.87, gas_kwh_per_m3: 11.0, gas_krw_per_m3: 1100.0, thermostat_to_air_offset: 0.5 }
    }
}

/// Synthetic household: who leaves when, who sleeps where. Only used by the simulator.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HouseholdSpec {
    /// people who travel together (each group draws its own day)
    #[serde(default)]
    pub groups: Vec<TravelGroup>,
    /// people never home in the synthetic household (e.g. living elsewhere)
    #[serde(default)]
    pub always_away: Vec<String>,
    /// shared-room activity windows (decimal hours) when anyone is home
    #[serde(default)]
    pub shared_activity: Vec<(f64, f64)>,
    /// Who sleeps where and when (see [`SleeperSpec`]).
    #[serde(default)]
    pub sleepers: Vec<SleeperSpec>,
}

/// People who leave and return together on a simulated day.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TravelGroup {
    /// Person ids in the group.
    pub members: Vec<String>,
    /// probability of being out on a weekday / weekend day (1.0 = always, no draw)
    pub p_out_weekday: f64,
    /// Probability of being out on a weekend day (0 = never, no random draw).
    pub p_out_weekend: f64,
    /// departure / arrival (mean, sd) decimal hours
    pub depart: (f64, f64),
    /// Return time (mean, sd) in decimal hours.
    pub arrive: (f64, f64),
    /// probability of an early return and its time
    #[serde(default)]
    pub p_early_return: f64,
    /// Early return time (mean, sd) in decimal hours.
    #[serde(default)]
    pub early_return: (f64, f64),
    /// per-member jitter (h, sd) around the group's times (None = none)
    #[serde(default)]
    pub member_jitter_h: Option<f64>,
    /// on days at home: probability of a short errand, its start and duration (h)
    #[serde(default)]
    pub p_errand: f64,
    /// Errand start (mean, sd) in decimal hours.
    #[serde(default)]
    pub errand_start: (f64, f64),
    /// Errand duration (mean, sd) in hours (at least 1 h).
    #[serde(default)]
    pub errand_duration: (f64, f64),
}

/// Sleep timing distributions (hours of local day, values after midnight > 24).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SleeperSpec {
    /// Room id the person sleeps in.
    pub room: String,
    /// Person id of the sleeper.
    pub person: String,
    /// Bedtime on weekday nights (mean, sd), decimal hours (> 24 = after midnight).
    pub bed_wd: (f64, f64),
    /// Bedtime on weekend nights (mean, sd), decimal hours (> 24 = after midnight).
    pub bed_we: (f64, f64),
    /// Wake time on weekday mornings (mean, sd), decimal hours.
    pub wake_wd: (f64, f64),
    /// Wake time on weekend mornings (mean, sd), decimal hours.
    pub wake_we: (f64, f64),
    /// probability that the wake is visible as room activity (light on) in the morning
    pub p_wake_visible: f64,
    /// automations that switch room activity on (decimal hours > 24 = next morning, minutes)
    #[serde(default)]
    pub wake_automations: Vec<(f64, usize)>,
    /// The wake automations only run on weekdays.
    #[serde(default)]
    pub automations_weekdays_only: bool,
}

/// The site configuration shared by the CLI, the simulator and the service.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// Recorder snapshot (SQLite) used by the CLI, opened read-only.
    #[serde(default = "d_db")]
    pub db_path: PathBuf,
    /// Working data folder of the CLI (extracted cache, optional inputs).
    #[serde(default = "d_data")]
    pub data_dir: PathBuf,
    /// Output folder of the CLI (fits, simulations, tuned parameters).
    #[serde(default = "d_out")]
    pub out_dir: PathBuf,
    /// Folder for the generated report and figures.
    #[serde(default = "d_report")]
    pub report_dir: PathBuf,
    /// Open-Meteo ERA5 archive JSON (optional; outdoor fallback chain otherwise).
    #[serde(default = "d_om")]
    pub openmeteo_path: PathBuf,
    /// Comfort profile (optional; PMV defaults otherwise).
    #[serde(default = "d_comfort")]
    pub comfort_profile_path: PathBuf,
    /// Optional behavioural schedules file (informational).
    #[serde(default = "d_sched")]
    pub schedules_path: PathBuf,
    /// Passive RS485 status logs (optional).
    #[serde(default = "d_sniff")]
    pub sniff_dir: PathBuf,
    /// Coarse coordinates for solar geometry (city level is enough).
    #[serde(default = "d_lat")]
    pub lat: f64,
    /// Longitude (degrees east), city level.
    #[serde(default = "d_lon")]
    pub lon: f64,
    /// Weather entity providing outdoor temperature, wind and humidity attributes.
    #[serde(default = "d_weather")]
    pub weather_entity: String,
    /// live outdoor temperature sensor (optional; weather entity attribute otherwise)
    #[serde(default)]
    pub outdoor_temperature_sensor: Option<String>,
    /// Aircon outdoor-unit air temperature sensor (biased; only used to fill outdoor gaps).
    #[serde(default)]
    pub outdoor_unit_sensor: String,
    /// Statistic id of the outdoor-unit air temperature (cooling analysis).
    #[serde(default)]
    pub outdoor_unit_stat: String,
    /// Statistic id of the outdoor-unit energy meter (Wh, cumulative sum).
    #[serde(default)]
    pub aircon_energy_stat: String,
    /// Heater presets before this KST time are not trusted (away = setpoint <= 10 only).
    #[serde(default)]
    pub heater_preset_reliable_after: Option<String>,
    /// Rooms, in the order used by the simulator and the UI.
    pub rooms: Vec<RoomCfg>,
    /// Household members.
    pub persons: Vec<PersonCfg>,
    /// Periods where setpoints were changed for testing/maintenance.
    #[serde(default)]
    pub maintenance: Vec<Window>,
    /// Resolution of the extracted table (seconds).
    #[serde(default = "d_grid")]
    pub grid_s: i64,
    /// Step of the thermal model / Kalman filter (seconds).
    #[serde(default = "d_mdt")]
    pub model_dt_s: i64,
    /// Energy-proxy assumptions (see [`Assumptions`]).
    #[serde(default)]
    pub assumptions: Assumptions,
    /// Seed of every random draw (runs are deterministic).
    #[serde(default = "d_seed")]
    pub seed: u64,
    /// Synthetic household for the simulator (see [`HouseholdSpec`]).
    #[serde(default)]
    pub household: HouseholdSpec,
    /// cooling analysis / tariff inputs (parsed by `cooling`; opaque here)
    #[serde(default)]
    pub cooling: serde_json::Value,
}

fn d_db() -> PathBuf {
    PathBuf::from("data/snapshot.db")
}
fn d_data() -> PathBuf {
    PathBuf::from("data")
}
fn d_out() -> PathBuf {
    PathBuf::from("out")
}
fn d_report() -> PathBuf {
    PathBuf::from("report")
}
fn d_om() -> PathBuf {
    PathBuf::from("data/external/openmeteo_archive.json")
}
fn d_comfort() -> PathBuf {
    PathBuf::from("data/comfort_profile.json")
}
fn d_sched() -> PathBuf {
    PathBuf::from("data/schedules.json")
}
fn d_sniff() -> PathBuf {
    PathBuf::from("data/sniff")
}
fn d_lat() -> f64 {
    37.5
}
fn d_lon() -> f64 {
    127.0
}
fn d_weather() -> String {
    "weather.home".into()
}
fn d_grid() -> i64 {
    60
}
fn d_mdt() -> i64 {
    300
}
fn d_seed() -> u64 {
    20_261_127
}

impl Default for Config {
    /// A small generic two-person, three-room flat (the same as `examples/config.example.yaml`).
    fn default() -> Self {
        let s = include_str!("../../../examples/config.example.yaml");
        Config::from_yaml_str(s).expect("bundled example config parses")
    }
}

#[derive(Deserialize)]
struct Site {
    lat: f64,
    lon: f64,
}

impl Config {
    /// Parse a YAML/JSON config; accepts a bare site or the service file with a `site:` key.
    pub fn from_yaml_str(s: &str) -> anyhow::Result<Config> {
        // the service file wraps the site under `site:`; accept both shapes
        let v: serde_json::Value = serde_norway::from_str(s)?;
        let v = v.get("site").cloned().unwrap_or(v);
        Ok(serde_json::from_value(v)?)
    }

    /// Load a YAML/JSON config. Relative paths inside are resolved against the file's folder.
    pub fn load(path: Option<&Path>) -> anyhow::Result<Config> {
        let mut cfg = match path {
            Some(p) => {
                let s = std::fs::read_to_string(p).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?;
                let mut c = Config::from_yaml_str(&s)?;
                if let Some(base) = p.parent() {
                    c.resolve_relative(base);
                }
                c
            }
            None => Config::default(),
        };
        let site = cfg.data_dir.join("site.json");
        if let Ok(s) = std::fs::read_to_string(&site)
            && let Ok(v) = serde_json::from_str::<Site>(&s)
        {
            cfg.lat = v.lat;
            cfg.lon = v.lon;
        }
        Ok(cfg)
    }

    /// Resolve relative paths against `base` (the config file's folder).
    pub fn resolve_relative(&mut self, base: &Path) {
        for p in [
            &mut self.db_path,
            &mut self.data_dir,
            &mut self.out_dir,
            &mut self.report_dir,
            &mut self.openmeteo_path,
            &mut self.comfort_profile_path,
            &mut self.schedules_path,
            &mut self.sniff_dir,
        ] {
            if p.is_relative() {
                *p = base.join(&*p);
            }
        }
    }

    /// Folder of the extracted 1-min CSV cache.
    pub fn cache_dir(&self) -> PathBuf {
        self.data_dir.join("cache")
    }

    /// Index of a room id in `rooms`.
    pub fn room_index(&self, id: &str) -> Option<usize> {
        self.rooms.iter().position(|r| r.id == id)
    }

    /// Index of a person id in `persons`.
    pub fn person_index(&self, id: &str) -> Option<usize> {
        self.persons.iter().position(|p| p.id == id)
    }

    /// Create the CLI output folders.
    pub fn ensure_dirs(&self) -> anyhow::Result<()> {
        for d in [self.cache_dir(), self.out_dir.clone(), self.report_dir.clone(), self.report_dir.join("figs")] {
            std::fs::create_dir_all(d)?;
        }
        Ok(())
    }

    /// Maintenance windows as unix-second ranges `[start, end)`.
    pub fn maintenance_ranges(&self) -> Vec<(i64, i64)> {
        self.maintenance.iter().filter_map(|w| Some((crate::time::parse_kst(&w.start)?, crate::time::parse_kst(&w.end)?))).collect()
    }

    /// Basic consistency checks (unknown person ids, duplicate rooms).
    pub fn validate(&self) -> anyhow::Result<()> {
        let mut seen = std::collections::HashSet::new();
        for r in &self.rooms {
            anyhow::ensure!(seen.insert(&r.id), "duplicate room id {}", r.id);
            for p in r.occupants.iter().chain(r.trust().iter()).chain(r.sleeper.iter()) {
                anyhow::ensure!(self.person_index(p).is_some(), "room {}: unknown person {p}", r.id);
            }
        }
        Ok(())
    }
}
