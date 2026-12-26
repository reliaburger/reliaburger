#!/usr/bin/env python3
"""Read and check the hardware lab's lab.toml, for run-lab.sh (#2656).

    labconf.py shell LAB_TOML    shell assignments run-lab.sh evals
    labconf.py check LAB_TOML    what the file says, and which steps it
                                 automates and which ask a person

lab.toml names the lab's machines, its router and the smart plugs. It is
the one file that knows the lab's addresses, so it's never committed;
lab.example.toml beside run-lab.sh shows every key. The plugs' Tuya ids,
addresses and local keys live in another file it points at (plugs.json,
also never committed), which power.py reads.

A config that's missing, partial or wrong stops the run before any step
touches a machine: every error is listed, then labconf.py exits 2.
"""

import ipaddress
import json
import re
import shlex
import sys
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:  # Python before 3.11
    tomllib = None

NAME = re.compile(r"^[a-z0-9]([a-z0-9-]*[a-z0-9])?$")
MAC = re.compile(r"^[0-9a-f]{2}(:[0-9a-f]{2}){5}$")
INTERFACE = re.compile(r"^[A-Za-z][A-Za-z0-9._-]*$")

LAB_KEYS = {"name", "network", "interface", "ssh_key", "failover_address"}
ROUTER_KEYS = {"address", "mac_pf", "channel_port"}
PLUG_KEYS = {"keys"}
MACHINE_KEYS = {"name", "mac", "address", "power_plug", "cable_plug", "cable_down", "cable_up"}
TOP_KEYS = {"lab", "router", "plugs", "machine"}
# The steps use the first three machines in fixed roles (run-lab.sh's
# header), and a council needs three.
MIN_MACHINES = 3


class ConfigError(Exception):
    """Every problem found in one lab.toml, one per line."""


def _unknown(table, allowed, where, errors):
    for key in sorted(set(table) - allowed):
        errors.append(f"{where}: unknown key {key!r}")


def _text(table, key, where, errors, required=True):
    value = table.get(key)
    if value is None:
        if required:
            errors.append(f"{where}: {key} is missing")
        return None
    if not isinstance(value, str) or not value.strip():
        errors.append(f"{where}: {key} must be a non-empty string")
        return None
    return value


def _address(value, network, where, key, errors):
    try:
        address = ipaddress.ip_address(value)
    except ValueError:
        errors.append(f"{where}: {key} {value!r} is not an IP address")
        return None
    if network is not None and address not in network:
        errors.append(f"{where}: {key} {value} is outside the lab network {network}")
    return address


