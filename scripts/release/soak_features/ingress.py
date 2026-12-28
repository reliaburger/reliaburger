"""The ingress feature's checks (the soak coverage plan's chunk D, #2646):
WebSockets and streaming, and blue-green deploys, through node 1's ingress.

The harness side is sustained/features/ingress.sh, which applies soak-ws
(podinfo, a WebSocket route) and soak-bluegreen (busybox httpd, blue-green),
rolls and switches them in its cycle slot, and records each action. The
traffic comes from soak_ingress_probe.py on the host; each settle and heavy
check drains what it saw since the last one into the snapshot:

  ingress-probe.json    the probe's counters, and whether it is running
  ingress-events.jsonl  each connect, close, hang, outage, wrong echo,
                        version change, run of failed requests and stream
  ingress-actions.jsonl each roll and switch the harness made, with its
                        start, end and outcome

and it reads the drain lane's drain-drains.txt (sustained/features/drain.sh):
a node drain moves soak-ws's replica off the node it drains, so its Close
1001 is the drain's, as a roll's is (#3221).

Each event carries the fault window open when it happened, the seconds since
the last one closed and whether the ingress host forward was cut (#987), so a
fault explains what it caused. Nothing excuses a wrong echo or a bad green
taking traffic.
"""
import json
import re

import sustained_check

# Every check here is new in 0.4.0's gate (maintainer decision, 5 December 2026).
PROBATION = True

# A WebSocket must be back this many seconds after it closed or went down.
RECONNECT_LIMIT = 10
# A disruption this soon after a fault window closed belongs to the fault.
WINDOW_GRACE = 30
# A close this long after a soak-ws roll's apply returned is still its
# drain: a node drains a WebSocket to another node's retired instance for up
# to 30 s (CONSUMER_DRAIN_TIMEOUT in src/bun/agent/consumer.rs).
ROLL_GRACE = 45
# How long the drain lane waits for a drain that never finishes
# (drain_wait_budget in sustained/features/drain.sh).
DRAIN_BUDGET = 600
# One drain-drains.txt line: its start, node, seconds to done and to uncordon.
DRAIN = re.compile(r"(\d+) drain node=(\S+) done=(\S+) uncordoned=(\S+) ")
# Routing on node 1 may still change this long after a switch finished.
SWITCH_GRACE = 5
# The probe writes its status every second.
STATUS_STALE = 60
ACTIONS_KEPT = 40


def need(metadata):
    """Rolls and switches a tier must complete: a final has eight cycles."""
    return 4 if metadata.get("tier") == "final" else 1


def need_bad(metadata):
    """The bad green runs in cycle 2; a custom tier may not reach it."""
    return 0 if metadata.get("tier") == "custom" else 1


def required(metadata):
    items = {"feature:ingress:ws-roll": need(metadata), "feature:ingress:bg-switch": need(metadata)}
    if need_bad(metadata):
        items["feature:ingress:bad-green"] = need_bad(metadata)
    return items


def json_lines(snapshot, name):
    rows = []
    for line in (sustained_check.read(snapshot, name) or "").splitlines():
        try:
            value = json.loads(line)
        except ValueError:
            continue
        if isinstance(value, dict):
            rows.append(value)
    return rows


def forward_cut(snapshot):
    """Whether this snapshot's forward probe found the ingress forward cut."""
    rows = sustained_check.read_json(snapshot, "forwards.json")
    return isinstance(rows, list) and any(
        isinstance(row, dict) and row.get("name") == "ingress" and row.get("host") != "ok" and row.get("guest") == "ok"
        for row in rows)


def excused(context, cut=False):
    """Whether a fault window, its aftermath or a cut forward explains it."""
    if not isinstance(context, dict):
        return False
    since = context.get("since_close")
    return bool(context.get("window") or context.get("cut") or cut
                or (isinstance(since, (int, float)) and since < WINDOW_GRACE))


def covering(state, ts, kinds, grace):
    """The harness action of one of KINDS in progress at TS, if any."""
    for action in reversed(state.get("actions", [])):
        if action.get("kind") in kinds and action.get("start", 0) <= ts <= action.get("end", 0) + grace:
            return action
    return None


def counters(state):
    return state.setdefault("counts", {})


def bump(state, key, by=1):
    totals = counters(state)
    totals[key] = totals.get(key, 0) + by


