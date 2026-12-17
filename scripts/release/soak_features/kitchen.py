"""The soak kitchen's checks (the soak coverage plan's chunk A1).

sustained/features/kitchen.toml declares two apps from one template, and
kitchen.sh rolls them once a cycle and collects, at every heavy check:

  kitchen-rolls.txt         every apply of the template's use:
                            `EPOCH apply gen=G ok|fail SECONDS WHY: DETAIL`
  kitchen-probe-NODE.txt    the probe in NODE's soak-kitchen instance, run
                            through NODE's own /v1/exec (#2682):
                            key=value lines (nonce, generation, capeff,
                            somaxconn, fuse, helper, helper_last, token, now),
                            or probe_error=... when the exec failed
  kitchen-node-NODE.txt     the node's own view: now, bun_pid, token,
                            heartbeat, then `@@ kitchen.log` and
                            `@@ pantry.log`, the apps' journals on the host
                            path

From them it proves, for the features page's rows:

  Sidecars        `helper` runs beside every instance, and a Bun restart
                  (a changed MainPID under the same app start) doesn't
                  restart it: its nonce and its restart count stay
  Stop signals    every instance a roll replaced logged PRESTOP, then
                  SIGNAL USR1, then EXIT inside its 10 s grace
  Runtime knobs   CAP_IPC_OWNER in CapEff, net.core.somaxconn = 1234 and
                  /dev/fuse in every instance, after restarts too
  Templates       every apply of the use succeeded, and every instance
                  runs the generation the template was given
  Init            every soak-pantry start of a new generation read its
                  init container's line, written for that generation since
                  the previous start
  Host paths      every instance reads its own node's token, and the node
                  sees the instance's heartbeat advance

Every check is new in 0.4.0, so it's on probation (maintainer decision,
5 December 2026): a failure is recorded and keeps its row at Beta, and the
run doesn't fail on it. Init containers and host paths stay Beta anyway
until #2293 and #2644 land.
"""
import re

import sustained_check

PROBATION = True

# What kitchen.toml asks for.
CAP_IPC_OWNER = 15
SOMAXCONN = "1234"
STOP_SIGNAL = "USR1"
STOP_GRACE = 10
PRE_STOP_TIMEOUT = 5
# A replaced instance is judged once its successor has been up this long:
# its pre_stop, signal and grace are over by then.
STOP_SETTLE = PRE_STOP_TIMEOUT + STOP_GRACE + 45
# The app fetches its sidecar's nonce and writes its heartbeat every 5 s;
# older than this, outside a fault window, something has stopped.
FRESH = 30

START = re.compile(r"(\d+) START (\S+) gen=(\d+)(?: init=(\S+)(?: (\d+))?)?$")
MARK = re.compile(r"(\d+) (PRESTOP|SIGNAL|EXIT) (\S+)(?: (\S+))?$")
ROLL = re.compile(r"(\d+) apply gen=(\d+) (ok|fail) (\d+) (.*)$")


def keys(text):
    """`key=value` lines as a dict; the first `@@` line ends them."""
    result = {}
    for line in (text or "").splitlines():
        if line.startswith("@@"):
            break
        key, separator, value = line.partition("=")
        if separator:
            result[key.strip()] = value.strip()
    return result


def sections(text):
    """The lines under each `@@ NAME` header."""
    result, current = {}, None
    for line in (text or "").splitlines():
        if line.startswith("@@ "):
            current = result.setdefault(line[3:].strip(), [])
        elif current is not None and line.strip():
            current.append(line.strip())
    return result


def number(text):
    try:
        return int(str(text).split()[0])
    except (ValueError, IndexError):
        return None


