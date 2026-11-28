# 스마트 난방 (ha-thermal)

The add-on reads `config.yaml` from its config folder (`/addon_configs/local_ha_thermal/` on the
host, `/config` inside the container, mounted read-only; runtime state lives in `/data`). Start from `examples/config.example.yaml` in the
repository. Optional files in the same folder, referenced from `service:`:

- `params.json` – tuned heating parameters (`ha-thermal optimize` output `best`)
- `models.json` – fitted room models (`ha-thermal fit` output)
- `cooling.json` – cooling study (`ha-thermal cooling` output)

Options: `dry_run` — 관찰 모드 / observe mode: recommendations are computed and logged, no device
is touched (default **on** for a new install) — `refit_enabled`, `log_level`.

Entities (MQTT discovery): `switch.smart_heating_enabled`, `sensor.<room>_heating_target`,
`switch.<room>_smart_heating`, `select.<room>_smart_cooling`, `sensor.<room>_cooling_target`,
`sensor.smart_heating_last_change`, `binary_sensor.smart_heating_safety_stop`.
In observe mode no MQTT entities are created, so an existing automation keeps its entity ids
(shadow entities published by earlier versions are removed when the add-on connects).

The panel is admin-only (`panel_admin: true`). It shows each person only as 집 / 외출 / 확인 중.
The Supervisor watchdog checks `GET /healthz`.