def findings(state, snapshot, now, fault_window):
    status = sustained_check.read_json(snapshot, "ingress-probe.json")
    if status is None:
        return []
    found = probe_findings(state, status, now)
    cut = forward_cut(snapshot)
    for action in json_lines(snapshot, "ingress-actions.jsonl"):
        found += action_findings(state, action)
    for drain in node_drains(sustained_check.read(snapshot, "drain-drains.txt")):
        action_findings(state, drain)
    for event in sorted(json_lines(snapshot, "ingress-events.jsonl"), key=lambda item: item.get("ts", 0)):
        handler = EVENT_HANDLERS.get((event.get("probe"), event.get("kind")))
        if handler is not None:
            found += handler(state, event, cut)
    return found


def probe_findings(state, status, now):
    """The probe must be running: a dead probe proves nothing."""
    pid = status.get("pid")
    if pid is not None:
        probes = state.setdefault("probes", {})
        probes[str(pid)] = {"echoed": (status.get("ws") or {}).get("echoed", 0),
                            "sent": (status.get("ws") or {}).get("sent", 0),
                            "polls": (status.get("bg") or {}).get("polls", 0)}
        if len(probes) > 20:
            del probes[next(iter(probes))]
    if status.get("alive"):
        updated = status.get("updated")
        if isinstance(updated, (int, float)) and now - updated > STATUS_STALE:
            return [sustained_check.finding("ingress-probe", "fail",
                                            f"the ingress probe hasn't updated its status for {int(now - updated)} s",
                                            "soak_ingress_probe")]
        return []
    if status.get("parent") is not None and status.get("parent") != status.get("harness"):
        # Started by an earlier harness process (a resumed run): it stopped with it.
        return [sustained_check.finding("ingress-probe", "warn",
                                        "the ingress probe stopped with an earlier harness process; restarted",
                                        "soak_ingress_probe")]
    return [sustained_check.finding("ingress-probe", "fail",
                                    "the ingress probe was not running; restarted (see ingress/probe.log)",
                                    "soak_ingress_probe")]


def node_drains(text):
    """Each drain the drain lane recorded, as an action: from its start
    until it was done (or its budget ran out) and the node was uncordoned."""
    drains = []
    for line in (text or "").splitlines():
        match = DRAIN.match(line.strip())
        if not match:
            continue
        start, node, done, uncordoned = match.groups()
        took = (int(done) if done.isdigit() else DRAIN_BUDGET) + (int(uncordoned) if uncordoned.isdigit() else 0)
        drains.append({"kind": "node-drain", "id": f"drain-{start}-{node}", "node": node,
                       "start": int(start), "end": int(start) + took, "outcome": "ok"})
    return drains


def action_findings(state, action):
    actions = state.setdefault("actions", [])
    if any(known.get("id") == action.get("id") for known in actions):
        return []
    entry = dict(action, flips=0, failed=0, drains=0, problems=[])
    actions.append(entry)
    del actions[:-ACTIONS_KEPT]
    kind = action.get("kind")
    if action.get("outcome") == "ok":
        return []
    what = {"ws-roll": "the soak-ws roll", "bg-switch": f"the soak-bluegreen {action.get('direction', 'switch')}",
            "bad-green": "the bad green"}.get(kind, kind)
    entry["problems"].append(action.get("detail") or "failed")
    return [sustained_check.finding("ingress-bluegreen" if kind != "ws-roll" else "ingress-ws", "fail",
                                    f"{what} {action.get('id')} failed: {action.get('detail') or 'no detail'}",
                                    "soak-ws" if kind == "ws-roll" else "soak-bluegreen")]


def mark(entry, problem):
    if entry is not None:
        entry["problems"].append(problem)


# --- WebSockets ---------------------------------------------------------------

def ws_closed(state, event, cut):
    reason = str(event.get("reason"))
    ts = event.get("ts", 0)
    if excused(event, cut):
        bump(state, "ws_excused")
        return [sustained_check.finding("ingress-ws", "info", f"WebSocket closed ({reason}) in a fault window",
                                        "soak-ws")]
    roll = covering(state, ts, ("ws-roll",), ROLL_GRACE)
    if roll is not None and reason == "close:1001":
        roll["drains"] += 1
        bump(state, "ws_drains")
        return []
    drain = covering(state, ts, ("node-drain",), ROLL_GRACE)
    if drain is not None and reason == "close:1001":
        bump(state, "ws_node_drains")
        return []
    bump(state, "ws_unexplained")
    if drain is not None and roll is None:
        return [sustained_check.finding("ingress-ws", "fail",
                                        f"the WebSocket closed with {reason} during the drain of {drain['node']}, "
                                        "not a Close 1001 (Going Away)", "soak-ws")]
    if roll is not None:
        mark(roll, f"closed with {reason}")
        return [sustained_check.finding("ingress-ws", "fail",
                                        f"the WebSocket closed with {reason} during the soak-ws roll {roll['id']}, "
                                        "not a Close 1001 (Going Away)", "soak-ws")]
    return [sustained_check.finding("ingress-ws", "fail",
                                    f"the WebSocket closed with {reason} after {event.get('open_for')} s, with no "
                                    f"roll or fault to explain it (instance {event.get('server') or 'unknown'})",
                                    "soak-ws")]


