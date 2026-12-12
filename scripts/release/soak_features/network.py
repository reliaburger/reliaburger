"""The soak's network feature (the soak coverage plan's chunk B, #2646).

sustained/features/network.toml runs three kinds of probe, each logging one
line every 5 s, and network.sh reads their lines at every heavy check into
the snapshot (network-APP.log). This module judges them:

- Namespace isolation and allow_from: soak-net-allowed, listed in
  soak-net-target's allow_from, must reach the target from every node, and
  soak-net-denied, in the same namespace but unlisted, must be refused by the
  connect hook (EPERM) and never connect, faults included.
- Egress allowlists: soak-egress must reach the port its allowlist names, be
  refused the port it doesn't and an outside address, and still resolve names.
- Workload mTLS: soak-mtls-a and soak-mtls-b must complete mutual TLS with
  their SPIFFE identities, refuse a peer with no certificate or the wrong
  identity, and keep working as their certificates renew.

A working path may fail for at most OUTAGE_LIMIT seconds outside fault
windows. A refused path that connects even once fails at once, whatever the
window. Every line names its probe's run (a random id per start) and
sequence number, so overlapping reads count each line once and a missed
line is noticed. On probation for 0.4.0 (maintainer decision, 5 December
2026): a failure is recorded and keeps the rows at Beta, without failing the
run.
"""
import re
from pathlib import Path

import sustained_check

PROBATION = True

# The longest a working path may fail outside fault windows, in seconds.
OUTAGE_LIMIT = 60
# The soak's nodes: the allowed caller must get through from each.
NODES = 3
# Runs and windows older than this are forgotten. A read never reaches back
# more than an hour (network.sh), so nothing older can still arrive.
KEEP_SECONDS = 2 * 3600

NET_LINE = re.compile(r"SOAKNET (\S+) (\d+) (\d+) (\S+) (\S+)\s*$")
EGRESS_LINE = re.compile(
    r"SOAKEGRESS (\S+) (\d+) (\d+) (\S+) listed=(\S+) port=(\S+) outside=(\S+) dns=(\S+)\s*$")
MTLS_LINE = re.compile(r"SOAKMTLS (\S+) (\S+) (\d+) (\d+) (.*?)\s*$")
# A probe verdict that means a connection was made.
CONNECTED = ("ok", "http")


def parse(snapshot):
    """Every probe line in SNAPSHOT, by probe, as dicts with run, seq and ts.
    A probe whose file is missing (a settle check reads none) is absent."""
    lines = {}
    for probe, name in (("allowed", "soak-net-allowed"), ("denied", "soak-net-denied")):
        text = sustained_check.read(snapshot, f"network-{name}.log")
        if text is not None:
            lines[probe] = [dict(run=m[1], seq=int(m[2]), ts=int(m[3]), address=m[4], verdict=m[5])
                            for m in map(NET_LINE.search, text.splitlines()) if m]
    text = sustained_check.read(snapshot, "network-soak-egress.log")
    if text is not None:
        lines["egress"] = [dict(run=m[1], seq=int(m[2]), ts=int(m[3]), address=m[4], listed=m[5], port=m[6],
                                outside=m[7], dns=m[8])
                           for m in map(EGRESS_LINE.search, text.splitlines()) if m]
    for name in ("soak-mtls-a", "soak-mtls-b"):
        text = sustained_check.read(snapshot, f"network-{name}.log")
        if text is None:
            continue
        for match in map(MTLS_LINE.search, text.splitlines()):
            if not match:
                continue
            fields = dict(item.split("=", 1) for item in match[5].split() if "=" in item)
            lines.setdefault("mtls", []).append(dict(fields, name=match[1], run=f"{match[1]}/{match[2]}",
                                                     seq=int(match[3]), ts=int(match[4])))
    return lines


def healthy(probe, line):
    """Did the working path work on this line?"""
    if probe == "allowed":
        return line["verdict"] == "ok"
    if probe == "egress":
        return line["listed"] == "ok" and line["dns"] == "ok"
    return line.get("ok") == "ok"


def escapes(probe, line):
    """What a refused path reached on this line, as short descriptions."""
    if probe == "denied":
        return [f"soak-net-target ({line['verdict']})"] if line["verdict"] in CONNECTED else []
    if probe == "egress":
        return [f"{what} ({line[what]})" for what in ("port", "outside") if line[what] in CONNECTED]
    if probe == "mtls":
        found = []
        if line.get("anon") == "ok":
            found.append("a peer with no certificate was admitted")
        if line.get("wrong") == "ok":
            found.append("a peer with the wrong identity was admitted")
        return found
    return []


