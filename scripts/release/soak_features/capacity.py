"""The capacity feature's checks (the soak coverage plan's chunk A2, #2646):
namespace quotas and autoscaling.

The hooks in sustained/features/capacity.sh run two probes in each cycle's
feature slot and record each as a timeline, one JSON object a line: harness
steps (`{"t", "event", "exit"}`) and samples of what the council and the
nodes said (`{"t", "sample", ...}`, written by `sample` below). A finished
timeline reaches exactly one snapshot as `capacity-quota-N.jsonl` or
`capacity-autoscale-N.jsonl`, and `findings` judges it there. Every settle
and heavy check also carries `capacity-apps.json` (the council's
`/v1/diagnostics/apps`) and `capacity-episode.txt` (the probe running, or
`none`), for the checks that hold all soak long.

What the soak must show:

- Namespace quotas: an app that doesn't fit its namespace's quota is
  accepted, blocked and never placed, and one that fits runs, across leader
  changes and faults. (`relish apply` accepts an over-quota app and the
  scheduler leaves it unplaced: the manual's "Namespace quotas".)
- Autoscaling: under load the app scales up within five minutes, back to its
  minimum within fifteen of the load ending, within its bounds and without
  flapping.

Run as a script, `sample` adds a sample to a timeline for the hooks.
"""
import json
from pathlib import Path
import sys
import time

if __name__ == "__main__":  # the hooks run it as a script, from anywhere
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import sustained_check  # noqa: E402

# Every check is new in 0.4.0's gate (maintainer decision, 5 December 2026).
PROBATION = True

AUTOSCALE = ("default", "soak-autoscale")
FITS = ("soak-quota", "soak-quota-fits")
OVER = ("soak-quota", "soak-quota-over")
QUOTA_NAMESPACE = "soak-quota"
# capacity.toml's numbers, and capacity.sh's timings; a test keeps them equal.
QUOTA_MAX_REPLICAS = 2
AUTOSCALE_MIN = 1
AUTOSCALE_MAX = 3
BURN_SECONDS = 240
UP_SECONDS = 300
DOWN_SECONDS = 900


def app_entry(diagnostics, key):
    """The council's entry for (namespace, name), or None."""
    for app in diagnostics if isinstance(diagnostics, list) else ():
        if (app.get("namespace"), app.get("app")) == key:
            return app
    return None


def blocked_kind(entry):
    """The quota error's name (`MaxReplicasExceeded`, …), or None."""
    blocked = (entry or {}).get("blocked")
    if isinstance(blocked, dict) and blocked:
        return next(iter(blocked))
    return str(blocked) if blocked else None


def instances_of(instances, key, running_only=False):
    """How many instances of (namespace, name) the nodes report."""
    return sum(1 for row in instances if isinstance(row, dict)
               and (row.get("namespace"), row.get("app_name")) == key
               and (not running_only or row.get("state") == "running"))


def namespace_running(instances, namespace):
    return sum(1 for row in instances if isinstance(row, dict)
               and row.get("namespace") == namespace and row.get("state") == "running")


def app_view(diagnostics, instances, key):
    entry = app_entry(diagnostics, key)
    return dict(present=entry is not None,
                scheduled=(entry or {}).get("scheduled_replicas"),
                blocked=blocked_kind(entry),
                instances=instances_of(instances, key),
                running=instances_of(instances, key, running_only=True))


# --- the hooks' side: taking samples ------------------------------------------

def take_sample(kind, diagnostics, instances, now):
    """A sample of KIND (`autoscale` or `quota`) and the word the hook's loop
    waits on. Unreadable answers (None) make an `unknown` sample."""
    if not isinstance(diagnostics, list) or not isinstance(instances, list):
        return dict(t=now, sample=kind, unknown=True), "unknown"
    if kind == "autoscale":
        view = app_view(diagnostics, instances, AUTOSCALE)
        scheduled = view["scheduled"]
        return (dict(t=now, sample=kind, scheduled=scheduled, running=view["running"]),
                str(scheduled) if view["present"] and scheduled is not None else "unknown")
    over = app_view(diagnostics, instances, OVER)
    fits = app_view(diagnostics, instances, FITS)
    entry = dict(t=now, sample=kind, over=over, fits=fits,
                 namespace_running=namespace_running(instances, QUOTA_NAMESPACE))
    if not over["present"]:
        status = "gone" if over["instances"] == 0 else "stopping"
    elif over["blocked"] and not over["scheduled"] and over["instances"] == 0:
        status = "blocked"
    elif over["scheduled"] or over["instances"]:
        status = "placed"
    else:
        status = "waiting"
    return entry, status