def ws_connected(state, event, cut):
    gap = event.get("gap")
    if gap is None:
        return []
    bump(state, "ws_reconnects")
    if gap <= RECONNECT_LIMIT or excused(event, cut) or excused(event.get("close_context"), cut):
        return []
    bump(state, "ws_slow_reconnects")
    mark(covering(state, event.get("ts", 0), ("ws-roll",), ROLL_GRACE), f"reconnected after {gap} s")
    return [sustained_check.finding("ingress-ws", "fail",
                                    f"the WebSocket took {gap} s and {event.get('attempts')} attempts to reconnect "
                                    f"(over {RECONNECT_LIMIT} s)", "soak-ws")]


def ws_down(state, event, cut):
    down_for = event.get("down_for") or 0
    if down_for <= RECONNECT_LIMIT or excused(event, cut):
        return []
    bump(state, "ws_down")
    return [sustained_check.finding("ingress-ws", "fail",
                                    f"the WebSocket has been down for {down_for} s ({event.get('error')}), "
                                    "outside any fault window", "soak-ws")]


def ws_wrong(state, event, cut):
    bump(state, "ws_wrong")
    return [sustained_check.finding("ingress-ws", "fail",
                                    f"a wrong WebSocket echo: expected {event.get('expected')!r}, "
                                    f"got {event.get('got')!r}", "soak-ws")]


def stream_result(state, event, cut):
    if event.get("ok"):
        bump(state, "streams_whole")
        return []
    if excused(event, cut):
        bump(state, "streams_excused")
        return [sustained_check.finding("ingress-stream", "info",
                                        f"a stream broke in a fault window: {event.get('error')}", "soak-ws")]
    bump(state, "streams_broken")
    return [sustained_check.finding("ingress-stream", "fail",
                                    f"podinfo's /chunked/{event.get('delay')} through the ingress: "
                                    f"{event.get('error')}", "soak-ws")]


# --- blue-green ---------------------------------------------------------------

BG_KINDS = ("bg-switch", "bad-green")


def bg_failed(state, event, cut):
    count = event.get("count", 0)
    if excused(event, cut):
        bump(state, "bg_excused", count)
        return [sustained_check.finding("ingress-bluegreen", "info",
                                        f"{count} soak-bluegreen requests failed in a fault window "
                                        f"({event.get('first_error')})", "soak-bluegreen")]
    bump(state, "bg_failed", count)
    switch = covering(state, event.get("first", event.get("ts", 0)), BG_KINDS, SWITCH_GRACE) \
        or covering(state, event.get("last", event.get("ts", 0)), BG_KINDS, SWITCH_GRACE)
    if switch is not None:
        switch["failed"] += count
        mark(switch, f"{count} failed requests")
    else:
        bump(state, "bg_failed_outside", count)
    during = f" during {switch['id']}" if switch is not None else ""
    return [sustained_check.finding("ingress-bluegreen", "fail",
                                    f"{count} requests to bg.soak.localhost failed{during} "
                                    f"({event.get('first_error')}, last {event.get('last_error')})",
                                    "soak-bluegreen")]


def bg_version(state, event, cut):
    old, new = event.get("from"), event.get("to")
    if str(new).endswith("-bad"):
        bump(state, "bg_bad_served")
        mark(covering(state, event.get("ts", 0), BG_KINDS, SWITCH_GRACE), f"served {new}")
        return [sustained_check.finding("ingress-bluegreen", "fail",
                                        f"the bad green {new} took traffic: its health check never passes",
                                        "soak-bluegreen")]
    if old is None:
        return []
    switch = covering(state, event.get("ts", 0), BG_KINDS, SWITCH_GRACE)
    if switch is None:
        bump(state, "bg_flips")
        return [sustained_check.finding("ingress-bluegreen", "fail",
                                        f"bg.soak.localhost changed from {old} to {new} with no switch in progress "
                                        "(a flip back after the switch, or an old instance serving again)",
                                        "soak-bluegreen")]
    expected = {switch.get("from"), switch.get("to")}
    if old not in expected or new not in expected:
        mark(switch, f"{old} to {new}")
        return [sustained_check.finding("ingress-bluegreen", "fail",
                                        f"bg.soak.localhost changed from {old} to {new} during {switch['id']}, "
                                        f"which switched {switch.get('from')} to {switch.get('to')}",
                                        "soak-bluegreen")]
    # Blue and green both route for a moment while the green set is published
    # and blue drains: recorded, not failed. After the switch nothing excuses it.
    switch.setdefault("first_change", event.get("ts"))
    switch["last_change"] = event.get("ts")
    if new == switch.get("from"):
        switch["flips"] += 1
    return []


