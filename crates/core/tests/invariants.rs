//! Property tests (synthetic, no private data) of the command guard and the two policies.
//!
//! * `the_guard_never_allows_an_unsafe_command`: random commands, device states and contexts;
//!   whatever the guard allows respects the season lock, the switches, the safety stop, the
//!   hold, the quiet hours, the per-device budget (away exit: settle time), the bus spacing and
//!   the target dwell.
//! * `policies_never_act_within_a_manual_hold_or_quiet_hours`: random observation streams
//!   (presence, setpoint changes and switch-ons by a person or of unknown origin) drive the
//!   heating and cooling policies, the guard filters their intents and a simple device model
//!   applies them; no command reaches a device within the hold after a person's change, in the
//!   quiet hours, outside its season, within its budget or within 15 s of another on its bus.

use ha_thermal_core::config::PresenceMode;
use ha_thermal_core::cooling::{AirconObs, CoolRoomObs, CoolingObservation, CoolingParams, CoolingPolicy};
use ha_thermal_core::guard::{self, Command, CoolPermission, GuardCfg, GuardCtx, LiveDevice, Verdict};
use ha_thermal_core::policy::heating::{HeatingParams, HeatingPolicy, PolicyLayout, PolicyRoom};
use ha_thermal_core::policy::{HeaterObs, Intent, IntentKind, Observation, Origin, PersonObs, Presence, RoomObs};
use ha_thermal_core::safety::{self, AWAY_EXIT_SETTLE_S, BUS_SPACING_S, DEVICE_BUDGET_S, MIN_MANUAL_HOLD_S, MIN_TARGET_DWELL_S};
use ha_thermal_core::season::Mode;
use ha_thermal_core::time;
use proptest::prelude::*;

fn command() -> impl Strategy<Value = Command> {
    prop_oneof![
        (14..28i32).prop_map(|value| Command::HeaterSetTemp { value }),
        Just(Command::HeaterAwayOn),
        Just(Command::HeaterAwayOff),
        (20..32i32).prop_map(|value| Command::AirconSetTemp { value }),
        prop_oneof![Just("off"), Just("cool"), Just("dry"), Just("fan_only"), Just("heat")].prop_map(|m| Command::AirconHvacMode { mode: m.into() }),
        Just(Command::AirconPreset { preset: "windFree".into() }),
    ]
}

fn live() -> impl Strategy<Value = LiveDevice> {
    (
        any::<bool>(),
        prop_oneof![Just("heat"), Just("off"), Just("cool"), Just("dry")],
        any::<bool>(),
        proptest::option::of(8.0..30.0f64),
        proptest::option::of(15.0..30.0f64),
    )
        .prop_map(|(available, mode, away, sp, reading)| LiveDevice {
            available,
            mode: mode.into(),
            preset: Some(if away { "away" } else { "none" }.into()),
            sp: sp.map(f64::round),
            reading,
        })
}

