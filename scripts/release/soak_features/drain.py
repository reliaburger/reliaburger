"""The drain fault kind's checks (#661, #656; the 0.4.1 plan's "Move and
drain fault kinds" lane).

sustained/features/drain.sh drains one node a cycle through the real
planner, outside the other fault windows, waits until nothing that moves is
left, uncordons it, and collects at every settle and heavy check:

  drain-drains.txt   one line per drain:
                     `EPOCH drain node=NODE done=S uncordoned=S left=WHAT
                     dips=APP:LOW/BEFORE,...|none ok|fail DETAIL`

From them it proves, for the features page's "Cordon, drain and moving
workloads" row: every drain finishes (nothing left moving, stopping or held
within its budget), no app's ready instances fall below the count it had
before the drain (the planner surges before it stops), and uncordon ends
the drain. The drain promises each app its replica count less its
`max_unavailable`; no soak app sets that, so it's 0 and the count before is
the promise. An app that sets it would need its own budget read here.

The lane is new in 0.4.1, so it starts on probation, as 0.3.6's and 0.4.0's
new checks did (maintainer decision, 5 December 2026): a failure is recorded
and the run doesn't fail on it. The plan's question 11 recommends the
headline's checks gate the release; take PROBATION off once the first fast
pass has measured each node's low point during a drain.
"""
import re

import sustained_check

PROBATION = True

DRAIN = re.compile(
    r"(\d+) drain node=(\S+) done=(\S+) uncordoned=(\S+) left=(\S+) dips=(\S+) (ok|fail) (.*)$")


def bump(state, key, by=1):
    state[key] = state.get(key, 0) + by


def judge_drains(state, text):
    """Each drain drain.sh recorded, once."""
    found = []
    seen = state.setdefault("drains_seen", [])
    for line in (text or "").splitlines():
        match = DRAIN.match(line.strip())
        if not match:
            continue
        at, node, done, uncordoned, left, dips, verdict, detail = match.groups()
        key = f"{at}|{node}"
        if key in seen:
            continue
        seen.append(key)
        if dips != "none":
            bump(state, "dips", len(dips.split(",")))
        if verdict == "ok" and dips == "none":
            bump(state, "drains_ok")
            if done.isdigit():
                state["done_max"] = max(state.get("done_max", 0), int(done))
            continue
        bump(state, "drains_failed")
        found.append(sustained_check.finding(
            "drain", "fail",
            f"done {done} s, uncordoned {uncordoned} s, left {left}, dips {dips}: {detail}", node))
    return found


def findings(state, snapshot, now, fault_window):
    return judge_drains(state, sustained_check.read(snapshot, "drain-drains.txt"))


def drains_owed(metadata):
    """The drains a run owes: one a cycle, less the cycles whose node may be
    down, so half the cycles a final or compressed run has."""
    if metadata.get("tier") == "final":
        cycles = 8
    elif metadata.get("schedule") == "compressed":
        cycles = 4
    else:
        cycles = max(int(metadata.get("duration_target") or 0) // 3600, 1)
    return max(cycles // 2, 1)


def required(metadata):
    return {"feature:drain:drain": drains_owed(metadata)}


def gates(state, metadata, elapsed):
    owed = drains_owed(metadata)
    get = state.get
    return [dict(
        feature="Cordon, drain and moving workloads",
        check="each drain finishes through the planner with no app below its ready count, and uncordon ends it",
        observed=f"{get('drains_ok', 0)} drains, {get('drains_failed', 0)} failed, {get('dips', 0)} dips; "
                 f"slowest {get('done_max', '-')} s",
        required=f"≥ {owed}, 0 failed, 0 dips",
        verdict="PASS" if get("drains_ok", 0) >= owed and not get("drains_failed") and not get("dips") else "FAIL")]
