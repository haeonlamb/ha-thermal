// Types mirroring the service API (docs/api.md and the live service).

export type Mode = "heating" | "cooling" | "neutral";
export type PresenceState = "home" | "away" | "unknown";
export type Occupancy = "unknown" | "away" | "absent" | "asleep" | "active" | "idle";
export type Stage = "awake" | "early" | "deep" | "prewake";
export type CoolMode = "off" | "assist" | "auto";

/** Presence is shared as home / away / unknown only (no trust, source or timing). */
export interface Person {
  id: string;
  name: string;
  state: PresenceState;
}

/** Observe mode: this room's target against the legacy YAML controller's. */
export interface Compare {
  yaml_target: number | null;
  /** this service's target (null while the room is in away mode) */
  ours: number | null;
  /** wall-pad or whole-house away: not compared */
  away: boolean;
  /** minutes compared since the service started (at most one per minute, away skipped) */
  samples: number;
  /** share of compared minutes that agreed (±0.5 °C); null before the first */
  agree_pct: number | null;
}

export interface PlanPoint {
  ts: number;
  target: number | null;
  setpoint: number | null;
  label: string;
}

export interface Heater {
  available: boolean;
  mode: string | null;
  preset: string | null;
}

export interface Aircon {
  available: boolean;
  mode: string | null;
  setpoint: number | null;
  current: number | null;
  target: number | null;
  status?: string | null;
  reason?: string | null;
}

export interface RoomState {
  id: string;
  name: string;
  heating_enabled: boolean;
  cool_mode: CoolMode | null;
  reading: number | null;
  fine: number | null;
  humidity: number | null;
  setpoint: number | null;
  target: number | null;
  heater: Heater | null;
  aircon: Aircon | null;
  occupancy: Occupancy | null;
  stage: Stage | null;
  status: string | null;
  status_text: string | null;
  reason: string | null;
  hold_until: number | null;
  bed_est: string | null;
  wake_est: string | null;
  next_change: { ts: number; to: number | null; setpoint?: number | null; why: string } | null;
  plan: PlanPoint[] | null;
  compare: Compare | null;
}

export interface AppState {
  version: string;
  dry_run: boolean;
  now: number;
  mode: Mode;
  kill_switch: boolean;
  safety_stop: { since: number; reason: string } | null;
  connection?: { ha: boolean; mqtt: boolean } | null;
  outdoor: { t: number | null; wind_kmh: number | null; rh: number | null } | null;
  persons: Person[];
  rooms: RoomState[];
  last_change: { ts: number; text: string } | null;
  queue: { pending: number; sent_last_hour?: number | null; last_bus_ts?: number | null } | null;
  refit: { last: number | null; next: number | null; running: boolean } | null;
}

export interface Band {
  from: number;
  to: number;
  kind: string;
}

export interface CommandMark {
  ts: number;
  label: string;
  ok: boolean | null;
  dry_run?: boolean;
}

export type Series = (number | null)[];

export interface Timeline {
  room: string;
  from: number;
  to: number;
  now: number;
  step_s: number;
  t: number[];
  reading: Series;
  fine: Series;
  setpoint: Series;
  target: Series;
  outdoor: Series;
  bands: Band[];
  commands: CommandMark[];
  forecast: { t: number[]; reading: Series; setpoint: Series; target: Series } | null;
}

export interface Dist {
  est: string | null;
  n: number;
  learned: boolean;
  values: number[];
}

export interface DayTypes {
  weekday: Dist | null;
  weekend: Dist | null;
}

export interface SleepLearn {
  room: string;
  name: string;
  person: string | null;
  onset: DayTypes;
  wake: DayTypes;
  events: { ts: number; kind: string; value: number }[];
}

export interface ArrivalDist {
  median: number;
  p20: number;
  p80: number;
  n: number;
  values: number[];
}

export interface Learning {
  sleep: SleepLearn[];
  arrival: { person: string; name: string; weekday: ArrivalDist | null; weekend: ArrivalDist | null }[];
}

export interface Validation {
  rmse_1h: number | null;
  rmse_6h: number | null;
  persistence_1h: number | null;
  persistence_6h: number | null;
  fold?: string | null;
  channel?: string | null;
}

export interface RefitEntry {
  ts: number;
  accepted: boolean;
  rmse_old: number | null;
  rmse_new: number | null;
  note?: string | null;
}