fn context() -> impl Strategy<Value = GuardCtx> {
    let t0 = time::parse_kst("2026-01-15 00:00").unwrap_or_default();
    let ago = |max: i64| proptest::option::of(0..max);
    (
        (0..172_800i64, prop_oneof![Just(Mode::Heating), Just(Mode::Cooling), Just(Mode::Neutral)], any::<bool>(), any::<bool>(), any::<bool>()),
        (prop_oneof![Just(CoolPermission::Off), Just(CoolPermission::Assist), Just(CoolPermission::Auto)], ago(4000), ago(60), 0..14usize),
        (proptest::option::of(-3600..3600i64), any::<bool>(), any::<bool>(), ago(4000)),
    )
        .prop_map(move |((dt, season, kill, stop, enabled), (perm, dev, bus, hour), (hold, other, person, since))| {
            let now = t0 + dt;
            GuardCtx {
                now,
                season,
                kill_switch_on: kill,
                safety_stop: stop,
                room_enabled: enabled,
                cool_permission: perm,
                last_device_cmd: dev.map(|a| now - a),
                last_bus_cmd: bus.map(|a| now - a),
                cmds_last_hour: hour,
                hold_until: hold.map(|h| now + h),
                other_device_active: other,
                aircon_on_by_person: person,
                target_since: since.map(|a| now - a),
            }
        })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 4000, ..ProptestConfig::default() })]

    #[test]
    fn the_guard_never_allows_an_unsafe_command(cmd in command(), dev in live(), ctx in context()) {
        let v = guard::check(&GuardCfg::default(), &cmd, &dev, &ctx);
        if let Verdict::Wait { seconds } = v {
            prop_assert!(seconds > 0);
        }
        if v == Verdict::Allow {
            prop_assert!(ctx.kill_switch_on && !ctx.safety_stop && dev.available);
            prop_assert!(!safety::in_quiet_hours(ctx.now), "quiet hours");
            prop_assert!(ctx.hold_until.is_none_or(|h| h <= ctx.now), "hold");
            prop_assert_eq!(ctx.season, if cmd.is_heater() { Mode::Heating } else { Mode::Cooling }, "season lock");
            let gap = ctx.last_device_cmd.map(|t| ctx.now - t);
            match cmd {
                Command::HeaterAwayOff => prop_assert!(gap.is_none_or(|g| g >= AWAY_EXIT_SETTLE_S), "away settle"),
                _ => prop_assert!(gap.is_none_or(|g| g >= DEVICE_BUDGET_S), "device budget"),
            }
            prop_assert!(ctx.last_bus_cmd.is_none_or(|t| ctx.now - t >= BUS_SPACING_S), "bus spacing");
            if let Command::HeaterSetTemp { value } = cmd {
                prop_assert!(ctx.target_since.is_some_and(|t| ctx.now - t >= MIN_TARGET_DWELL_S), "dwell");
                prop_assert!(dev.sp.is_some_and(|sp| (value as f64 - sp).abs() == 1.0), "1 C steps");
            }
            if !cmd.is_heater() {
                prop_assert!(ctx.cool_permission != CoolPermission::Off);
            }
            if ctx.cool_permission == CoolPermission::Assist && matches!(&cmd, Command::AirconHvacMode { .. }) {
                prop_assert!(dev.mode != "off", "assist never powers on");
            }
        }
    }
}

/// One scripted event of a room in the policy property.
#[derive(Debug, Clone)]
enum Act {
    /// a person (wall pad) or an unknown origin sets the heater setpoint
    HeaterSetpoint { room: usize, sp: i32, known_person: bool },
    /// the heater is switched off / on (by a person when switched on)
    HeaterPower { room: usize, on: bool, known_person: bool },
    /// a person switches the aircon on/off or changes its setpoint
    Aircon { room: usize, on: bool, sp: i32 },
    /// presence of the only person
    Presence(Presence),
    /// room activity (lights)
    Activity { room: usize, on: bool },
}

fn act() -> impl Strategy<Value = (i64, Act)> {
    let room = 0..2usize;
    (
        0..(36 * 60i64),
        prop_oneof![
            (room.clone(), 17..25i32, any::<bool>()).prop_map(|(room, sp, known_person)| Act::HeaterSetpoint { room, sp, known_person }),
            (room.clone(), any::<bool>(), any::<bool>()).prop_map(|(room, on, known_person)| Act::HeaterPower { room, on, known_person }),
            (room.clone(), any::<bool>(), 22..28i32).prop_map(|(room, on, sp)| Act::Aircon { room, on, sp }),
            prop_oneof![Just(Presence::Home), Just(Presence::Away), Just(Presence::Unknown)].prop_map(Act::Presence),
            (room, any::<bool>()).prop_map(|(room, on)| Act::Activity { room, on }),
        ],
    )
}

#[derive(Debug, Clone, Copy)]
struct Heater {
    on: bool,
    away: bool,
    sp: i32,
    sp_before_away: i32,
}

#[derive(Debug, Clone, Copy)]
struct Aircon {
    on: bool,
    sp: i32,
    by_person: bool,
}

/// A sent command: (time, device index 0..2 heaters / 2..4 aircons, command).
type Sent = (i64, usize, Command);

struct World {
    heaters: [Heater; 2],
    aircons: [Aircon; 2],
    presence: Presence,
    activity: [bool; 2],
    heater_origin: [Option<Origin>; 2],
    aircon_origin: [Option<Origin>; 2],
    aircon_on_since: [Option<i64>; 2],
    /// our last set-temperature per heater: (time, value)
    last_set: [Option<(i64, i32)>; 2],
    /// person / unknown-origin changes per device: (time, device)
    manual: Vec<(i64, usize)>,
}

