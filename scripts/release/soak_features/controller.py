"""The controllers feature's checks (the soak coverage plan's chunk O,
#2646): your own controller, while the soak's faults run.

The harness side is sustained/features/controller.sh, and the controller
itself scripts/release/soak_controller.py, a host `script` app (soak-
controller in soak-ctl) with a deployer token scoped to its namespace. It
keeps soak-owned at the replica count the harness writes each cycle,
applying it with `owner = "soak-controller"`. Each check brings:

  controller-actions.jsonl  the harness's steps: `initial` (the first
                            convergence), `scale` (a new count; `seconds`
                            until the cluster ran it, None if never), and
                            `owner` (an apply of soak-owned without the owner,
                            which must be skipped and change nothing)
  controller-log.jsonl      the controller's own lines since the last check,
                            from whichever node it ran on: stream-open,
                            stream-closed, alive (with `stream`), applied ...
  controller-kills.jsonl    the leader kills the harness made since then

The stream must be open again within RESUME_LIMIT seconds of every leader
kill, and stay open: some moment in that time, a line of the controller's
(stream-open, or an alive line, one a minute, that finds it open) must be
followed by RESUME_SETTLE seconds with the stream still open, as a later line
from the same process shows. A drop after that belongs to whatever fault
came next, not to the kill (#3220).

Run as a script, it's the harness's helper: `converged` judges whether the
cluster runs soak-owned at a count, owned by the controller; `pull` keeps a
node's new controller lines.
"""
import argparse
import json
import sys
from pathlib import Path

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import sustained_check  # noqa: E402

# Every check here is new in 0.4.1's gate (question 11 of the 0.4.1 plan).
PROBATION = True

NAME = "soak-controller"
NAMESPACE = "soak-ctl"
APP = "soak-owned"
LIMIT = 120
INITIAL_LIMIT = 300
RESUME_LIMIT = 120
# How long a stream must stay open to count as open again: a line right
# after a kill may predate the drop it causes, and a Bun that restarts every
# two seconds lets a stream open for a moment each time.
RESUME_SETTLE = 30
# A kill no line has spoken for by then is left unjudged.
JUDGE_BY = 1800
RECORDS_KEPT = 2000
ACTIONS_KEPT = 80


def need(metadata):
    return 4 if metadata.get("tier") == "final" else 1


def need_owner(metadata):
    """The owner check runs in cycles 0, 3 and 6."""
    return {"final": 2, "fast": 1}.get(metadata.get("tier"), 0)


def required(metadata):
    items = {"feature:controller:scale": need(metadata)}
    if need_owner(metadata):
        items["feature:controller:owner"] = need_owner(metadata)
    return items


# --- the harness's helper ---------------------------------------------------------

def owned_entry(apps):
    return next((app for app in apps or () if isinstance(app, dict) and app.get("app") == APP
                 and app.get("namespace") == NAMESPACE), None)


def converged(apps, instances, want):
    """(True, reason) when the cluster wants soak-owned at WANT, owned by the
    controller, and exactly WANT of its instances are ready."""
    if not isinstance(apps, list):
        return False, "no desired-apps answer"
    entry = owned_entry(apps)
    if entry is None:
        return False, f"{APP} isn't declared"
    if entry.get("owner") != NAME:
        return False, f"{APP} is owned by {entry.get('owner')!r}, not {NAME}"
    if entry.get("desired_replicas") != want:
        return False, f"{APP} wants {entry.get('desired_replicas')}, not {want}"
    ready = sum(1 for row in instances or () if isinstance(row, dict) and row.get("app_name") == APP
                and row.get("namespace") == NAMESPACE and row.get("state") == "ready")
    if ready != want:
        return False, f"{APP} has {ready} ready instance(s), want {want}"
    return True, f"{APP} at {want}, owned by {NAME}"


def pull(raw, node, offset):
    """(lines with `node` added, the next offset) from a node's answer: the
    offset it read from on the first line, then the log's bytes from there.
    A torn last line waits for the next pull."""
    head, _, data = raw.partition(b"\n")
    try:
        start = int(head.strip() or b"0")
    except ValueError:
        return [], offset
    whole = data[:data.rfind(b"\n") + 1]
    lines = []
    for line in whole.splitlines():
        try:
            record = json.loads(line)
        except ValueError:
            continue
        if isinstance(record, dict):
            lines.append(dict(record, node=node))
    return lines, start + len(whole)