def journal(lines):
    """The starts in order, and each nonce's PRESTOP, SIGNAL and EXIT."""
    starts, marks = [], {}
    for line in lines:
        match = START.match(line)
        if match:
            at, nonce, generation, init, init_at = match.groups()
            init_generation = int(init) if init and init.isdigit() else None
            starts.append(dict(at=int(at), nonce=nonce, generation=int(generation),
                               init_generation=init_generation, init_at=int(init_at) if init_at else None))
            continue
        match = MARK.match(line)
        if match:
            at, mark, nonce, detail = match.groups()
            marks.setdefault(nonce, {}).setdefault(mark, dict(at=int(at), detail=detail))
    return starts, marks


def stop_problem(marks):
    """Why a replaced instance's stop wasn't the one kitchen.toml asks for, or None."""
    pre_stop, signal, exit_mark = marks.get("PRESTOP"), marks.get("SIGNAL"), marks.get("EXIT")
    if pre_stop is None:
        return "no PRESTOP: pre_stop didn't run"
    if signal is None:
        return "no SIGNAL: the stop signal never reached it"
    if signal["detail"] != STOP_SIGNAL:
        return f"got SIG{signal['detail']}, not SIG{STOP_SIGNAL}"
    if signal["at"] < pre_stop["at"]:
        return "the signal came before pre_stop"
    if signal["at"] - pre_stop["at"] > PRE_STOP_TIMEOUT + 5:
        return f"the signal came {signal['at'] - pre_stop['at']} s after pre_stop"
    if exit_mark is None:
        return "no EXIT: killed before its 2 s of cleanup, inside the 10 s grace"
    if exit_mark["at"] - signal["at"] > STOP_GRACE:
        return f"exited {exit_mark['at'] - signal['at']} s after the signal, past its grace"
    return None


def bump(state, key, by=1):
    state[key] = state.get(key, 0) + by


def judge_stops(state, node, lines, node_now):
    """Each instance on NODE that a roll replaced (the next start on the node
    is a newer generation), once its successor has settled."""
    found = []
    starts, marks = journal(lines)
    judged = state.setdefault("stops_judged", {})
    for index, start in enumerate(starts[:-1]):
        successor = starts[index + 1]
        key = f"{node}|{start['nonce']}"
        if successor["generation"] <= start["generation"] or key in judged:
            continue
        if node_now is None or node_now - successor["at"] < STOP_SETTLE:
            continue
        problem = stop_problem(marks.get(start["nonce"], {}))
        judged[key] = problem or "ok"
        if problem:
            bump(state, "stops_missing")
            found.append(sustained_check.finding(
                "kitchen-stop", "fail",
                f"soak-kitchen {start['nonce']} (generation {start['generation']}), replaced by generation "
                f"{successor['generation']}: {problem}", node))
        else:
            bump(state, "stops_ok")
    return found


def judge_inits(state, node, lines):
    """Each soak-pantry start of a new generation on NODE must have read its
    init container's line for that generation, written since the start
    before it. A restart at the same generation is counted, not judged:
    whether a restart runs the init again isn't documented."""
    found = []
    starts, _ = journal(lines)
    judged = state.setdefault("inits_judged", {})
    previous = None
    for start in starts:
        key = f"{node}|{start['nonce']}"
        if key not in judged:
            if previous is None or start["generation"] != previous["generation"]:
                problem = None
                if start["init_generation"] is None or start["init_at"] is None:
                    problem = "found no init line"
                elif start["init_generation"] != start["generation"]:
                    problem = f"read generation {start['init_generation']}'s init line"
                elif start["init_at"] > start["at"]:
                    problem = "read an init line written after it started"
                elif previous is not None and start["init_at"] < previous["at"]:
                    problem = "read an init line older than the start before it"
                judged[key] = problem or "ok"
                if problem:
                    bump(state, "inits_missing")
                    found.append(sustained_check.finding(
                        "kitchen-init", "fail",
                        f"soak-pantry {start['nonce']} (generation {start['generation']}) {problem}", node))
                else:
                    bump(state, "inits_ok")
            else:
                judged[key] = "restart"
                bump(state, "init_restarts")
                if previous is not None and start["init_at"] is not None and start["init_at"] >= previous["at"]:
                    bump(state, "init_reruns")
        previous = start
    return found


