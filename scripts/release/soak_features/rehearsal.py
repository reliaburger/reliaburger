"""The recovery rehearsal lane's checks (#632, the 0.4.2 plan's
"Rehearsal" lane): a rehearsal of the soak's volume app from its newest
sealed archive passes, cleans up, starts from a recent recovery point and
leaves production alone.

sustained/features/rehearsal.sh runs soak-vault (a sequence file on a
managed volume, pinned to node 1, whose snapshots go to an S3 bucket on the
Mac's SeaweedFS, the s3 feature's server) and, on cycles 2, 6, ...,
`relish snapshot rehearse soak-vault --from s3://soak-volumes/volumes
--validate ...` from the Mac: the copy restores the newest archive into a
leased `rbtest-*` namespace on whichever node takes it, with egress denied,
and the validation checks the sequence file is whole. Each rehearsal is one
JSON line in rehearsal-runs.jsonl:

  {"t", "cycle", "exit", "record" (the RehearsalRecord `-o json` printed,
   None if it printed none), "error" (stderr's last line), "before" and
   "after" (production's instance and line count, read just before and
   after), "point_bound" (seconds)}

and every settle and heavy check brings rehearsal-list.json (`GET
/v1/rehearsals`), where a rehearsal still running after its lease ran out
is abandoned: cleanup never confirmed. Heavy checks also bring
rehearsal-store.json (`relish snapshot list soak-vault --from STORE`): node
1's archives go to the bucket, where the core's archive checks don't look,
so this lane fails a store with no readable archive an hour on.

The schedule is the harness's, not a cron job: the manual's cron example
needs a relish image and a deployer token in a job, and it runs the same
API call. New in 0.4.2's gate, so on probation; a candidate without `relish
snapshot rehearse` (0.4.2 group 5), or a run without the s3 feature's
object store, drops the lane at setup with that reason.
"""
import json

import sustained_check

PROBATION = True

WTF_RESOURCES = ("app.soak-vault/default",)

# The snapshot interval the soak sets ([storage.snapshots] interval_secs in
# qualify-sustained.sh): the newest archive is at most one interval and an
# upload old when a rehearsal starts. Twice the interval and five minutes is
# the bound.
SNAPSHOT_INTERVAL = {"compressed": 120, "full": 900}
# Node 1 uploads soak-vault's archives to the bucket, not to the soak's
# directory, so the core's archive checks don't see them: this lane lists
# the store at every heavy check, and an hour of listings with no readable
# archive fails, as the core's `snapshot-none` does for a directory.
STORE_EMPTY_AFTER = 3600
# A rehearsal record still running this long after its lease ran out is
# abandoned (src/rehearsal: readers mark it so after 30 s).
ABANDONED_AFTER = 30


def bump(state, key, by=1):
    state[key] = state.get(key, 0) + by


def point_bound(schedule):
    return 2 * SNAPSHOT_INTERVAL.get(schedule, SNAPSHOT_INTERVAL["full"]) + 300


def recovery_point(record):
    """(point_ms, age_s) of a rehearsal: its oldest archive, against when it
    started; (None, None) without archives."""
    taken = [archive.get("taken_at_unix_ms") for archive in record.get("archives") or ()
             if isinstance(archive, dict) and isinstance(archive.get("taken_at_unix_ms"), int)]
    started = record.get("started_at_unix_ms")
    if not taken or not isinstance(started, int):
        return None, None
    point = min(taken)
    return point, (started - point) // 1000


def run_problems(run):
    """Everything wrong with one rehearsal, as sentences."""
    record = run.get("record")
    if not isinstance(record, dict):
        return [f"the rehearsal printed no record (exit {run.get('exit')}): {run.get('error') or 'no error'}"]
    problems = []
    outcome = record.get("outcome") or {}
    if outcome.get("status") != "passed":
        problems.append(f"outcome {outcome.get('status')}"
                        + (f" ({outcome.get('code')}: {outcome.get('reason')})" if outcome.get("code") else ""))
    cleanup = record.get("cleanup") or {}
    if cleanup.get("status") != "confirmed":
        problems.append(f"cleanup {cleanup.get('status')}" + (f": {cleanup['reason']}" if cleanup.get("reason") else ""))
    _, age = recovery_point(record)
    bound = run.get("point_bound") or point_bound("full")
    if age is None:
        problems.append("the record names no archive")
    elif age > bound:
        problems.append(f"the recovery point is {age} s old, over the {bound} s bound")
    if not str(record.get("scratch_namespace", "")).startswith("rbtest-"):
        problems.append(f"the copy ran in {record.get('scratch_namespace')!r}, not a leased rbtest- namespace")
    before, after = run.get("before") or {}, run.get("after") or {}
    if before.get("instance") and after.get("instance") and before["instance"] != after["instance"]:
        problems.append(f"production's instance changed ({before['instance']} -> {after['instance']})")
    if isinstance(before.get("lines"), int) and isinstance(after.get("lines"), int) and after["lines"] < before["lines"]:
        problems.append(f"production's sequence shrank ({before['lines']} -> {after['lines']} lines)")
    if not isinstance(before.get("lines"), int) or not isinstance(after.get("lines"), int):
        problems.append("production's sequence couldn't be read before and after")
    return problems