impl World {
    fn apply(&mut self, ts: i64, a: &Act) {
        let origin = |known: bool| if known { Origin::Human } else { Origin::Unknown };
        match *a {
            Act::HeaterSetpoint { room, sp, known_person } => {
                // without context the policy takes our own value within 120 s as our echo
                let looks_like_echo = !known_person && self.last_set[room].is_some_and(|(t, v)| v == sp && ts - t < 120);
                let h = &mut self.heaters[room];
                if h.on && !h.away && h.sp != sp && !looks_like_echo {
                    h.sp = sp;
                    self.heater_origin[room] = Some(origin(known_person));
                    self.manual.push((ts, room));
                }
            }
            Act::HeaterPower { room, on, known_person } => {
                let h = &mut self.heaters[room];
                if h.on != on {
                    h.on = on;
                    self.heater_origin[room] = Some(origin(known_person));
                    if on {
                        self.manual.push((ts, room));
                    }
                }
            }
            Act::Aircon { room, on, sp } => {
                let a = &mut self.aircons[room];
                let changed = a.on != on || (on && a.sp != sp);
                if changed {
                    let switched_on = on && !a.on;
                    *a = Aircon { on, sp, by_person: on && (a.by_person || switched_on) };
                    if switched_on {
                        self.aircon_on_since[room] = Some(ts);
                    }
                    self.aircon_origin[room] = Some(Origin::Human);
                    if on {
                        self.manual.push((ts, 2 + room));
                    }
                }
            }
            Act::Presence(p) => self.presence = p,
            Act::Activity { room, on } => self.activity[room] = on,
        }
    }

    fn heating_obs(&mut self, ts: i64, season: bool) -> Observation {
        let rooms = (0..2)
            .map(|r| {
                let h = self.heaters[r];
                RoomObs {
                    heater: Some(HeaterObs { heat: h.on, away: h.away, sp: if h.away { 10 } else { h.sp }, sp_raw: h.sp }),
                    reading: Some(19),
                    activity: ha_thermal_core::policy::ActivityObs { on_any: self.activity[r], on_human: self.activity[r], n_known: 1, ..Default::default() },
                    aircon_on: self.aircons[r].on,
                    sp_origin: self.heater_origin[r].take(),
                    enabled: true,
                }
            })
            .collect();
        let persons = vec![PersonObs { state: self.presence, trusted: self.presence != Presence::Unknown }];
        Observation { ts, t_out: if season { 0.0 } else { 30.0 }, wind_kmh: 5.0, heating_season: season, control_enabled: true, persons, rooms }
    }

    fn cooling_obs(&mut self, ts: i64, season: bool) -> CoolingObservation {
        let occupied = match self.presence {
            Presence::Home => Some(true),
            Presence::Away => Some(false),
            Presence::Unknown => None,
        };
        let rooms = (0..2)
            .map(|r| {
                let a = self.aircons[r];
                CoolRoomObs {
                    aircon: Some(AirconObs {
                        available: true,
                        hvac_mode: if a.on { "cool" } else { "off" }.into(),
                        sp: Some(a.sp as f64),
                        current: Some(27.0),
                        humidity: Some(60.0),
                        on_by_person: a.by_person,
                        change_origin: self.aircon_origin[r].take(),
                        on_since: self.aircon_on_since[r],
                        ..Default::default()
                    }),
                    permission: if r == 0 { CoolPermission::Assist } else { CoolPermission::Auto },
                    sleep_window: Some((23.0, 31.0)),
                    occupied,
                    sleeper_home: occupied,
                    ..Default::default()
                }
            })
            .collect();
        CoolingObservation {
            ts,
            t_out: 31.0,
            rh_out: 70.0,
            cooling_season: season,
            control_enabled: true,
            persons: vec![],
            rooms,
            arrival_eta: vec![None, None],
        }
    }
}

fn heater_cmd(i: &Intent) -> Command {
    match i.kind {
        IntentKind::SetTemp(value) => Command::HeaterSetTemp { value },
        IntentKind::AwayOn => Command::HeaterAwayOn,
        IntentKind::AwayOff => Command::HeaterAwayOff,
    }
}