def judge_rolls(state, text):
    """Each apply kitchen.sh recorded, once. The generation every instance
    should run: the newest apply's, when it succeeded."""
    found = []
    seen = state.setdefault("rolls_seen", [])
    expected = None
    for line in (text or "").splitlines():
        match = ROLL.match(line.strip())
        if not match:
            continue
        started, generation, verdict, seconds, detail = match.groups()
        expected = int(generation) if verdict == "ok" else None
        key = f"{started}|{generation}"
        if key in seen:
            continue
        seen.append(key)
        if verdict == "ok":
            bump(state, "applies_ok")
        else:
            bump(state, "applies_failed")
            found.append(sustained_check.finding(
                "kitchen-roll", "fail", f"generation {generation} after {seconds} s: {detail}"))
    return found, expected


def judge_probe(state, node, probe, node_keys, expected, fault_window):
    """One instance's probe: its knobs, its sidecar, its template generation
    and its host path."""
    found = []

    def fail(check, detail, always=True):
        found.append(sustained_check.finding(check, "fail" if always or not fault_window else "info", detail, node))

    if probe.get("probe_error") or not probe.get("nonce"):
        if not fault_window:
            bump(state, "probe_misses")
        fail("kitchen-probe", "no soak-kitchen instance answered the probe: "
             + (probe.get("probe_error") or "no nonce"), always=False)
        return found
    nonce, generation = probe["nonce"], number(probe.get("generation"))
    last = state.setdefault("last", {}).get(node, {})

    # Runtime knobs.
    missing = []
    try:
        if not int(probe.get("capeff", ""), 16) >> CAP_IPC_OWNER & 1:
            missing.append(f"CAP_IPC_OWNER not in CapEff {probe.get('capeff')}")
    except ValueError:
        missing.append(f"CapEff unreadable: {probe.get('capeff')!r}")
    if probe.get("somaxconn") != SOMAXCONN:
        missing.append(f"net.core.somaxconn is {probe.get('somaxconn')!r}, not {SOMAXCONN}")
    if probe.get("fuse") != "char":
        missing.append("/dev/fuse is not a character device")
    bump(state, "knob_reads")
    if last.get("nonce") and last["nonce"] != nonce and last.get("generation") == generation:
        bump(state, "knob_restart_reads")
    if missing:
        bump(state, "knob_missing")
        fail("kitchen-knobs", "; ".join(missing))

    # Templates: the instance runs the generation the use was given.
    if expected is not None and generation != expected and not fault_window:
        bump(state, "template_stale")
        fail("kitchen-template", f"runs generation {probe.get('generation')}, the template's use gave {expected}")

    # Sidecars: there, answering, and not restarted beside a running app.
    helper = probe.get("helper", "")
    fetched = probe.get("helper_last", "").split()
    fetched_at = number(fetched[0]) if fetched else None
    now = number(probe.get("now"))
    if not helper or helper == "fail":
        if not fault_window:
            bump(state, "sidecar_missing")
        fail("kitchen-sidecar", "helper didn't answer on 127.0.0.1:8081", always=False)
    else:
        bump(state, "sidecar_reads")
        stale = len(fetched) != 2 or fetched[1] != helper or None in (now, fetched_at) or now - fetched_at > FRESH
        if stale and not fault_window:
            bump(state, "sidecar_missing")
            fail("kitchen-sidecar", f"the app's last fetch of its helper was {probe.get('helper_last')!r}", False)
        if last.get("nonce") == nonce and last.get("helper") and last["helper"] != helper:
            bump(state, "sidecar_restarts")
            fail("kitchen-sidecar", f"helper restarted ({last['helper']} -> {helper}) while its app ran on")
        elif (last.get("nonce") == nonce and last.get("helper") == helper and last.get("bun_pid")
              and node_keys.get("bun_pid") and last["bun_pid"] != node_keys["bun_pid"]):
            bump(state, "sidecar_adoptions")

    # Host paths: the node's own token, as the node wrote it.
    token = probe.get("token", "")
    if not token.startswith(f"kitchen-{node}-") or (node_keys.get("token") and token != node_keys["token"]):
        bump(state, "host_path_wrong")
        fail("kitchen-host-path", f"the instance reads token {token!r}, the node holds {node_keys.get('token')!r}")
    else:
        bump(state, "host_path_reads")

    state["last"][node] = dict(nonce=nonce, generation=generation, helper=helper or last.get("helper"),
                               bun_pid=node_keys.get("bun_pid") or last.get("bun_pid"))
    return found


