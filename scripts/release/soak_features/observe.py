"""The `observe` soak feature's checks (the soak coverage plan's chunk F):
the pull-through cache, the event stream, and alerts with their webhooks.

The harness side is sustained/features/observe.{toml,sh}; the receiver is
scripts/release/soak_alert_receiver.py. Each check reads files the collect
hook writes into a snapshot:

  observe-expected-images.txt   every digest-pinned upstream image the soak
                                applies, one a line (heavy)
  observe-images-NODE.json      NODE's `/v1/images` (heavy)
  observe-action.json           the harness action this settle follows, and
                                the event it should have left (settle, heavy)
  observe-events.json           `relish events -o json` for that action
  observe-definitions.json      `/v1/jobs/definitions`, for the failing
                                fixture's run history (heavy)
  observe-alerts-NODE.jsonl     NODE's receiver log (heavy)

Every check is new in 0.4.0's gate, so the feature is on probation: a failure
is recorded and the feature stays Beta, but the run doesn't fail."""
from pathlib import Path
import re

import soak_alert_receiver as receiver
import sustained_check

PROBATION = True

# The cache keeps an upstream image's whole index, and the layers of each
# platform a node pulled (docs/manual/11_images-and-volumes.md). A node must
# hold its own platform's layers; the others may be index entries only.
# The job that fails on purpose (sustained/features/observe.toml) and its
# schedule's period.
FIXTURE = "soak-observe-fail"
FIXTURE_PERIOD = 900
# A failed run's job_run_failed must arrive this soon after the run ends.
ALERT_BOUND = 300
# A missing alert counts against the run only once this long has passed, so
# a receiver that was down at one check is read again at a later one.
ALERT_JUDGE_AFTER = 2 * ALERT_BOUND
# A run that ended this close to a fault window may lose its alert by design:
# a new leader doesn't announce runs that finished before it took over
# (docs/manual/14_batch-jobs.md).
WINDOW_MARGIN = 120
# Fault windows closer together than this are kept as one.
WINDOW_JOIN = 60
# How far before the harness's own event an action's cluster event may be
# stamped: `relish fault` answers before the harness records it.
EVENT_SLACK = 120
FAILED_STATUSES = ("Failed", "CompletedWithFailures")
UPSTREAM = re.compile(r"^(?P<repository>[a-z0-9.-]+\.[a-z]+(?::\d+)?/[A-Za-z0-9._/-]+)@(?P<digest>sha256:[0-9a-f]{64})$")


def findings(state, snapshot, now, fault_window):
    snapshot = Path(snapshot)
    record_window(state, now, fault_window)
    result = []
    result += cache_findings(state, snapshot, fault_window)
    events_seen(state, snapshot)
    result += alert_findings(state, snapshot, now)
    return result


def gates(state, metadata, elapsed):
    return [cache_gate(state), events_gate(state)] + alert_gates(state, elapsed, metadata)


# --- fault windows -------------------------------------------------------------

def record_window(state, now, fault_window):
    """Keep when the checks saw a fault window open, as [start, end] spans."""
    if not fault_window:
        return
    spans = state.setdefault("windows", [])
    if spans and now - spans[-1][1] <= WINDOW_JOIN:
        spans[-1][1] = max(spans[-1][1], now)
    else:
        spans.append([now, now])


def near_window(state, when):
    return any(start - WINDOW_MARGIN <= when <= end + WINDOW_MARGIN for start, end in state.get("windows", []))


# --- the pull-through cache ----------------------------------------------------

def expected_images(text):
    """(repository, digest) for each digest-pinned upstream image in TEXT."""
    images = set()
    for line in (text or "").splitlines():
        match = UPSTREAM.match(line.strip())
        if match:
            images.add((match.group("repository"), match.group("digest")))
    return sorted(images)


def os_and_architecture(platform):
    """`linux/arm64/v8` is `linux/arm64`: the variant doesn't change what a
    node of that architecture pulls."""
    return "/".join(str(platform or "").split("/")[:2])