def load(path):
    """The checked config as a dict, or ConfigError listing every problem."""
    if tomllib is None:
        raise ConfigError("labconf.py needs Python 3.11 or later (tomllib)")
    path = Path(path)
    try:
        raw = tomllib.loads(path.read_text())
    except FileNotFoundError:
        raise ConfigError(f"{path} doesn't exist: copy lab.example.toml to it and fill it in")
    except tomllib.TOMLDecodeError as error:
        raise ConfigError(f"{path} is not valid TOML: {error}")

    errors = []
    _unknown(raw, TOP_KEYS, path.name, errors)
    lab = raw.get("lab", {})
    router = raw.get("router", {})
    plugs = raw.get("plugs", {})
    machines = raw.get("machine", [])
    for table, name in ((lab, "[lab]"), (router, "[router]"), (plugs, "[plugs]")):
        if not isinstance(table, dict):
            errors.append(f"{name} must be a table")
    if not isinstance(machines, list):
        errors.append("[[machine]] must be an array of tables")
        machines = []
    if errors:
        raise ConfigError("\n".join(errors))
    if "lab" not in raw:
        errors.append("[lab] is missing")
    if "router" not in raw:
        errors.append("[router] is missing")
    _unknown(lab, LAB_KEYS, "[lab]", errors)
    _unknown(router, ROUTER_KEYS, "[router]", errors)
    _unknown(plugs, PLUG_KEYS, "[plugs]", errors)

    name = _text(lab, "name", "[lab]", errors)
    if name is not None and not NAME.match(name):
        errors.append(f"[lab]: name {name!r} must be lower-case letters, digits and dashes")
    network = None
    network_text = _text(lab, "network", "[lab]", errors)
    if network_text is not None:
        try:
            network = ipaddress.ip_network(network_text)
        except ValueError:
            errors.append(f"[lab]: network {network_text!r} is not a network like 10.77.0.0/24")
    interface = _text(lab, "interface", "[lab]", errors)
    if interface is not None and not INTERFACE.match(interface):
        errors.append(f"[lab]: interface {interface!r} is not an interface name like en9")
    ssh_key = _text(lab, "ssh_key", "[lab]", errors)
    failover = _text(lab, "failover_address", "[lab]", errors, required=False)
    if failover is not None:
        _address(failover, network, "[lab]", "failover_address", errors)

    router_address = _text(router, "address", "[router]", errors)
    if router_address is not None:
        _address(router_address, network, "[router]", "address", errors)
    mac_pf = router.get("mac_pf", False)
    if not isinstance(mac_pf, bool):
        errors.append("[router]: mac_pf must be true or false")
    channel_port = router.get("channel_port", 8000)
    if not isinstance(channel_port, int) or isinstance(channel_port, bool) or not 0 < channel_port < 65536:
        errors.append("[router]: channel_port must be a port number")

    keys = _text(plugs, "keys", "[plugs]", errors, required=False)
    keys_path = None
    if keys is not None:
        keys_path = Path(keys).expanduser()
        if not keys_path.is_absolute():
            keys_path = path.resolve().parent / keys_path

    if len(machines) < MIN_MACHINES:
        errors.append(f"[[machine]]: {len(machines)} named, the lab needs at least {MIN_MACHINES}")
    seen = {"name": {}, "mac": {}, "address": {}}
    taken = {str(a) for a in (router_address, failover) if a}
    checked = []
    plug_names = []
    for index, machine in enumerate(machines, 1):
        where = f"[[machine]] {index}"
        if not isinstance(machine, dict):
            errors.append(f"{where}: must be a table")
            continue
        _unknown(machine, MACHINE_KEYS, where, errors)
        m_name = _text(machine, "name", where, errors)
        if m_name is not None:
            where = f"[[machine]] {m_name}"
            if not NAME.match(m_name):
                errors.append(f"{where}: name must be lower-case letters, digits and dashes")
        mac = _text(machine, "mac", where, errors)
        if mac is not None and not MAC.match(mac):
            errors.append(f"{where}: mac {mac!r} must be six lower-case hex pairs with colons")
        address = _text(machine, "address", where, errors)
        if address is not None:
            _address(address, network, where, "address", errors)
            if address in taken:
                errors.append(f"{where}: address {address} is the router's or the failover address")
        for key, value in (("name", m_name), ("mac", mac), ("address", address)):
            if value is None:
                continue
            if value in seen[key]:
                errors.append(f"{where}: {key} {value} is also machine {seen[key][value]}'s")
            else:
                seen[key][value] = index
        power_plug = _text(machine, "power_plug", where, errors, required=False)
        cable_plug = _text(machine, "cable_plug", where, errors, required=False)
        cable_down = _text(machine, "cable_down", where, errors, required=False)
        cable_up = _text(machine, "cable_up", where, errors, required=False)
        if cable_plug and (cable_down or cable_up):
            errors.append(f"{where}: give cable_plug or cable_down and cable_up, not both")
        if bool(cable_down) != bool(cable_up):
            errors.append(f"{where}: cable_down and cable_up come as a pair")
        for plug in (power_plug, cable_plug):
            if plug:
                plug_names.append((where, plug))
        checked.append({"name": m_name or "", "mac": mac or "", "address": address or "",
                        "power_plug": power_plug or "", "cable_plug": cable_plug or "",
                        "cable_down": cable_down or "", "cable_up": cable_up or ""})

    if plug_names and keys_path is None:
        errors.append("[plugs]: keys is missing, and a machine names a plug")
    elif plug_names:
        errors.extend(_check_plug_keys(keys_path, plug_names))

    if errors:
        raise ConfigError("\n".join(errors))
    return {
        "name": name, "network": str(network), "interface": interface,
        "ssh_key": str(Path(ssh_key).expanduser()), "failover_address": failover or "",
        "router": router_address, "mac_pf": mac_pf, "channel_port": channel_port,
        "plug_keys": str(keys_path) if keys_path else "", "machines": checked,
    }