# --- findings ----------------------------------------------------------------------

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


def limit_for(kind):
    return INITIAL_LIMIT if kind == "initial" else LIMIT


def action_findings(state, action):
    actions = state.setdefault("actions", [])
    if any(known.get("id") == action.get("id") for known in actions):
        return []
    kind, seconds = action.get("kind"), action.get("seconds")
    slow = isinstance(seconds, (int, float)) and seconds > limit_for(kind)
    clean = action.get("outcome") == "ok" and not slow
    actions.append(dict(id=action.get("id"), kind=kind, seconds=seconds, want=action.get("want"), clean=clean))
    del actions[:-ACTIONS_KEPT]
    if clean:
        return []
    what = {"initial": "the first convergence", "scale": f"{APP} to {action.get('want')}",
            "owner": f"an apply of {APP} without its owner"}.get(kind, kind)
    detail = action.get("detail") or (f"took {seconds} s, over {limit_for(kind)} s" if slow else "failed")
    return [sustained_check.finding("controller", "fail", f"{what} ({action.get('id')}): {detail}", APP)]


def opens(record):
    """Whether RECORD says its process's stream is open."""
    return record.get("kind") == "stream-open" or (record.get("kind") == "alive" and record.get("stream") is True)


def stayed_open(later, opened):
    """Whether the stream OPENED found open stayed open RESUME_SETTLE seconds,
    from its process's LATER lines: True, False, or None while they can't say."""
    since = opened.get("ts", 0)
    for record in later:
        if record.get("pid") != opened.get("pid"):
            continue
        ts = record.get("ts", 0)
        if record.get("kind") in ("stream-closed", "stopped"):
            return ts >= since + RESUME_SETTLE
        if record.get("kind") == "alive" and record.get("stream") is False:
            return False
        if opens(record) and ts >= since + RESUME_SETTLE:
            return True
    return None


def resumed_after(records, kill):
    """Whether the stream was open again, and stayed open, within
    RESUME_LIMIT seconds of KILL: True, False, or None while it can't be told."""
    start, end = kill["ts"], kill["ts"] + RESUME_LIMIT
    undecided = False
    for index, record in enumerate(records):
        if not start <= record.get("ts", 0) <= end or not opens(record):
            continue
        held = stayed_open(records[index + 1:], record)
        if held:
            return True
        undecided = undecided or held is None
    return None if undecided else False


def judge_kills(state, now):
    """Judge each pending kill the controller's lines can speak for."""
    found = []
    records = state.get("records", [])
    latest = max((record.get("ts", 0) for record in records), default=0)
    pending = []
    for kill in state.get("kills", []):
        resumed = resumed_after(records, kill)
        if resumed:
            state["resumed"] = state.get("resumed", 0) + 1
        elif resumed is False and latest > kill["ts"] + RESUME_LIMIT:
            state["not_resumed"] = state.get("not_resumed", 0) + 1
            found.append(sustained_check.finding(
                "controller-stream", "fail",
                f"the controller's event stream wasn't open {RESUME_LIMIT} s after the leader kill on "
                f"{kill.get('target') or 'a node'} at {kill['ts']:.0f}", NAME))
        elif now > kill["ts"] + JUDGE_BY:
            state["unjudged"] = state.get("unjudged", 0) + 1
        else:
            pending.append(kill)
    state["kills"] = pending
    return found


def stream_record(state, record):
    """Count drops and the longest time from a drop to the next open."""
    if record.get("kind") == "stream-closed":
        state["drops"] = state.get("drops", 0) + 1
        state["closed_at"] = record.get("ts")
    elif record.get("kind") == "stream-open" and state.get("closed_at") is not None:
        gap = record.get("ts", 0) - state.pop("closed_at")
        state["longest_gap"] = max(state.get("longest_gap", 0), round(gap, 1))