def cached(listing, repository, digest, platform=None):
    """What's missing of REPOSITORY@DIGEST in a `/v1/images` LISTING for a
    node that pulls PLATFORM (any platform when unknown), or None."""
    images = listing.get("images") if isinstance(listing, dict) else None
    if not isinstance(images, list):
        return "no image listing"
    for image in images:
        if not isinstance(image, dict) or image.get("repository") != "cache/" + repository or image.get("digest") != digest:
            continue
        entries = [entry for entry in image.get("platforms") or () if isinstance(entry, dict)]
        if not entries:
            # A single-platform image has no `platforms`: its own layers count.
            return None if image.get("layers") else "no layers"
        held = {os_and_architecture(entry.get("platform")) for entry in entries if entry.get("layers")}
        if platform:
            return None if platform in held else f"no {platform} layers"
        return None if held else "no platform's layers"
    return "not cached"


def cache_findings(state, snapshot, fault_window):
    expected = expected_images(sustained_check.read(snapshot, "observe-expected-images.txt"))
    listings = {path.name[len("observe-images-"):-len(".json")]: path for path in sorted(snapshot.glob("observe-images-*.json"))}
    if not expected or not listings:
        return []
    own = state.setdefault("cache", {})
    own["checks"] = own.get("checks", 0) + 1
    problems = []
    whole = 0
    for repository, digest in expected:
        lacking = []
        for node, path in listings.items():
            listing = sustained_check.read_json(snapshot, path.name)
            platform = (sustained_check.read(snapshot, f"observe-platform-{node}.txt") or "").strip() or None
            reason = cached(listing, repository, digest, platform)
            if reason:
                lacking.append(f"{node}: {reason}")
        if lacking:
            problems.append(f"{repository}@{digest[:19]}… {'; '.join(lacking)}")
        else:
            whole += 1
    own["last"] = dict(expected=len(expected), cached=whole, nodes=len(listings))
    if not problems:
        own["whole"] = own.get("whole", 0) + 1
        return []
    own["missing"] = problems[:5]
    if not fault_window:
        own["failed"] = own.get("failed", 0) + 1
    return [sustained_check.finding("observe-cache", "info" if fault_window else "fail", problem)
            for problem in problems]


def cache_gate(state):
    own = state.get("cache", {})
    last = own.get("last")
    row = dict(feature="Pull-through cache", check="every upstream soak image cached, with each node's platform, on every node",
               required="all, at every check outside a fault window")
    if not last:
        return dict(row, observed="never checked", verdict="FAIL")
    observed = (f"{last['cached']} of {last['expected']} on {last['nodes']} nodes at the last check; "
                f"{own.get('failed', 0)} of {own.get('checks', 0)} checks short outside a window")
    ok = last["cached"] == last["expected"] and not own.get("failed")
    return dict(row, observed=observed, verdict="PASS" if ok else "FAIL")


# --- events ----------------------------------------------------------------------

def event_lower_bound(action):
    """The earliest an action's cluster event may be stamped."""
    lower = action.get("ts", 0) - EVENT_SLACK
    match = re.search(r"kill after (\d+) s", action.get("detail") or "")
    if match:
        # The deploy-kill applies first, waits, then kills and records.
        lower -= int(match.group(1))
    return lower


def event_matches(action, answer):
    """Whether ANSWER, `relish events -o json`, shows what ACTION should have left."""
    if not isinstance(answer, dict) or not isinstance(answer.get("events"), list):
        return False
    expect = action.get("expect") or {}
    if expect.get("members"):
        # Nothing names a Bun restart or a node's return; every member
        # answering the merged listing is what the stream can show.
        return not answer.get("warnings")
    lower = event_lower_bound(action)
    for event in answer["events"]:
        if not isinstance(event, dict) or event.get("kind") != expect.get("kind") or event.get("app") != expect.get("app"):
            continue
        if not isinstance(event.get("timestamp"), (int, float)) or event["timestamp"] < lower:
            continue
        fault_type = expect.get("fault_type")
        if fault_type and (event.get("details") or {}).get("fault_type") != fault_type:
            continue
        return True
    return False