def _check_plug_keys(keys_path, plug_names):
    """Problems with the plug keys file; its keys are never printed."""
    try:
        plugs = json.loads(keys_path.read_text())
    except FileNotFoundError:
        return [f"[plugs]: {keys_path} doesn't exist (python -m tinytuya wizard writes the keys)"]
    except ValueError as error:
        return [f"[plugs]: {keys_path} is not valid JSON: {error}"]
    if not isinstance(plugs, dict):
        return [f"[plugs]: {keys_path} must map plug names to plugs"]
    errors = []
    for where, plug in plug_names:
        entry = plugs.get(plug)
        if not isinstance(entry, dict):
            errors.append(f"{where}: plug {plug!r} is not in {keys_path.name}")
            continue
        missing = [k for k in ("id", "ip", "key") if not entry.get(k)]
        if missing:
            errors.append(f"{where}: plug {plug!r} in {keys_path.name} lacks {', '.join(missing)}")
    return errors


def shell(config):
    """Bash 3.2 assignments for run-lab.sh: scalars, then one array per
    machine field, in the machines' order."""
    q = shlex.quote
    lines = [
        f"LAB_NAME={q(config['name'])}",
        f"LAB_NETWORK={q(config['network'])}",
        f"LAB_INTERFACE={q(config['interface'])}",
        f"LAB_SSH_KEY={q(config['ssh_key'])}",
        f"LAB_FAILOVER_ADDRESS={q(config['failover_address'])}",
        f"LAB_ROUTER={q(config['router'])}",
        f"LAB_MAC_PF={1 if config['mac_pf'] else 0}",
        f"LAB_CHANNEL_PORT={config['channel_port']}",
        f"LAB_PLUG_KEYS={q(config['plug_keys'])}",
    ]
    for array, key in (("NAMES", "name"), ("MACS", "mac"), ("IPS", "address"),
                       ("POWER_PLUGS", "power_plug"), ("CABLE_PLUGS", "cable_plug"),
                       ("CABLE_DOWN", "cable_down"), ("CABLE_UP", "cable_up")):
        values = " ".join(q(m[key]) for m in config["machines"])
        lines.append(f"{array}=({values})")
    return "\n".join(lines) + "\n"


def summary(config):
    """What the lab automates and what still asks a person."""
    out = [f"lab {config['name']}: {len(config['machines'])} machines on {config['network']} "
           f"via {config['interface']}, router {config['router']}"]
    for m in config["machines"]:
        power = f"plug {m['power_plug']}" if m["power_plug"] else "asks a person"
        if m["cable_plug"]:
            cable = f"plug {m['cable_plug']}"
        elif m["cable_down"]:
            cable = "router link-down commands"
        else:
            cable = "asks a person"
        out.append(f"  {m['name']} {m['address']} {m['mac']}: power {power}; cable {cable}")
    out.append("  network cut: " + ("pfctl on this Mac" if config["mac_pf"] else "asks a person"))
    out.append("  failover check (#2109): " + (config["failover_address"] or "skipped, no failover_address"))
    return "\n".join(out) + "\n"


def main(argv):
    if len(argv) != 2 or argv[0] not in ("shell", "check"):
        print(__doc__, file=sys.stderr)
        return 2
    try:
        config = load(argv[1])
    except ConfigError as error:
        for line in str(error).splitlines():
            print(f"labconf.py: {line}", file=sys.stderr)
        return 2
    sys.stdout.write(shell(config) if argv[0] == "shell" else summary(config))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