def count_refusals(counts, probe, line):
    """Count the refusals that prove a refused path was really tried: the
    connect hook's EPERM, or the peer's own refusal for mTLS."""
    if probe == "denied" and line["verdict"] == "eperm":
        counts["denied_refused"] = counts.get("denied_refused", 0) + 1
    if probe == "egress":
        for what in ("port", "outside"):
            if line[what] == "eperm":
                counts[f"egress_{what}_refused"] = counts.get(f"egress_{what}_refused", 0) + 1
    if probe == "mtls":
        anon = line.get("anon", "")
        if anon.startswith("tls-") or anon in ("closed", "reset"):
            counts["mtls_anon_refused"] = counts.get("mtls_anon_refused", 0) + 1
        if line.get("wrong") == "forbidden":
            counts["mtls_wrong_refused"] = counts.get("mtls_wrong_refused", 0) + 1


def uncovered(windows, start, end):
    """The longest stretch of [START, END] outside every window."""
    longest, cursor = 0, start
    for low, high in sorted((low, float("inf") if high is None else high) for low, high in windows):
        if high < cursor:
            continue
        if low > end:
            break
        longest = max(longest, min(low, end) - cursor)
        cursor = max(cursor, high)
        if cursor >= end:
            return longest
    return max(longest, end - cursor)


def track_windows(state, evidence_state, now, fault_window):
    """Keep the fault windows as intervals. The checker sees a window only at
    its checks, so one starts at the last check before it was seen open and
    ends when the harness closed it (window_closed_at). A window opened and
    closed between two checks shows only as a newer window_closed_at."""
    windows = state.setdefault("windows", [])
    last = state.get("last_check")
    if last is None:
        # Everything before the first check is the setup.
        windows.append([0, now])
        last = now
    closed_at = evidence_state.get("window_closed_at")
    if fault_window:
        if not windows or windows[-1][1] is not None:
            windows.append([last, None])
    elif windows and windows[-1][1] is None:
        windows[-1][1] = closed_at if closed_at is not None and closed_at >= windows[-1][0] else now
    elif closed_at is not None and closed_at != state.get("closed_at") and closed_at > last:
        windows.append([last, closed_at])
    if closed_at is not None:
        state["closed_at"] = closed_at
    state["last_check"] = now
    state["windows"] = [window for window in windows if window[1] is None or window[1] >= now - KEEP_SECONDS]


def outage_findings(state, probe, run, start, end, ongoing):
    """Judge one failure streak of a working path, from START to END."""
    outside = uncovered(state["windows"], start, end)
    longest = state.setdefault("longest", {})
    longest[probe] = max(longest.get(probe, 0), outside)
    if outside <= OUTAGE_LIMIT or run.get("flagged") == start:
        return []
    run["flagged"] = start
    what = {"allowed": "soak-net-allowed could not reach soak-net-target",
            "egress": "soak-egress could not reach its listed port or resolve a name",
            "mtls": "mutual TLS to the peer failed"}[probe]
    return [sustained_check.finding(f"network-{probe}", "fail",
                                    f"{what} for {outside} s outside fault windows "
                                    f"({'still failing' if ongoing else 'until'} {end}; run {run['id']})",
                                    run.get("address"))]


def follow(state, probe, lines):
    """Take PROBE's new lines (each run's lines past the last one seen)."""
    runs = state.setdefault("runs", {})
    counts = state.setdefault("counts", {})
    found = []
    for line in sorted(lines, key=lambda line: (line["run"], line["seq"])):
        key = f"{probe}:{line['run']}"
        run = runs.setdefault(key, dict(id=line["run"], seq=0, streak=None))
        if line["seq"] <= run["seq"]:
            continue
        if run["seq"] and line["seq"] > run["seq"] + 1:
            counts[f"{probe}_missed"] = counts.get(f"{probe}_missed", 0) + line["seq"] - run["seq"] - 1
        run.update(seq=line["seq"], ts=line["ts"])
        if line.get("address", "-") != "-":
            run["address"] = line["address"]
        counts[f"{probe}_lines"] = counts.get(f"{probe}_lines", 0) + 1
        reached = escapes(probe, line)
        if reached:
            counts[f"{probe}_escapes"] = counts.get(f"{probe}_escapes", 0) + len(reached)
            found.append(sustained_check.finding(
                f"network-{probe}", "fail",
                f"{'; '.join(reached)} at {line['ts']} (run {line['run']}, line {line['seq']})",
                run.get("address")))
        count_refusals(counts, probe, line)
        if probe in ("allowed", "egress", "mtls"):
            found += take_health(state, probe, run, line)
    for key, run in runs.items():
        if key.startswith(f"{probe}:") and run["streak"] is not None:
            found += outage_findings(state, probe, run, run["streak"], run["ts"], ongoing=True)
    return found


