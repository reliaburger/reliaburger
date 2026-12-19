#!/usr/bin/env python3
"""Switch the hardware lab's smart plugs over the LAN (EIGHTREE ET32, Tuya).

    power.py <plug> on|off|cycle|state|watts   [--config plugs.json]

<plug> is a name lab.toml gives a machine's power_plug or cable_plug, such
as wyse-1 or switch-2. plugs.json (never committed: it holds each plug's
local key, and .gitignore covers it) maps those names to plugs:

    {"wyse-1": {"id": "...", "ip": "192.168.1.50", "key": "...", "version": 3.4}}

Control is local only (Tuya's LAN protocol on TCP 6668); the cloud is used
once, by `python -m tinytuya wizard`, to read the keys. Re-pairing a plug in
the app changes its key.

Data points are the usual ones for Tuya energy plugs: 1 the relay, 18 mA,
19 deciwatts, 20 decivolts. A real plug confirms them on first use.
"""

import argparse
import json
import os
import sys
import time

DP_SWITCH, DP_MILLIAMPS, DP_DECIWATTS, DP_DECIVOLTS = "1", "18", "19", "20"
CYCLE_OFF_SECS = 10


class PlugError(Exception):
    pass


def load(config, plug):
    try:
        with open(config) as f:
            plugs = json.load(f)
    except OSError as e:
        raise PlugError(f"can't read {config}: {e.strerror}")
    if plug not in plugs:
        raise PlugError(f"{plug} has no plug in {config} (have: {', '.join(sorted(plugs)) or 'none'})")
    p = plugs[plug]
    missing = [k for k in ("id", "ip", "key") if not p.get(k)]
    if missing:
        raise PlugError(f"{plug} in {config} lacks {', '.join(missing)}")
    return p


def device(p):
    import tinytuya  # imported here so --help works without it

    d = tinytuya.OutletDevice(p["id"], p["ip"], p["key"], version=float(p.get("version", 3.4)),
                              connection_timeout=5, connection_retry_limit=2)
    return d


def dps(d):
    r = d.status()
    if not isinstance(r, dict) or "dps" not in r:
        raise PlugError(f"plug didn't answer: {r.get('Error', r) if isinstance(r, dict) else r}")
    return r["dps"]


def run(plug, action, config, sleep=time.sleep):
    p = load(config, plug)
    d = device(p)
    if action == "on":
        d.turn_on()
    elif action == "off":
        d.turn_off()
    elif action == "cycle":
        d.turn_off()
        sleep(CYCLE_OFF_SECS)
        d.turn_on()
    s = dps(d)
    on = "on" if s.get(DP_SWITCH) else "off"
    if action == "watts":
        if DP_DECIWATTS not in s:
            raise PlugError(f"{plug}: the plug reports no power reading (data points: {sorted(s)})")
        return f"{plug} {on} {s[DP_DECIWATTS] / 10:.1f} W {s.get(DP_DECIVOLTS, 0) / 10:.1f} V {s.get(DP_MILLIAMPS, 0)} mA"
    want = {"on": True, "off": False, "cycle": True}.get(action)
    if want is not None and bool(s.get(DP_SWITCH)) != want:
        raise PlugError(f"{plug}: asked for {action}, but the plug says {on}")
    return f"{plug} {on}"


def main(argv=None):
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("plug")
    a.add_argument("action", choices=["on", "off", "cycle", "state", "watts"])
    a.add_argument("--config", default=os.path.join(os.path.dirname(os.path.abspath(__file__)), "plugs.json"))
    args = a.parse_args(argv)
    try:
        print(run(args.plug, args.action, args.config))
    except PlugError as e:
        print(f"power.py: {e}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