def events_seen(state, snapshot):
    action = sustained_check.read_json(snapshot, "observe-action.json")
    if not isinstance(action, dict) or "phase" not in action:
        return
    answer = sustained_check.read_json(snapshot, "observe-events.json")
    key = f"{action.get('ts')}:{action['phase']}"
    own = state.setdefault("events", {}).setdefault(key, dict(phase=action["phase"], ts=action.get("ts"),
                                                               expect=action.get("expect"), tries=0, matched=False))
    own["tries"] += 1
    if not own["matched"] and event_matches(action, answer):
        own["matched"] = True


def events_gate(state):
    actions = list(state.get("events", {}).values())
    matched = [action for action in actions if action["matched"]]
    missed = [action for action in actions if not action["matched"]]
    observed = f"{len(matched)} of {len(actions)}"
    if missed:
        observed += "; missing: " + ", ".join(f"{action['phase']} at {action['ts']}" for action in missed[:5])
    return dict(feature="Events", check="every harness fault, deploy and Bun restart appears in relish events",
                observed=observed, required="all", verdict="PASS" if actions and not missed else "FAIL")


# --- alerts and webhooks ---------------------------------------------------------

def compact(entry):
    """What the checks keep of one receiver record."""
    kept = {key: entry.get(key) for key in ("received", "peer", "valid", "signed")}
    alert = receiver.alert_of(entry)
    if alert is not None:
        kept.update(name=alert[0], status=alert[1], labels=alert[2], timestamp=alert[3])
    return kept


def restore(kept):
    """A kept record in the receiver's own shape, for its functions."""
    entry = {key: kept.get(key) for key in ("received", "peer", "valid", "signed")}
    if "name" in kept:
        entry["payload"] = dict(timestamp=kept["timestamp"],
                                alert=dict(name=kept["name"], status=kept["status"], labels=kept["labels"]))
    return entry


def failed_runs(definitions):
    """{run: finished} for each run of FIXTURE that failed, from `/v1/jobs/definitions`."""
    rows = definitions.get("definitions") if isinstance(definitions, dict) else None
    runs = {}
    for definition in rows if isinstance(rows, list) else ():
        if not isinstance(definition, dict) or definition.get("name") != FIXTURE or definition.get("namespace", "default") != "default":
            continue
        for outcome in definition.get("history") or ():
            if isinstance(outcome, dict) and (outcome.get("status") in FAILED_STATUSES or outcome.get("failed")):
                runs[str(outcome.get("run"))] = outcome.get("finished_at_epoch_secs") or 0
    return runs


def job_alerts(logs):
    """{run: first arrival} of the fixture's job_run_failed deliveries."""
    arrivals = {}
    for records in logs.values():
        for entry in records:
            alert = receiver.alert_of(entry)
            if alert is None or alert[0] != "job_run_failed" or alert[2].get("job") != FIXTURE:
                continue
            run = str(alert[2].get("run"))
            arrivals[run] = min(arrivals.get(run, entry["received"]), entry["received"])
    return arrivals


