"""The health lifecycle's checks (#634, work group 8 of the health
lifecycle plan).

sustained/features/health.toml declares three apps, one per node each, and
health.sh flips one once a cycle and collects, at every settle and heavy
check:

  health-flips.txt           one line per flip:
                             `EPOCH flip node=NODE instance=ID withdrawn=S
                             routed_out=S restored=S restarts=B->A
                             ingress=ANSWERED/STRAY ok|fail DETAIL`, where
                             ANSWERED counts the host prober's requests
                             through node 1's ingress that an instance
                             answered while one was out of routing, and
                             STRAY those the not-ready one answered
  health-procs-NODE.json     NODE's /v1/exec answer for `ps -o pid,args` in
                             its soak-health-db instance

and the core's status.json (`relish apps --instances -o json`), whose rows
carry each instance's `health`.

From them it proves, for the features page's "Apps, replicas and health
checks" row:

  Health lifecycle   a failing check withdraws the instance from every
                     node's routing and a passing one puts it back, with no
                     restart, and no request through the ingress reaches it
                     while it's out (the flips)
  Exec checks        the slow starter is never given up or seen starting
                     past its startup_timeout, and no probe process outlives
                     its timeout (at most one `wget` in flight)
  TCP checks         the Redis with a `tcp` check is read ready

Every check is new in 0.4.0, so it's on probation (maintainer decision,
5 December 2026): a failure is recorded and the run doesn't fail on it.
"""
import json
import re

import sustained_check

PROBATION = True

# health.toml's soak-health-db: startup_timeout.
DB_STARTUP_TIMEOUT = 120
# The probe command the soak-health-db check runs, as `ps` shows it.
DB_PROBE = "5433/ready"

FLIP = re.compile(
    r"(\d+) flip node=(\S+) instance=(\S+) withdrawn=(\S+) routed_out=(\S+) restored=(\S+) "
    r"restarts=(\S+)->(\S+) ingress=(\S+) (ok|fail) (.*)$")
INGRESS = re.compile(r"(\d+)/(\d+)$")


def bump(state, key, by=1):
    state[key] = state.get(key, 0) + by


def judge_flips(state, text):
    """Each flip health.sh recorded, once."""
    found = []
    seen = state.setdefault("flips_seen", [])
    for line in (text or "").splitlines():
        match = FLIP.match(line.strip())
        if not match:
            continue
        at, node, instance, withdrawn, routed_out, restored, before, after, ingress, verdict, detail = \
            match.groups()
        key = f"{at}|{instance}"
        if key in seen:
            continue
        seen.append(key)
        probed = INGRESS.match(ingress)
        stray = int(probed.group(2)) if probed else 0
        if probed:
            bump(state, "ingress_answered", int(probed.group(1)))
            bump(state, "ingress_stray", stray)
        if verdict == "ok" and before == after and not stray:
            bump(state, "flips_ok")
            for name, value in (("withdrawn", withdrawn), ("routed_out", routed_out), ("restored", restored)):
                if value.isdigit():
                    state[f"{name}_max"] = max(state.get(f"{name}_max", 0), int(value))
            continue
        bump(state, "flips_failed")
        if before != after:
            bump(state, "flip_restarts")
        found.append(sustained_check.finding(
            "health-flip", "fail",
            f"{instance}: withdrawn {withdrawn} s, out of routing {routed_out} s, back {restored} s, "
            f"restarts {before} -> {after}, ingress {ingress}: {detail}", node))
    return found