def judge_runs(state, text):
    """Each rehearsal the harness ran, once."""
    found = []
    seen = state.setdefault("runs_seen", [])
    for line in (text or "").splitlines():
        try:
            run = json.loads(line)
        except ValueError:
            continue
        if not isinstance(run, dict) or not isinstance(run.get("t"), int) or run["t"] in seen:
            continue
        seen.append(run["t"])
        record = run.get("record")
        if isinstance(record, dict):
            _, age = recovery_point(record)
            if age is not None:
                state["point_max"] = max(state.get("point_max", 0), age)
            timings = record.get("timings") or {}
            total = sum(value for value in timings.values() if isinstance(value, int))
            state["took_max_ms"] = max(state.get("took_max_ms", 0), total)
        problems = run_problems(run)
        if problems:
            bump(state, "runs_failed")
            found.append(sustained_check.finding("rehearsal", "fail", "; ".join(problems),
                                                 (record or {}).get("node") if isinstance(record, dict) else None))
        else:
            bump(state, "runs_ok")
    return found


def judge_list(state, document, now):
    """Rehearsals the cluster keeps: none abandoned (running past its lease)
    or failed for cleanup, each reported once."""
    found = []
    rows = document.get("rehearsals", []) if isinstance(document, dict) else []
    reported = state.setdefault("abandoned_reported", [])
    for record in rows:
        if not isinstance(record, dict) or record.get("id") in reported:
            continue
        outcome = record.get("outcome") or {}
        expires = record.get("lease_expires_at_unix_ms")
        abandoned = outcome.get("code") == "abandoned" or (
            outcome.get("status") == "running" and isinstance(expires, int)
            and now * 1000 > expires + ABANDONED_AFTER * 1000)
        if abandoned:
            reported.append(record.get("id"))
            bump(state, "abandoned")
            found.append(sustained_check.finding(
                "rehearsal-abandoned", "fail",
                f"rehearsal {record.get('id')} of {record.get('app')} in {record.get('scratch_namespace')} was "
                f"abandoned: still running after its lease ran out, cleanup never confirmed", record.get("node")))
    return found


def judge_store(state, listing, now):
    """`relish snapshot list soak-vault --from STORE -o json` at a heavy
    check: the readable archives in it, and a failure, once, when there has
    been none for STORE_EMPTY_AFTER since the first listing."""
    if not isinstance(listing, list):
        return []
    readable = [entry for entry in listing if isinstance(entry, dict) and not entry.get("error")]
    state.setdefault("store_first", now)
    state["store_archives"] = max(state.get("store_archives", 0), len(readable))
    if readable or now - state["store_first"] <= STORE_EMPTY_AFTER or state.get("store_reported"):
        return []
    state["store_reported"] = True
    bump(state, "store_empty")
    return [sustained_check.finding(
        "rehearsal-store", "fail",
        f"no readable archive of soak-vault in the store {now - state['store_first']} s after the first listing "
        f"({len(listing)} unreadable)", "node 1")]


def findings(state, snapshot, now, fault_window):
    return (judge_runs(state, sustained_check.read(snapshot, "rehearsal-runs.jsonl"))
            + judge_list(state, sustained_check.read_json(snapshot, "rehearsal-list.json") or {}, now)
            + judge_store(state, sustained_check.read_json(snapshot, "rehearsal-store.json"), now))


def wtf_findings(state, entries, now, fault_window):
    return []


def rehearsals_owed(metadata):
    """A rehearsal every fourth cycle, from cycle 2 (rehearsal.sh)."""
    if metadata.get("tier") == "final":
        cycles = 8
    elif metadata.get("schedule") == "compressed":
        cycles = 4
    else:
        cycles = max(int(metadata.get("duration_target") or 0) // 3600, 1)
    return max((cycles + 1) // 4, 1)


def required(metadata):
    return {"feature:rehearsal:rehearse": rehearsals_owed(metadata)}


def gates(state, metadata, elapsed):
    get = state.get
    owed = rehearsals_owed(metadata)
    bound = point_bound("compressed" if metadata.get("schedule") == "compressed" else "full")
    return [dict(
        feature="Recovery rehearsals",
        check=f"each rehearsal from the newest sealed archive passes, confirms its cleanup, starts from a "
              f"recovery point under {bound} s old and leaves production alone; none abandoned; node 1's store "
              f"never an hour without an archive",
        observed=f"{get('runs_ok', 0)} passed, {get('runs_failed', 0)} failed, {get('abandoned', 0)} abandoned; "
                 f"oldest point {get('point_max', '-')} s, longest {get('took_max_ms', '-')} ms; "
                 f"up to {get('store_archives', '-')} archives in the store",
        required=f"≥ {owed}, 0 failed, 0 abandoned, store not empty",
        verdict="PASS" if get("runs_ok", 0) >= owed and not get("runs_failed") and not get("abandoned")
        and not get("store_empty") else "FAIL")]