/// The guard with a ledger, as the queue applies it (send on Allow, wait on Wait).
struct Bus {
    sent: Vec<Sent>,
    last_device: [Option<i64>; 4],
    last_bus: [Option<i64>; 2],
}

impl Bus {
    fn try_send(&mut self, now: i64, dev: usize, cmd: Command, live: &LiveDevice, mut ctx: GuardCtx) -> bool {
        let bus = usize::from(dev >= 2);
        ctx.last_device_cmd = self.last_device[dev];
        ctx.last_bus_cmd = self.last_bus[bus];
        let mut t = now;
        loop {
            ctx.now = t;
            match guard::check(&GuardCfg::default(), &cmd, live, &ctx) {
                Verdict::Allow => break,
                Verdict::Wait { seconds } if seconds <= 60 => t += seconds,
                _ => return false,
            }
        }
        self.last_device[dev] = Some(t);
        self.last_bus[bus] = Some(t);
        self.sent.push((t, dev, cmd));
        true
    }
}

fn run_day(start: i64, season_heating: bool, script: &[(i64, Act)]) -> (Vec<Sent>, Vec<(i64, usize)>) {
    let layout = PolicyLayout {
        rooms: (0..2)
            .map(|r| PolicyRoom {
                id: format!("r{r}"),
                occupants: vec![0],
                trust: vec![0],
                presence: PresenceMode::Occupants,
                has_pc: false,
                shared: r == 0,
                sleeper: (r == 1).then_some(0),
            })
            .collect(),
        persons: vec!["p".into()],
        house_empty_persons: vec![0],
    };
    let mut heating = HeatingPolicy::new(HeatingParams::generic(&[("r0".into(), false), ("r1".into(), true)]), layout);
    let mut cooling = CoolingPolicy::new(CoolingParams { off_after_empty_min: 30.0, ..CoolingParams::default() }, 2);
    let mut w = World {
        heaters: [Heater { on: true, away: false, sp: 22, sp_before_away: 22 }; 2],
        aircons: [Aircon { on: false, sp: 24, by_person: false }; 2],
        presence: Presence::Home,
        activity: [false; 2],
        heater_origin: [None; 2],
        aircon_origin: [None; 2],
        aircon_on_since: [None; 2],
        last_set: [None; 2],
        manual: vec![],
    };
    let mut bus = Bus { sent: vec![], last_device: [None; 4], last_bus: [None; 2] };
    let mut script = script.to_vec();
    script.sort_by_key(|x| x.0);
    let mut next = script.iter().peekable();
    let (season, mode) = if season_heating { (Mode::Heating, true) } else { (Mode::Cooling, false) };
    // like the service, the policies evaluate again 2 s after a command (they see its echo
    // before a person can change the device again)
    let evaluations = (0..(36 * 60)).flat_map(|m| [(m, start + m * 60, false), (m, start + m * 60 + 2, true)]);
    let mut sent_before = 0;
    for (m, ts, echo_check) in evaluations {
        if echo_check && bus.sent.len() == sent_before {
            continue;
        }
        sent_before = bus.sent.len();
        while let Some((_, a)) = next.next_if(|x| x.0 <= m) {
            w.apply(ts, a);
        }
        let base = GuardCtx { now: ts, season, kill_switch_on: true, room_enabled: true, cool_permission: CoolPermission::Auto, ..Default::default() };
        let (_, intents) = heating.step(&w.heating_obs(ts, mode));
        for it in intents {
            let r = it.room;
            let h = w.heaters[r];
            let live = LiveDevice {
                available: true,
                mode: if h.on { "heat" } else { "off" }.into(),
                preset: Some(if h.away { "away" } else { "none" }.into()),
                sp: Some(if h.away { 10.0 } else { h.sp as f64 }),
                reading: Some(19.0),
            };
            let hold = heating.st.rooms.get(r).map(|s| s.hold_until).filter(|h| *h > ts);
            let ctx = GuardCtx { hold_until: hold, target_since: it.target_since, other_device_active: w.aircons[r].on, ..base.clone() };
            let cmd = heater_cmd(&it);
            if bus.try_send(ts + it.sec, r, cmd.clone(), &live, ctx) {
                let h = &mut w.heaters[r];
                match cmd {
                    Command::HeaterSetTemp { value } => {
                        h.sp = value;
                        w.last_set[r] = Some((ts, value));
                    }
                    Command::HeaterAwayOn => (h.away, h.sp_before_away) = (true, h.sp),
                    Command::HeaterAwayOff => (h.away, h.sp) = (false, h.sp_before_away),
                    _ => {}
                }
                w.heater_origin[r] = Some(Origin::Ours);
            }
        }
        let (_, intents) = cooling.step(&w.cooling_obs(ts, !mode));
        for ci in intents {
            let r = ci.room;
            let a = w.aircons[r];
            let live = LiveDevice {
                available: true,
                mode: if a.on { "cool" } else { "off" }.into(),
                sp: Some(a.sp as f64),
                reading: Some(27.0),
                ..Default::default()
            };
            let hold = cooling.st.rooms.get(r).and_then(|s| s.hold_until).filter(|h| *h > ts);
            let perm = if r == 0 { CoolPermission::Assist } else { CoolPermission::Auto };
            let ctx = GuardCtx { hold_until: hold, cool_permission: perm, aircon_on_by_person: a.by_person, ..base.clone() };
            if bus.try_send(ts, 2 + r, ci.cmd.clone(), &live, ctx) {
                let a = &mut w.aircons[r];
                match &ci.cmd {
                    Command::AirconSetTemp { value } => a.sp = *value,
                    Command::AirconHvacMode { mode } => a.on = mode != "off",
                    _ => {}
                }
                w.aircon_origin[r] = Some(Origin::Ours);
            }
        }
    }
    (bus.sent, w.manual)
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 64, ..ProptestConfig::default() })]

    #[test]
    fn policies_never_act_within_a_manual_hold_or_quiet_hours(
        start_h in 0..24i64,
        heating_season in any::<bool>(),
        script in proptest::collection::vec(act(), 0..60),
    ) {
        let day = if heating_season { "2026-01-15 00:00" } else { "2026-07-15 00:00" };
        let start = time::parse_kst(day).unwrap_or_default() + start_h * 3600;
        let (sent, manual) = run_day(start, heating_season, &script);
        for &(t, dev, ref cmd) in &sent {
            prop_assert!(!safety::in_quiet_hours(t), "command in quiet hours: {cmd:?}");
            prop_assert_eq!(cmd.is_heater(), heating_season, "season lock");
            prop_assert_eq!(cmd.is_heater(), dev < 2);
            for &(tm, dm) in &manual {
                prop_assert!(!(dm == dev && t > tm && t - tm < MIN_MANUAL_HOLD_S), "{cmd:?} at +{} s after a person's change", t - tm);
            }
        }
        for dev in 0..4 {
            let times: Vec<(i64, &Command)> = sent.iter().filter(|s| s.1 == dev).map(|s| (s.0, &s.2)).collect();
            for w in times.windows(2) {
                let need = if *w[1].1 == Command::HeaterAwayOff { AWAY_EXIT_SETTLE_S } else { DEVICE_BUDGET_S };
                prop_assert!(w[1].0 - w[0].0 >= need, "device {dev}: {:?} {} s after the previous command", w[1].1, w[1].0 - w[0].0);
            }
        }
        for bus in [true, false] {
            let times: Vec<i64> = sent.iter().filter(|s| s.2.is_heater() == bus).map(|s| s.0).collect();
            for w in times.windows(2) {
                prop_assert!(w[1] - w[0] >= BUS_SPACING_S, "bus spacing");
            }
        }
    }
}

/// The model is live: without any person's change both policies do command devices, so the
/// property above is not vacuous.
#[test]
fn the_model_produces_commands() {
    let winter = time::parse_kst("2026-01-15 18:00").unwrap_or_default();
    let (sent, _) = run_day(winter, true, &[]);
    assert!(sent.iter().any(|s| matches!(s.2, Command::HeaterSetTemp { .. })), "heating steps toward the targets");
    let summer = time::parse_kst("2026-07-15 18:00").unwrap_or_default();
    let (sent, _) = run_day(summer, false, &[(0, Act::Aircon { room: 0, on: true, sp: 24 })]);
    assert!(sent.iter().any(|s| !s.2.is_heater()), "assist adjusts a unit a person switched on");
}
