# Deploy

The image is built by CI and never on the Home Assistant host. Household-specific files (site
config, fitted models, tuned parameters, cooling study) are not in this repository. They live in
a private bundle that is copied to the add-on's config folder.

Notation: `HA$` = a shell on the Home Assistant host (Terminal & SSH add-on), `MAC$` = the
workstation that holds this repository and the private bundle, `<ha-host>` = your SSH target
for the Home Assistant host.

## 0. Prerequisites

- Mosquitto add-on running (the add-on requests `mqtt:need`).
- The private bundle (`ha-thermal-private/addon_config/`) contains:
  - `config.yaml`: the site and `service:` section;
  - `params.json`: tuned heating parameters;
  - `models.json`: fitted room models;
  - `fit_summary.json`: validation numbers for the Model view;
  - `cooling.json`: the cooling study;
  - `comfort_profile.json`.

## 1. Publish the repository and the image

```sh
MAC$ cd ha-thermal
MAC$ gh repo create haeonlamb/ha-thermal --public --source . --description "Smart floor heating and cooling for Home Assistant (simulation-validated policy, one paced command queue)"
MAC$ git add -A && git commit -S -m "ha-thermal 0.2.0: add-on service, shared core policy, cooling, ingress UI"
MAC$ git push -u origin main
MAC$ git tag -s v0.2.0 -m "ha-thermal 0.2.0" && git push origin v0.2.0
```

1. CI (`.github/workflows/ci.yml`, actions pinned to commit SHAs) runs these checks on every push
   and pull request:
   - the version is the same, and not empty, in `addon/config.yaml`, `Cargo.toml` and
     `web/package.json`;
   - fmt, clippy `-D warnings` (Rust 1.99 from `rust-toolchain.toml`);
   - cargo-deny: advisories, bans, licenses, sources;
   - all tests, including the mock Home Assistant replay;
   - `deno task check` (fmt, lint, a11y lint, strict type-check, contrast check, build).
2. CI then builds the image on a native arm64 runner and smoke-tests `--version` inside it:
   - a push to `main` publishes `ghcr.io/haeonlamb/ha-thermal:sha-<commit>` and `:edge`;
   - the tag `v0.2.0` publishes `:0.2.0` and `:latest`. The tag must equal the manifest version,
     and CI fails if `:0.2.0` already exists in GHCR, so a released image is never replaced.
3. Make the GHCR package public so the Supervisor can pull it without credentials: GitHub → Packages →
   `ha-thermal` → Package settings → Change visibility → Public.

## 2. Install the local add-on

```sh
MAC$ SSH="ssh <ha-host>"
MAC$ $SSH 'mkdir -p /local_apps/ha_thermal/translations'
MAC$ scp addon/config.yaml addon/DOCS.md addon/icon.png addon/logo.png <ha-host>:/local_apps/ha_thermal/
MAC$ scp addon/translations/*.yaml <ha-host>:/local_apps/ha_thermal/translations/
HA$ ha store reload
HA$ ha apps install local_ha_thermal       # older CLI: ha addons install local_ha_thermal
```

The first start creates `/addon_configs/local_ha_thermal/`, which the add-on mounts read-only
(its own state lives in `/data`). Copy the private bundle into it:

```sh
MAC$ scp ha-thermal-private/addon_config/* <ha-host>:/addon_configs/local_ha_thermal/
```

## 3. Observe mode next to the YAML package (a few hours)

The add-on option `dry_run` (관찰 모드, observe mode) is **on** by default. In observe mode the
add-on:

- computes and logs its recommendations, but never calls a service;
- creates no MQTT entities, so the YAML package's `sensor.<room>_heating_target` keep their ids;
- compares its targets with the YAML package's every minute (`compare_entity` in `config.yaml`);
- imports the YAML package's helpers once: preference scores, manual holds and last-command times
  (`migrate_yaml_helpers`).

```sh
HA$ ha apps start local_ha_thermal
HA$ ha apps logs local_ha_thermal | tail -50
```

Open the **스마트 난방** panel (admin only):

- Each room card shows "기존 자동화 추천 N° · 일치율 P% (최근 n시간)". The rate counts at most
  one comparison per minute and leaves out minutes in away mode ("기존 자동화도 외출 유지").