def load(path):
    try:
        return json.loads(Path(path).read_text())
    except (OSError, ValueError):
        return None


def sample(kind, timeline, diagnostics_path, instances_path):
    """Append a sample to TIMELINE and print the hook's word."""
    entry, status = take_sample(kind, load(diagnostics_path), load(instances_path), int(time.time()))
    with open(timeline, "a") as handle:
        handle.write(json.dumps(entry) + "\n")
    print(status)


# --- the checker's side: judging timelines -------------------------------------

def parse_timeline(text):
    """The timeline's entries, and how many lines weren't JSON objects."""
    entries, bad = [], 0
    for line in text.splitlines():
        if not line.strip():
            continue
        try:
            entry = json.loads(line)
        except ValueError:
            bad += 1
            continue
        if isinstance(entry, dict):
            entries.append(entry)
        else:
            bad += 1
    return entries, bad


def event(entries, name):
    return next((entry for entry in entries if entry.get("event") == name), None)


def rises_after_a_fall(counts):
    """How often COUNTS goes up again after going down: each one is a flap."""
    flaps, fallen, previous = 0, False, None
    for count in counts:
        if previous is not None and count < previous:
            fallen = True
        elif previous is not None and count > previous and fallen:
            flaps += 1
            fallen = False
        previous = count
    return flaps


def judge_autoscale(entries):
    """One autoscale episode: dict(problems, up, down, peak)."""
    result = dict(problems=[], up=None, down=None, peak=None)
    problems = result["problems"]
    counts = [(entry["t"], entry["scheduled"]) for entry in entries
              if entry.get("sample") == "autoscale" and isinstance(entry.get("scheduled"), int)]
    if event(entries, "unreadable"):
        problems.append("the council's replicas for soak-autoscale couldn't be read before the burn")
        return result
    if event(entries, "not-at-min"):
        found = counts[0][1] if counts else "unknown"
        problems.append(f"soak-autoscale had {found} replicas before any load, not its minimum {AUTOSCALE_MIN}")
        return result
    refused = event(entries, "burn-refused")
    start = event(entries, "burn-start")
    if refused or not start:
        problems.append("the harness could not start the burn (`relish exec soak-autoscale touch /tmp/burn`)")
        return result
    started, burn_end = start["t"], start["t"] + BURN_SECONDS
    during = [(at, count) for at, count in counts if at >= started]
    if not during:
        problems.append("no sample of soak-autoscale's replicas after the burn started")
        return result
    result["peak"] = max(count for _, count in during)
    outside = sorted({count for _, count in during if not AUTOSCALE_MIN <= count <= AUTOSCALE_MAX})
    if outside:
        problems.append(f"replicas outside {AUTOSCALE_MIN}–{AUTOSCALE_MAX}: {outside}")
    gave_up = event(entries, "gave-up")
    up = next((at for at, count in during if count >= 2), None)
    if up is None or up - started > UP_SECONDS:
        if up is None and gave_up and gave_up["t"] - started < UP_SECONDS:
            problems.append(f"not scaled up when the slot ran out of time, {gave_up['t'] - started} s into the burn "
                            f"(peak {result['peak']})")
        else:
            problems.append(f"not scaled up within {UP_SECONDS} s of the burn's start (peak {result['peak']})")
        return result
    result["up"] = up - started
    down = next((at for at, count in during if at >= max(up, burn_end) and count == AUTOSCALE_MIN), None)
    if down is None and gave_up:
        problems.append(f"not back to {AUTOSCALE_MIN} when the slot ran out of time, "
                        f"{max(gave_up['t'] - burn_end, 0)} s after the burn's end (last {during[-1][1]})")
    elif down is None or down - burn_end > DOWN_SECONDS:
        last = during[-1][1]
        problems.append(f"not back to {AUTOSCALE_MIN} within {DOWN_SECONDS} s of the burn's end (last {last})")
    else:
        result["down"] = max(down - burn_end, 0)
    flaps = rises_after_a_fall([count for _, count in during])
    if flaps:
        problems.append(f"flapped: scaled up again {flaps} time(s) after scaling down, "
                        + " ".join(str(count) for _, count in during))
    return result