EVENT_HANDLERS = {
    ("ws", "closed"): ws_closed,
    ("ws", "connected"): ws_connected,
    ("ws", "down"): ws_down,
    ("ws", "wrong-echo"): ws_wrong,
    ("stream", "result"): stream_result,
    ("bg", "failed"): bg_failed,
    ("bg", "version"): bg_version,
}


# --- the record ---------------------------------------------------------------

def gates(state, metadata, elapsed):
    totals = state.get("counts", {})
    actions = state.get("actions", [])
    probes = state.get("probes", {}).values()
    echoes = sum(probe.get("echoed", 0) for probe in probes)
    wrong = totals.get("ws_wrong", 0)
    unexplained = totals.get("ws_unexplained", 0) + totals.get("ws_down", 0)
    rolls = [action for action in actions if action.get("kind") == "ws-roll"]
    drained = [roll for roll in rolls if roll.get("outcome") == "ok" and roll.get("drains") and not roll["problems"]]
    slow = totals.get("ws_slow_reconnects", 0)
    switches = [action for action in actions if action.get("kind") == "bg-switch"]
    clean = [switch for switch in switches if switch.get("outcome") == "ok" and not switch["problems"]]
    rollbacks = sum(1 for switch in clean if switch.get("direction") == "rollback")
    overlap = max((switch["last_change"] - switch["first_change"] for switch in clean
                   if switch.get("first_change") is not None), default=0)
    flips = sum(switch.get("flips", 0) for switch in clean)
    bad = [action for action in actions if action.get("kind") == "bad-green"]
    bad_clean = [action for action in bad if action.get("outcome") == "ok" and not action["problems"]]
    whole, broken = totals.get("streams_whole", 0), totals.get("streams_broken", 0)
    failed = totals.get("bg_failed", 0)
    outside = totals.get("bg_failed_outside", 0)
    count, count_bad = need(metadata), need_bad(metadata)
    return [
        dict(feature="WebSockets and streaming", check="echoes intact; no hang or unexplained drop",
             observed=f"{echoes} echoes, {wrong} wrong, {unexplained} unexplained drops, "
                      f"{totals.get('ws_node_drains', 0)} closed by a node drain",
             required="echoes > 0, 0 wrong, 0 unexplained",
             verdict="PASS" if echoes > 0 and not wrong and not unexplained else "FAIL"),
        dict(feature="WebSockets and streaming",
             check=f"each soak-ws roll drains with Close 1001 and reconnects within {RECONNECT_LIMIT} s",
             observed=f"{len(drained)} of {len(rolls)} rolls drained cleanly, "
                      f"{totals.get('ws_drains', 0)} drains, {slow} slow reconnects",
             required=f"≥ {count} rolls, every roll clean, 0 slow",
             verdict="PASS" if len(drained) >= count and len(drained) == len(rolls) and not slow else "FAIL"),
        dict(feature="WebSockets and streaming", check="podinfo's chunked stream arrives whole and unbuffered",
             observed=f"{whole} whole, {broken} broken", required="≥ 1 whole, 0 broken",
             verdict="PASS" if whole >= 1 and not broken else "FAIL"),
        dict(feature="Blue-green deploys", check="switches with no failed request and no flip-back",
             observed=f"{len(clean)} of {len(switches)} switches clean ({len(clean) - rollbacks} forward, "
                      f"{rollbacks} rollbacks); {failed} failed requests ({failed - outside} during a switch, "
                      f"{outside} outside any); cut-over overlap up to "
                      f"{overlap:.1f} s with {flips} answers from blue",
             required=f"≥ {count}, every switch clean",
             verdict="PASS" if len(clean) >= count and len(clean) == len(switches) and not failed else "FAIL"),
        dict(feature="Blue-green deploys", check="a green that fails its health check never takes traffic",
             observed=f"{len(bad_clean)} of {len(bad)} bad greens refused and rolled back, "
                      f"{totals.get('bg_bad_served', 0)} answers from one",
             required=f"≥ {count_bad}, 0 answers",
             verdict="PASS" if len(bad_clean) >= count_bad and len(bad_clean) == len(bad)
             and not totals.get("bg_bad_served") else "FAIL"),
    ]