- 로그 lists every decision and every `[관찰 모드] … 보낼 예정` command with its reason.
- Differences in the YAML's favour are expected only where this add-on is stricter: quiet hours
  also apply to whole-house away, and presence trust depends on signal freshness and agreement.

## 4. Cut-over

Do the steps in this order, so the two controllers never run at the same time.

1. **Back up and remove the YAML package.**

   ```sh
   HA$ mkdir -p /config/backup/smart_heating_retired
   HA$ cp /config/packages/smart_heating.yaml /config/backup/smart_heating_retired/
   HA$ rm /config/packages/smart_heating.yaml
   HA$ ha core check && ha core restart
   ```

2. **Free the entity ids.** The template sensors leave orphaned registry entries (status
   "unavailable"/"restored") that would push the MQTT entities to `_2` ids. Remove the orphaned
   entries through the WebSocket API (Settings → Entities works too):
   - `sensor.<room>_heating_target` for every room id in `config.yaml`;
   - optionally the package's other template entities (`sensor.*_sleep_onset_estimate`,
     `sensor.*_wake_estimate`, `binary_sensor.smart_heating_*`).

   ```json
   {"type": "config/entity_registry/remove", "entity_id": "sensor.<room>_heating_target"}
   ```

   The private bundle's `DEPLOY.private.md` lists the exact ids and commands for this home.

3. **Go live.** Set the add-on option `dry_run: false` and restart the add-on. Then check that MQTT
   discovery created exactly these entities:
   - `switch.smart_heating_enabled`;
   - `sensor.<room>_heating_target`, `switch.<room>_smart_heating`;
   - `select.<room>_smart_cooling` and `sensor.<room>_cooling_target` (rooms with an aircon);
   - `sensor.smart_heating_last_change`, `binary_sensor.smart_heating_safety_stop`.

   The kill switch keeps its observe-mode state (on). Check it in the panel.

4. **Dashboard.** Point the dashboard to the new entities:
   - `input_boolean.smart_heating_enabled` becomes `switch.smart_heating_enabled`;
   - the hold time becomes the `hold_until` attribute of the target sensor;
   - `input_text.smart_heating_last_change` becomes `sensor.smart_heating_last_change`.

   ```sh
   MAC$ python3 tools/migrate_dashboard.py --url ws://<ha>:8123/api/websocket --token-file <token> --dashboard <dashboard url_path>          # preview + backup
   MAC$ python3 tools/migrate_dashboard.py --url ws://<ha>:8123/api/websocket --token-file <token> --dashboard <dashboard url_path> --write  # apply
   ```

5. **Watch the first evening.** The log shows every command with its reason. The bus pacing
   (≥ 15 s, ≤ 1 command per room per 30 min, none from 01:30 to 05:00) is enforced by the queue, so
   no bursts are possible.

## 5. Rollback

- **Immediate:** turn the kill switch off (panel or `switch.smart_heating_enabled`) or turn
  observe mode back on (`dry_run: true`). No further commands are sent.
- **Back to YAML:** stop the add-on, restore
  `/config/backup/smart_heating_retired/smart_heating.yaml` to
  `/config/packages/`, and restart Core. The add-on's MQTT entities become unavailable. Remove
  them with an empty retained payload or from the MQTT device page.
- **Model or parameter rollback:** in the panel, 모델 → 버전 → 되돌리기, or `POST api/rollback`.

## 6. Updating

Bump the version in `addon/config.yaml`, `Cargo.toml` (`[workspace.package]`) and
`web/package.json` (CI fails if they differ), push, tag `vX.Y.Z` and wait for CI. On the host,
copy the new `config.yaml` to `/local_apps/ha_thermal/`, run `ha store reload`, then update the
add-on from the UI. The image tag equals the manifest version; CI refuses to overwrite a version
that already exists. Untagged `main` builds (`:edge`) are for testing only.

The Supervisor watchdog polls `GET /healthz` and restarts the add-on if the controller loop stalls.

## Notes

- **Monthly self-refit**: the 1st of every month at 02:00 KST, on 2 low-priority threads. On a HA
  Green it takes roughly 30–90 minutes. It can be switched off with the add-on option
  `refit_enabled`.
- **Data**: `/data` holds policy state, settings, model and parameter versions, the timeline and
  the decision log (all JSON, written atomically).
- **Logbook**: there are no notifications. Changes appear in the Home Assistant logbook through
  `sensor.smart_heating_last_change`.