def judge_heartbeat(state, node, node_keys, fault_window):
    """The node sees the instance's heartbeat on the host path advance."""
    beat, node_now = number(node_keys.get("heartbeat")), number(node_keys.get("now"))
    heartbeats = state.setdefault("heartbeats", {})
    previous = heartbeats.get(node)
    if beat is not None:
        heartbeats[node] = beat
    if fault_window or node_now is None:
        return []
    problem = None
    if beat is None:
        problem = "no heartbeat on the host path"
    elif node_now - beat > FRESH:
        problem = f"the heartbeat is {node_now - beat} s old"
    elif previous is not None and beat <= previous:
        problem = "the heartbeat hasn't moved since the last check"
    if problem is None:
        return []
    bump(state, "heartbeat_stale")
    return [sustained_check.finding("kitchen-host-path", "fail", problem, node)]


def judge_status(state, status, fault_window):
    """`relish apps --instances -o json` lists helper beside every running
    soak-kitchen instance, and its restart count rises only with its app's."""
    found = []
    counts = state.setdefault("status_counts", {})
    for instance in status if isinstance(status, list) else ():
        if instance.get("app_name") != "soak-kitchen" or instance.get("state") != "running":
            continue
        node = instance.get("node")
        helper = next((s for s in instance.get("sidecars") or () if s.get("name") == "helper"), None)
        if helper is None or helper.get("state") != "running":
            if not fault_window:
                bump(state, "sidecar_missing")
                found.append(sustained_check.finding(
                    "kitchen-sidecar", "fail",
                    f"relish apps lists {instance.get('id')} with helper "
                    + (helper.get("state", "?") if helper else "missing"), node))
            continue
        key = f"{node}|{instance.get('id')}"
        now = [instance.get("restart_count", 0), helper.get("restart_count", 0)]
        before = counts.get(key)
        counts[key] = now
        if before and now[0] == before[0] and now[1] > before[1]:
            bump(state, "sidecar_restarts")
            found.append(sustained_check.finding(
                "kitchen-sidecar", "fail",
                f"helper's restart count rose {before[1]} -> {now[1]} while {instance.get('id')} ran on", node))
    return found


def findings(state, snapshot, now, fault_window):
    files = {path.name for path in snapshot.glob("kitchen-*.txt")}
    if not files:
        return []
    nodes = sorted({re.sub(r"^kitchen-(probe|node)-(.*)\.txt$", r"\2", name)
                    for name in files if name.startswith(("kitchen-probe-", "kitchen-node-"))})
    found, expected = judge_rolls(state, sustained_check.read(snapshot, "kitchen-rolls.txt"))
    for node in nodes:
        node_text = sustained_check.read(snapshot, f"kitchen-node-{node}.txt")
        node_keys = keys(node_text)
        probe_text = sustained_check.read(snapshot, f"kitchen-probe-{node}.txt")
        if probe_text is not None:
            found += judge_probe(state, node, keys(probe_text), node_keys, expected, fault_window)
        if node_text is not None:
            journals = sections(node_text)
            found += judge_heartbeat(state, node, node_keys, fault_window)
            found += judge_stops(state, node, journals.get("kitchen.log", []), number(node_keys.get("now")))
            found += judge_inits(state, node, journals.get("pantry.log", []))
    found += judge_status(state, sustained_check.read_json(snapshot, "status.json"), fault_window)
    return found