def judge_status(state, status, fault_window):
    """The slow starter is never given up or starting past its window; the
    TCP-checked cache is read ready."""
    found = []
    for row in status if isinstance(status, list) else ():
        app, health = row.get("app_name"), row.get("health") or {}
        if app == "soak-health-cache" and health.get("phase") == "ready":
            bump(state, "tcp_ready_reads")
        if app != "soak-health-db":
            continue
        if health.get("phase") == "ready":
            bump(state, "exec_ready_reads")
        if fault_window:
            continue
        problem = None
        if row.get("state") == "failed":
            problem = "given up (failed)"
        elif health.get("phase") == "starting" and (health.get("for_seconds") or 0) > DB_STARTUP_TIMEOUT + 30:
            problem = f"still starting after {health.get('for_seconds')} s, past its {DB_STARTUP_TIMEOUT} s window"
        if problem:
            bump(state, "exec_given_up")
            found.append(sustained_check.finding("health-exec", "fail",
                                                 f"soak-health-db {row.get('id')}: {problem}", row.get("node")))
    return found


def probe_processes(answer):
    """The `wget` probes in a `ps -o pid,args` exec answer, or None when the
    answer isn't one."""
    try:
        output = json.loads(answer).get("output")
    except (ValueError, AttributeError):
        return None
    if not isinstance(output, str):
        return None
    return sum(1 for line in output.splitlines() if DB_PROBE in line and "wget" in line)


def judge_processes(state, snapshot, fault_window):
    """At most one probe in flight in each soak-health-db instance: more is a
    probe its timeout didn't kill."""
    found = []
    for path in sorted(snapshot.glob("health-procs-*.json")):
        node = path.name[len("health-procs-"):-len(".json")]
        count = probe_processes(path.read_text())
        if count is None:
            continue
        bump(state, "process_reads")
        if count > 1 and not fault_window:
            bump(state, "process_leaks")
            found.append(sustained_check.finding(
                "health-exec", "fail", f"{count} probe processes in soak-health-db; at most one may run", node))
    return found


def findings(state, snapshot, now, fault_window):
    found = judge_flips(state, sustained_check.read(snapshot, "health-flips.txt"))
    found += judge_status(state, sustained_check.read_json(snapshot, "status.json"), fault_window)
    found += judge_processes(state, snapshot, fault_window)
    return found


def flips_owed(metadata):
    """The flips a run owes: one a cycle, less the cycles whose node may be
    down, so half the cycles a final or compressed run has."""
    if metadata.get("tier") == "final":
        cycles = 8
    elif metadata.get("schedule") == "compressed":
        cycles = 4
    else:
        cycles = max(int(metadata.get("duration_target") or 0) // 3600, 1)
    return max(cycles // 2, 1)


def required(metadata):
    return {"feature:health:flip": flips_owed(metadata)}


def gates(state, metadata, elapsed):
    owed = flips_owed(metadata)
    get = state.get

    def row(feature, check, observed, required_text, passed):
        return dict(feature=feature, check=check, observed=observed, required=required_text,
                    verdict="PASS" if passed else "FAIL")

    return [
        row("Health lifecycle", "withdrawn and restored without a restart, no request to a not-ready instance",
            f"{get('flips_ok', 0)} flips, {get('flips_failed', 0)} failed, {get('flip_restarts', 0)} restarted; "
            f"slowest out of routing {get('routed_out_max', '-')} s, back {get('restored_max', '-')} s; "
            f"{get('ingress_answered', 0)} ingress answers while out, {get('ingress_stray', 0)} from it",
            f"≥ {owed}, 0 failed, ≥ 1 ingress answer, 0 from it",
            get("flips_ok", 0) >= owed and not get("flips_failed")
            and get("ingress_answered", 0) >= 1 and not get("ingress_stray")),
        row("Exec health checks", "the slow starter is never given up; no probe outlives its timeout",
            f"{get('exec_ready_reads', 0)} ready reads, {get('exec_given_up', 0)} given up, "
            f"{get('process_reads', 0)} process reads, {get('process_leaks', 0)} leaks",
            "≥ 3 ready reads, 0 given up, 0 leaks",
            get("exec_ready_reads", 0) >= 3 and not get("exec_given_up") and not get("process_leaks")),
        row("TCP health checks", "Redis with a tcp check is ready",
            f"{get('tcp_ready_reads', 0)} ready reads", "≥ 3",
            get("tcp_ready_reads", 0) >= 3),
    ]
