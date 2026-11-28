#!/usr/bin/env python3
"""Point a Lovelace dashboard from the legacy smart-heating YAML helpers to the add-on entities.

  input_boolean.smart_heating_enabled                 -> switch.smart_heating_enabled
  as_timestamp(states('input_datetime.<r>_heating_hold_until'), 0)
                                                      -> as_timestamp(state_attr('sensor.<r>_heating_target','hold_until'), 0)
  input_datetime.<r>_heating_hold_until (entity refs) -> sensor.<r>_heating_target
  input_text.smart_heating_last_change                -> sensor.smart_heating_last_change

Usage (reads a token file, never prints it):
  python3 migrate_dashboard.py --url ws://HOST:8123/api/websocket --token-file TOKEN \
      --dashboard <url_path> [--write]
Without --write it only prints the replacements and saves a backup next to the script.
Requires: aiohttp.
"""
import argparse, asyncio, json, re, sys
import aiohttp

RULES = [
    (re.compile(r"as_timestamp\(states\('input_datetime\.([a-z0-9_]+)_heating_hold_until'\),\s*0\)"),
     r"as_timestamp(state_attr('sensor.\1_heating_target','hold_until'), 0)"),
    (re.compile(r"input_datetime\.([a-z0-9_]+)_heating_hold_until"), r"sensor.\1_heating_target"),
    (re.compile(r"input_boolean\.smart_heating_enabled"), "switch.smart_heating_enabled"),
    (re.compile(r"input_text\.smart_heating_last_change"), "sensor.smart_heating_last_change"),
]


def migrate(text):
    counts = []
    for rx, rep in RULES:
        text, n = rx.subn(rep, text)
        counts.append((rx.pattern, n))
    return text, counts


async def main(a):
    token = open(a.token_file).read().strip()
    async with aiohttp.ClientSession() as s:
        async with s.ws_connect(a.url, max_msg_size=0) as ws:
            await ws.receive_json()
            await ws.send_json({"type": "auth", "access_token": token})
            if (await ws.receive_json()).get("type") != "auth_ok":
                sys.exit("auth failed")
            await ws.send_json({"id": 1, "type": "lovelace/config", "url_path": a.dashboard})
            r = await ws.receive_json()
            if not r.get("success"):
                sys.exit(f"cannot read dashboard: {r.get('error')}")
            cfg = r["result"]
            backup = f"{a.dashboard}.backup.json"
            json.dump(cfg, open(backup, "w"), ensure_ascii=False, indent=1)
            new_text, counts = migrate(json.dumps(cfg, ensure_ascii=False))
            for pat, n in counts:
                print(f"{n:4d} x {pat}")
            print(f"backup: {backup}")
            if not a.write:
                print("dry run: nothing written (pass --write)")
                return
            await ws.send_json({"id": 2, "type": "lovelace/config/save", "url_path": a.dashboard, "config": json.loads(new_text)})
            r = await ws.receive_json()
            print("saved" if r.get("success") else f"save failed: {r.get('error')}")


if __name__ == "__main__":
    p = argparse.ArgumentParser()
    p.add_argument("--url", required=True)
    p.add_argument("--token-file", required=True)
    p.add_argument("--dashboard", required=True)
    p.add_argument("--write", action="store_true")
    asyncio.run(main(p.parse_args()))