def rolls_owed(metadata):
    """The kitchen's cycle rolls a run owes: one a cycle, the cycles
    required_execution counts (a final's eight, a compressed run's four)."""
    if metadata.get("tier") == "final":
        return 8
    if metadata.get("schedule") == "compressed":
        return 4
    return max(int(metadata.get("duration_target") or 0) // 3600, 1)


def required(metadata):
    return {"feature:kitchen:roll": rolls_owed(metadata)}


def gates(state, metadata, elapsed):
    owed = rolls_owed(metadata)
    get = state.get
    adoptions_needed = max(owed // 2, 1)
    stops_needed = inits_needed = 3 * owed // 2
    reads_needed = 3 * owed

    def row(feature, check, observed, required_text, passed):
        return dict(feature=feature, check=check, observed=observed, required=required_text,
                    verdict="PASS" if passed else "FAIL")

    return [
        row("Sidecars", "helper beside every instance; adopted, not restarted, across Bun restarts",
            f"{get('sidecar_reads', 0)} reads, {get('sidecar_adoptions', 0)} Bun restarts spanned, "
            f"{get('sidecar_restarts', 0)} restarts, {get('sidecar_missing', 0)} missing",
            f"≥ {adoptions_needed} Bun restarts spanned, 0 restarts, 0 missing",
            get("sidecar_reads", 0) > 0 and get("sidecar_adoptions", 0) >= adoptions_needed
            and not get("sidecar_restarts") and not get("sidecar_missing")),
        row("Stop signals and pre-stop", "pre_stop, then SIGUSR1, then exit within the grace, on every rolled instance",
            f"{get('stops_ok', 0)} stops, {get('stops_missing', 0)} missing",
            f"≥ {stops_needed}, 0 missing",
            get("stops_ok", 0) >= stops_needed and not get("stops_missing")),
        row("Runtime knobs", "CAP_IPC_OWNER, net.core.somaxconn and /dev/fuse in every instance",
            f"{get('knob_reads', 0)} reads, {get('knob_restart_reads', 0)} after a restart, "
            f"{get('knob_missing', 0)} missing, {get('probe_misses', 0)} unanswered",
            f"≥ {reads_needed}, ≥ 1 after a restart, 0 missing, 0 unanswered",
            get("knob_reads", 0) >= reads_needed and get("knob_restart_reads", 0) >= 1
            and not get("knob_missing") and not get("probe_misses")),
        row("Templates", "soak-kitchen and soak-pantry expanded from one template at every apply",
            f"{get('applies_ok', 0)} applies, {get('applies_failed', 0)} failed, {get('template_stale', 0)} stale reads",
            f"≥ {owed}, 0 failed, 0 stale",
            get("applies_ok", 0) >= owed and not get("applies_failed") and not get("template_stale")),
        row("Init containers", "every new generation's start read its own init's line",
            f"{get('inits_ok', 0)} starts, {get('inits_missing', 0)} without, "
            f"{get('init_reruns', 0)} of {get('init_restarts', 0)} restarts ran it again",
            f"≥ {inits_needed}, 0 without",
            get("inits_ok", 0) >= inits_needed and not get("inits_missing")),
        row("Host-path volumes", "each instance reads its node's token; the node sees its heartbeat advance",
            f"{get('host_path_reads', 0)} reads, {get('host_path_wrong', 0)} wrong, "
            f"{get('heartbeat_stale', 0)} stale heartbeats",
            f"≥ {reads_needed}, 0 wrong, 0 stale",
            get("host_path_reads", 0) >= reads_needed and not get("host_path_wrong") and not get("heartbeat_stale")),
    ]