export interface ModelRoom {
  room: string;
  name: string;
  kind: string;
  params: Record<string, number>;
  derived: {
    tau_fast_h?: number | null;
    tau_slow_h?: number | null;
    heatup_c_per_h?: number | null;
    equilibrium_0c?: number | null;
  };
  validation: Validation | null;
  history: RefitEntry[];
}

export interface ParetoPoint {
  label: string;
  cost_month: number;
  discomfort: number;
  noticeable: number;
  knee?: boolean;
  mode?: string;
  on_frontier?: boolean;
  dcost_month?: number;
}

export interface MonthSaving {
  kwh_saved: number | null;
  won_saved: number | null;
  ci: [number, number] | null;
  kwh_ci?: [number, number] | null;
  baseline_kwh?: number | null;
  baseline_bill?: number | null;
}

export interface CoolingRoom {
  room: string;
  name: string;
  pulldown_c_per_h: number | null;
  gain: { ua_out?: number | null; solar?: number | null; r2?: number | null } | null;
  kwh_per_c_hour: number | null;
  validation:
    | { rmse_c?: number | null; r2?: number | null; n?: number | null; persistence_rmse_c?: number | null }
    | null;
  on_hours?: number | null;
  setpoint_median?: number | null;
  has_wind_free?: boolean | null;
  muted?: boolean | null;
}

export interface CoolingModel {
  fitted: number | null;
  rooms: CoolingRoom[];
  energy_model: {
    r2?: number | null;
    holdout_r2?: number | null;
    note?: string | null;
    closed_loop_validation?: { months: { month: string; actual_kwh: number; sim_kwh: number }[] } | null;
  } | null;
  tariff: { name?: string; month_kwh_baseline?: number | null; marginal_krw_per_kwh?: number[] | null } | null;
  pareto: {
    house: ParetoPoint[];
    rooms: Record<string, ParetoPoint[]>;
    knee: { label: string; cost_month: number } | null;
    chosen?: { label: string; cost_month: number; rule?: string | null } | null;
    baseline?: { label: string; cost_month: number; discomfort: number } | null;
  } | null;
  /** month keys ("jul", "aug") hold savings; other keys (mode, per_mode) are metadata */
  summary: Record<string, unknown> | null;
  limits?: string[] | null;
  period?: { from: string; to: string; hours?: number | null } | null;
  mc_runs?: number | null;
}

export interface Simulation {
  history_events: number | null;
  cold_snap_events: number | null;
  severe_cold_events?: number | null;
  mc_p95_per_week: number | null;
  mc_mean?: number | null;
  cmds_per_day: number | null;
  guard_rejects?: number | null;
  note?: string | null;
}

export interface Model {
  heating: {
    rule: string | null;
    last_refit: number | null;
    next_refit: number | null;
    running: boolean;
    rooms: ModelRoom[];
    policy: {
      summary: string | null;
      params_version?: string | null;
      versions: { id: string; ts: number; note: string; current: boolean }[];
    } | null;
    simulation: Simulation | null;
    refit_log?: { ts: number; text: string; ok?: boolean | null }[] | null;
  };
  cooling: CoolingModel | null;
}

export interface Tradeoff {
  dcost_month: number | null;
  comfort: number | null;
  noticeable: number | null;
  /** label of the simulated variant ("보조: 잘 때 1° 높게 · 습하면 제습") */
  variant?: string | null;
  /** the same without the mode prefix (newer cooling studies) */
  detail?: string | null;
}

export interface TariffSettings {
  values: Record<string, unknown>;
  labels?: Record<string, string> | null;
  presets?: Record<string, Record<string, unknown>> | null;
  voltage?: string | null;
  note?: string | null;
  source?: string | null;
}

export interface HeatRoomSettings {
  room: string;
  name: string;
  enabled: boolean;
  sleep_room?: boolean;
  awake: number;
  idle: number;
  deep: number;
  band: [number, number];
  sleep_band: [number, number] | null;
}

export interface CoolRoomSettings {
  room: string;
  name: string;
  mode: CoolMode;
  tradeoff: Partial<Record<CoolMode, Tradeoff | null>> | null;
}

export interface Settings {
  safe_bounds: { heating: [number, number]; cooling: [number, number] };
  heating: { rooms: HeatRoomSettings[] };
  cooling: {
    rooms: CoolRoomSettings[];
    sleep_offset_early: number;
    sleep_offset_deep: number;
    precool: boolean;
    off_after_empty_min: number;
  };
  tariff: TariffSettings | null;
}

export interface LogEntry {
  ts: number;
  kind: string;
  room: string | null;
  text: string;
  ok?: boolean | null;
}