def alert_findings(state, snapshot, now):
    own = state.setdefault("alerts", {})
    logs = own.setdefault("records", {})
    read = False
    for path in sorted(snapshot.glob("observe-alerts-*.jsonl")):
        node = path.name[len("observe-alerts-"):-len(".jsonl")]
        records = [compact(entry) for entry in receiver.parse_log(path.read_text())]
        # A log only grows; a shorter read is a node that lost its tail.
        if len(records) >= len(logs.get(node, [])):
            logs[node] = records
        read = True
    runs = own.setdefault("runs", {})
    runs.update(failed_runs(sustained_check.read_json(snapshot, "observe-definitions.json")))
    if not read:
        return []
    restored = {node: [restore(kept) for kept in records] for node, records in logs.items()}
    result = []
    reported = own.setdefault("reported", [])
    bad = [kept for records in logs.values() for kept in records if not kept.get("valid")]
    for kept in bad:
        key = f"bad:{kept.get('peer')}:{kept.get('received')}"
        if key not in reported:
            reported.append(key)
            unsigned = "unsigned" if not kept.get("signed") else "a signature that doesn't verify"
            result.append(sustained_check.finding("observe-alerts", "fail", f"a delivery from {kept.get('peer')} with {unsigned}"))
    arrivals = job_alerts(restored)
    alerted, late, missing, excused, pending, slowest = 0, [], [], [], [], 0
    for run, finished in sorted(runs.items()):
        if not finished:
            continue
        arrival = arrivals.get(run)
        if arrival is not None and arrival - finished <= ALERT_BOUND:
            alerted += 1
            slowest = max(slowest, round(arrival - finished))
            continue
        if arrival is None and now - finished < ALERT_JUDGE_AFTER:
            pending.append(run)
            continue
        if near_window(state, finished):
            excused.append(run)
            continue
        (late if arrival is not None else missing).append(run)
        key = f"run:{run}"
        if key not in reported:
            reported.append(key)
            detail = (f"run {run} of {FIXTURE} failed at {finished}; its job_run_failed arrived "
                      f"{round(arrival - finished)} s later" if arrival is not None else
                      f"run {run} of {FIXTURE} failed at {finished}; no job_run_failed reached any receiver")
            result.append(sustained_check.finding("observe-alerts", "fail", detail))
    changes = receiver.transitions(restored)
    firings = sum(1 for key, steps in changes.items() if key[1] not in receiver.JOB_ALERTS
                  for step in steps if step[1] == "firing")
    own["summary"] = dict(deliveries=sum(len(records) for records in logs.values()), bad=len(bad),
                          owed=len(runs), alerted=alerted, late=late, missing=missing, excused=excused, pending=pending,
                          slowest=slowest, firings=firings,
                          unresolved=[f"{name} from {sender}" for sender, name, _ in receiver.unresolved(restored)])
    return result


def alert_gates(state, elapsed, metadata=None):
    summary = state.get("alerts", {}).get("summary") or {}
    floor = max(1, int(elapsed // FIXTURE_PERIOD) // 2)
    feature = "Alerts and webhooks"
    deliveries, bad = summary.get("deliveries", 0), summary.get("bad", 0)
    owed, alerted = summary.get("owed", 0), summary.get("alerted", 0)
    late, missing, excused = summary.get("late", []), summary.get("missing", []), summary.get("excused", [])
    runs_observed = f"{alerted} of {owed} failed runs, slowest {summary.get('slowest', 0)} s"
    if excused:
        runs_observed += f"; {len(excused)} excused by a fault window"
    if summary.get("pending"):
        runs_observed += f"; {len(summary['pending'])} too recent to judge"
    if late or missing:
        runs_observed += f"; late {', '.join(late) or 'none'}; missing {', '.join(missing) or 'none'}"
    unresolved = summary.get("unresolved", [])
    resolved_observed = f"{summary.get('firings', 0)} firings, {len(unresolved)} unresolved"
    if unresolved:
        resolved_observed += ": " + ", ".join(unresolved[:5])
    # The node alerts (cpu_throttle, memory_high) fire under the job
    # campaign's load, and the last heavy check waits for their resolves once
    # the campaign drains (observe_wait_resolved). A run that stopped before
    # the drain never had that wait.
    if unresolved and not (metadata or {}).get("job_stop_at"):
        resolved_observed += "; the run stopped before the job campaign drained, so the wait for resolves never ran"
    return [
        dict(feature=feature, check="every delivery HMAC-signed and verified",
             observed=f"{deliveries} deliveries, {bad} bad", required="≥ 1, 0 bad",
             verdict="PASS" if deliveries and not bad else "FAIL"),
        dict(feature=feature, check=f"every failed {FIXTURE} run alerted within {ALERT_BOUND} s",
             observed=runs_observed, required=f"all, and ≥ {floor} runs",
             verdict="PASS" if owed >= floor and not late and not missing else "FAIL"),
        dict(feature=feature, check="every firing metric alert resolved by the end",
             observed=resolved_observed, required="0 unresolved",
             verdict="PASS" if summary and not unresolved else "FAIL"),
    ]