def judge_quota(entries):
    """One quota probe: dict(problems, blocked)."""
    result = dict(problems=[], blocked=None, kind=None)
    problems = result["problems"]
    applied, deleted = event(entries, "apply"), event(entries, "delete")
    if applied is None:
        problems.append("the probe never applied soak-quota-over")
        return result
    if applied.get("exit", 0) != 0:
        problems.append(f"`relish apply` refused soak-quota-over (exit {applied['exit']}); "
                        "an over-quota app is accepted and left unplaced")
    # Before and after the delete by place in the timeline: a sample can
    # share the delete's second.
    cut = entries.index(deleted) if deleted is not None else len(entries)
    quota = lambda part: [entry for entry in part  # noqa: E731
                          if entry.get("sample") == "quota" and not entry.get("unknown")]
    samples, before, after = quota(entries), quota(entries[:cut]), quota(entries[cut:])
    blocked = [entry for entry in before if entry["over"]["present"] and entry["over"]["blocked"]]
    if blocked:
        result["blocked"] = blocked[0]["t"] - applied["t"]
        result["kind"] = blocked[0]["over"]["blocked"]
    else:
        problems.append("soak-quota-over was never blocked by the quota")
    placed = [entry for entry in samples if entry["over"]["scheduled"] or entry["over"]["instances"]]
    if placed:
        worst = max(placed, key=lambda entry: (entry["over"]["instances"], entry["over"]["scheduled"] or 0))
        problems.append(f"soak-quota-over was placed despite the quota: {worst['over']['scheduled']} scheduled, "
                        f"{worst['over']['instances']} instance(s)")
    crowded = [entry["namespace_running"] for entry in samples if entry["namespace_running"] > QUOTA_MAX_REPLICAS]
    if crowded:
        problems.append(f"{max(crowded)} instances running in {QUOTA_NAMESPACE}, over its {QUOTA_MAX_REPLICAS}")
    idle = [entry for entry in before if not entry["fits"]["present"] or entry["fits"]["blocked"]
            or entry["fits"]["running"] < 1]
    if idle:
        fits = idle[0]["fits"]
        problems.append(f"soak-quota-fits, inside the quota, wasn't running during the probe "
                        f"(running {fits['running']}, blocked {fits['blocked']})")
    if deleted is None:
        problems.append("the probe never deleted soak-quota-over")
    elif deleted.get("exit", 0) != 0:
        problems.append(f"`relish delete soak-quota-over` failed (exit {deleted['exit']})")
    elif not after or after[-1]["over"]["present"] or after[-1]["over"]["instances"]:
        problems.append("soak-quota-over was still there after its delete")
    if not samples:
        problems.append("no sample of the quota's apps")
    return result


def judge_steady(apps, instances, episode, fault_window):
    """What holds at every settle and heavy check: (check, severity, detail)."""
    soft = "info" if fault_window else "fail"
    found = []
    autoscale = app_view(apps, instances, AUTOSCALE)
    scheduled = autoscale["scheduled"]
    if not autoscale["present"]:
        found.append(("capacity-autoscale", soft, "the council doesn't know soak-autoscale"))
    elif isinstance(scheduled, int):
        if not AUTOSCALE_MIN <= scheduled <= AUTOSCALE_MAX:
            found.append(("capacity-autoscale", "fail",
                          f"soak-autoscale holds {scheduled} replicas, outside {AUTOSCALE_MIN}–{AUTOSCALE_MAX}"))
        elif scheduled > AUTOSCALE_MIN and episode != "autoscale":
            found.append(("capacity-autoscale", soft, f"soak-autoscale holds {scheduled} replicas with no load"))
    fits = app_view(apps, instances, FITS)
    if not fits["present"] or fits["blocked"] or fits["running"] < 1:
        found.append(("capacity-quota", soft, "soak-quota-fits, inside the quota, isn't running "
                      f"(known {fits['present']}, blocked {fits['blocked']}, running {fits['running']})"))
    over = app_view(apps, instances, OVER)
    if over["scheduled"] or over["instances"]:
        found.append(("capacity-quota", "fail", f"soak-quota-over is placed despite the quota: "
                      f"{over['scheduled']} scheduled, {over['instances']} instance(s)"))
    elif over["present"] and episode != "quota":
        found.append(("capacity-quota", soft, "soak-quota-over is still there with no probe running"))
    running = namespace_running(instances, QUOTA_NAMESPACE)
    if running > QUOTA_MAX_REPLICAS:
        found.append(("capacity-quota", "fail",
                      f"{running} instances running in {QUOTA_NAMESPACE}, over its {QUOTA_MAX_REPLICAS}"))
    return found