def findings(state, snapshot, now, fault_window):
    found = []
    for action in json_lines(snapshot, "controller-actions.jsonl"):
        found += action_findings(state, action)
    records = state.setdefault("records", [])
    for record in sorted(json_lines(snapshot, "controller-log.jsonl"), key=lambda item: item.get("ts", 0)):
        records.append({key: record.get(key) for key in ("ts", "kind", "stream", "node", "pid")})
        stream_record(state, record)
        if record.get("kind") == "error":
            state["errors"] = state.get("errors", 0) + 1
    records.sort(key=lambda item: item.get("ts") or 0)
    del records[:-RECORDS_KEPT]
    for kill in json_lines(snapshot, "controller-kills.jsonl"):
        if isinstance(kill.get("ts"), (int, float)):
            state.setdefault("kills", []).append(dict(ts=kill["ts"], target=kill.get("target")))
            state["kills_seen"] = state.get("kills_seen", 0) + 1
    found += judge_kills(state, now)
    return found


# --- the record ----------------------------------------------------------------------

def gates(state, metadata, elapsed):
    actions = state.get("actions", [])
    scales = [action for action in actions if action.get("kind") == "scale"]
    clean = [action for action in scales if action.get("clean")]
    slowest = max((action["seconds"] for action in clean if isinstance(action.get("seconds"), (int, float))),
                  default=0)
    owners = [action for action in actions if action.get("kind") == "owner"]
    owners_clean = [action for action in owners if action.get("clean")]
    resumed, failed = state.get("resumed", 0), state.get("not_resumed", 0)
    unjudged, pending = state.get("unjudged", 0), len(state.get("kills", []))
    count, count_owner = need(metadata), need_owner(metadata)
    return [
        dict(feature="Your own controllers",
             check=f"soak-owned follows the count the harness sets, owned by the controller, within {LIMIT} s",
             observed=f"{len(clean)} of {len(scales)} changes, slowest {slowest:g} s",
             required=f"≥ {count}, every change",
             verdict="PASS" if len(clean) >= count and len(clean) == len(scales) else "FAIL"),
        dict(feature="Your own controllers", check="an apply without the owner leaves soak-owned alone",
             observed=f"{len(owners_clean)} of {len(owners)} applies skipped",
             required=f"≥ {count_owner}, every one",
             verdict="PASS" if len(owners_clean) >= count_owner and len(owners_clean) == len(owners) else "FAIL"),
        dict(feature="Your own controllers",
             check=f"the controller's event stream is open within {RESUME_LIMIT} s of every leader kill",
             observed=f"{resumed} of {resumed + failed} leader kills ({unjudged + pending} unjudged); "
                      f"{state.get('drops', 0)} drops, the longest {state.get('longest_gap', 0):g} s",
             required=f"≥ {count}, every one judged",
             verdict="PASS" if resumed >= count and not failed else "FAIL"),
    ]


# --- command line --------------------------------------------------------------------

def load(path):
    try:
        text = Path(path).read_text()
        return json.loads(text) if text.strip() else None
    except (OSError, ValueError):
        return None


def main(argv=None):
    parser = argparse.ArgumentParser(description="the controllers soak feature's helper")
    commands = parser.add_subparsers(dest="command", required=True)
    judge = commands.add_parser("converged", help="exit 0 when soak-owned runs at --want, owned by the controller")
    judge.add_argument("--apps", required=True)
    judge.add_argument("--instances", required=True)
    judge.add_argument("--want", type=int, required=True)
    take = commands.add_parser("pull", help="append a node's new controller lines to --out")
    take.add_argument("--raw", required=True)
    take.add_argument("--node", required=True)
    take.add_argument("--offset-file", required=True)
    take.add_argument("--out", required=True)
    args = parser.parse_args(argv)
    if args.command == "converged":
        instances = load(args.instances)
        done, reason = converged(load(args.apps), instances if isinstance(instances, list) else [], args.want)
        print(reason)
        return 0 if done else 1
    offset_path = Path(args.offset_file)
    try:
        offset = int(offset_path.read_text().strip())
    except (OSError, ValueError):
        offset = 0
    lines, offset = pull(Path(args.raw).read_bytes(), args.node, offset)
    if lines:
        with open(args.out, "a") as out:
            out.write("".join(json.dumps(line, sort_keys=True) + "\n" for line in lines))
    offset_path.write_text(f"{offset}\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