def take_health(state, probe, run, line):
    """Advance RUN's failure streak with LINE, and its renewals for mTLS."""
    counts = state["counts"]
    if not healthy(probe, line):
        if run["streak"] is None:
            run["streak"] = line["ts"]
        return []
    counts[f"{probe}_ok"] = counts.get(f"{probe}_ok", 0) + 1
    if probe == "allowed":
        nodes = set(state.get("allowed_nodes", []))
        nodes.add(node_of(line["address"]))
        state["allowed_nodes"] = sorted(nodes)
    if probe == "mtls":
        serial = line.get("cserial", "-")
        if run.get("serial") not in (None, serial):
            counts["mtls_renewals"] = counts.get("mtls_renewals", 0) + 1
        run["serial"] = serial
    found = []
    if run["streak"] is not None:
        found = outage_findings(state, probe, run, run["streak"], line["ts"], ongoing=False)
        run["streak"] = None
    return found


def node_of(address):
    """The /23 a container address comes from: each node has its own."""
    try:
        octets = [int(part) for part in address.split(".")]
        value = (octets[0] << 24) | (octets[1] << 16) | (octets[2] << 8) | octets[3]
    except (ValueError, IndexError):
        return address
    value &= ~0x1FF & 0xFFFFFFFF
    return ".".join(str(value >> shift & 0xFF) for shift in (24, 16, 8, 0)) + "/23"


def findings(state, snapshot, now, fault_window):
    evidence = Path(snapshot).parent.parent
    track_windows(state, sustained_check.load_state(evidence), now, fault_window)
    found = []
    for probe, lines in parse(snapshot).items():
        found += follow(state, probe, lines)
    runs = state.get("runs", {})
    state["runs"] = {key: run for key, run in runs.items() if run.get("ts", now) >= now - KEEP_SECONDS}
    return found


def gates(state, metadata, elapsed):
    counts = state.get("counts", {})
    longest = state.get("longest", {})
    floor = max(1, int(elapsed // 20))
    renewals_floor = max(1, int(elapsed // 3600))

    def get(name):
        return counts.get(name, 0)

    def missed(probe):
        lost = get(f"{probe}_missed")
        return f"; {lost} lines missed" if lost else ""

    def verdict(passed):
        return "PASS" if passed else "FAIL"

    nodes = len(state.get("allowed_nodes", []))
    rows = [dict(
        feature="Namespace isolation and `allow_from`",
        check="the listed caller reaches the target from every node; the unlisted one never connects",
        observed=(f"reached {get('allowed_ok')} times from {nodes} nodes, longest outage outside windows "
                  f"{longest.get('allowed', 0)} s; unlisted refused {get('denied_refused')} times (EPERM), "
                  f"connected {get('denied_escapes')}{missed('allowed')}{missed('denied')}"),
        required=f"{NODES} nodes, ≤ {OUTAGE_LIMIT} s; ≥ {floor} each; 0 connected",
        verdict=verdict(nodes >= NODES and longest.get("allowed", 0) <= OUTAGE_LIMIT
                        and get("allowed_ok") >= floor and get("denied_refused") >= floor
                        and get("denied_escapes") == 0))]
    rows.append(dict(
        feature="Egress allowlists",
        check="the listed port is reached and names resolve; an unlisted port and an outside address never",
        observed=(f"listed reached {get('egress_ok')} times, longest outage outside windows "
                  f"{longest.get('egress', 0)} s; unlisted port refused {get('egress_port_refused')}, outside "
                  f"address refused {get('egress_outside_refused')}, connected {get('egress_escapes')}"
                  f"{missed('egress')}"),
        required=f"≤ {OUTAGE_LIMIT} s; ≥ {floor} each; 0 connected",
        verdict=verdict(longest.get("egress", 0) <= OUTAGE_LIMIT and get("egress_ok") >= floor
                        and get("egress_port_refused") >= floor and get("egress_outside_refused") >= floor
                        and get("egress_escapes") == 0)))
    rows.append(dict(
        feature="Workload identity",
        check="workload-to-workload mutual TLS with SPIFFE identities; no certificate or the wrong identity refused",
        observed=(f"{get('mtls_ok')} exchanges, longest outage outside windows {longest.get('mtls', 0)} s; "
                  f"refused {get('mtls_anon_refused')} with no certificate and {get('mtls_wrong_refused')} "
                  f"with the wrong identity, admitted {get('mtls_escapes')}{missed('mtls')}"),
        required=f"≤ {OUTAGE_LIMIT} s; ≥ {floor} each; 0 admitted",
        verdict=verdict(longest.get("mtls", 0) <= OUTAGE_LIMIT and get("mtls_ok") >= floor
                        and get("mtls_anon_refused") >= floor and get("mtls_wrong_refused") >= floor
                        and get("mtls_escapes") == 0)))
    rows.append(dict(
        feature="Workload identity",
        check="certificates renew under live mutual TLS between workloads",
        observed=f"{get('mtls_renewals')} renewals",
        required=f"≥ {renewals_floor}",
        verdict=verdict(get("mtls_renewals") >= renewals_floor)))
    return rows