def findings(state, snapshot, now, fault_window):
    result = []
    for path in sorted(Path(snapshot).glob("capacity-*.jsonl")):
        if path.name in state.setdefault("judged", []):
            continue
        state["judged"].append(path.name)
        entries, bad = parse_timeline(path.read_text())
        kind = "autoscale" if path.name.startswith("capacity-autoscale-") else "quota"
        if kind == "autoscale":
            verdict = judge_autoscale(entries)
            tally = state.setdefault("autoscale", dict(episodes=0, up=0, down=0, failed=0, up_seconds=[],
                                                       down_seconds=[]))
            tally["episodes"] += 1
            if verdict["up"] is not None:
                tally["up"] += 1
                tally["up_seconds"].append(verdict["up"])
            if verdict["down"] is not None:
                tally["down"] += 1
                tally["down_seconds"].append(verdict["down"])
        else:
            verdict = judge_quota(entries)
            tally = state.setdefault("quota", dict(probes=0, held=0, failed=0))
            tally["probes"] += 1
            if not verdict["problems"]:
                tally["held"] += 1
        if bad:
            verdict["problems"].append(f"{bad} line(s) of {path.name} weren't JSON")
        if verdict["problems"]:
            tally["failed"] += 1
        for problem in verdict["problems"]:
            result.append(sustained_check.finding(f"capacity-{kind}", "fail", f"{path.name}: {problem}"))

    meta = sustained_check.read_json(snapshot, "meta.json") or {}
    apps = sustained_check.read_json(snapshot, "capacity-apps.json")
    instances = sustained_check.read_json(snapshot, "status.json")
    if meta.get("kind") not in ("settle", "heavy") or not isinstance(apps, list) or not isinstance(instances, list):
        return result
    episode = (sustained_check.read(snapshot, "capacity-episode.txt") or "none").strip()
    steady = state.setdefault("steady", dict(checks=0, autoscale=0, quota=0))
    steady["checks"] += 1
    for check, severity, detail in judge_steady(apps, instances, episode, fault_window):
        if severity == "fail":
            steady[check.split("-", 1)[1]] += 1
        result.append(sustained_check.finding(check, severity, detail))
    return result


def owed(metadata):
    """(autoscale episodes, quota probes) a tier owes: a final's eight hourly
    cycles run eight of each, and owe half of them, so a slot or two a fault
    window skips doesn't count; other tiers owe what their first cycles run."""
    return (4, 4) if metadata.get("tier") == "final" else (1, 2)


def required(metadata):
    episodes, probes = owed(metadata)
    return {"feature:capacity:autoscale-up": episodes, "feature:capacity:autoscale-down": episodes,
            "feature:capacity:quota-probe": probes}


def seconds(values):
    return f"max {max(values)} s" if values else "none"


def gates(state, metadata, elapsed):
    episodes, probes = owed(metadata)
    autoscale = state.get("autoscale", dict(episodes=0, up=0, down=0, failed=0, up_seconds=[], down_seconds=[]))
    quota = state.get("quota", dict(probes=0, held=0, failed=0))
    steady = state.get("steady", dict(checks=0, autoscale=0, quota=0))
    verdict = lambda ok: "PASS" if ok else "FAIL"  # noqa: E731
    return [
        dict(feature="Autoscaling",
             check=f"up within {UP_SECONDS} s of a CPU burn, back to {AUTOSCALE_MIN} within {DOWN_SECONDS} s "
                   f"after it, within {AUTOSCALE_MIN}–{AUTOSCALE_MAX}, no flapping",
             observed=f"{autoscale['up']} up ({seconds(autoscale['up_seconds'])}), {autoscale['down']} down "
                      f"({seconds(autoscale['down_seconds'])}), {autoscale['failed']} failed of "
                      f"{autoscale['episodes']}",
             required=f"≥ {episodes} each, 0 failed",
             verdict=verdict(autoscale["up"] >= episodes and autoscale["down"] >= episodes
                             and autoscale["failed"] == 0)),
        dict(feature="Autoscaling", check="at its minimum with no load, within its bounds, at every check",
             observed=f"{steady['autoscale']} violations in {steady['checks']} checks",
             required="0, ≥ 1 check", verdict=verdict(steady["autoscale"] == 0 and steady["checks"] >= 1)),
        dict(feature="Namespace quotas",
             check="an over-quota app accepted, blocked and never placed; the in-quota app running",
             observed=f"{quota['held']} of {quota['probes']} probes held",
             required=f"≥ {probes}, 0 failed",
             verdict=verdict(quota["held"] >= probes and quota["failed"] == 0)),
        dict(feature="Namespace quotas",
             check="in-quota app running, nothing over quota placed, at every check",
             observed=f"{steady['quota']} violations in {steady['checks']} checks",
             required="0, ≥ 1 check", verdict=verdict(steady["quota"] == 0 and steady["checks"] >= 1)),
    ]


if __name__ == "__main__":
    if len(sys.argv) != 6 or sys.argv[1] != "sample" or sys.argv[2] not in ("autoscale", "quota"):
        sys.exit("usage: capacity.py sample autoscale|quota TIMELINE DIAGNOSTICS INSTANCES")
    sample(*sys.argv[2:])
