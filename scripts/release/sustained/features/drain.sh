# shellcheck shell=bash
# shellcheck disable=SC2154  # vm, down and evidence are qualify-sustained.sh's
# The drain fault kind's hooks (#661, #656; soak_features/drain.py says what
# the checker proves). Sourcing this file defines functions and does nothing
# else.
#
# Each cycle's slot drains one node through the real planner, as an operator
# or an OS rollout does, outside the other fault windows: `relish drain NODE
# --no-wait`, then `relish drain status NODE` every two seconds until nothing
# that moves is left (drained, or only blocked work: the soak's volume apps
# are pinned to their nodes and block by name; or only replicas waiting for
# a node with labels no other node has, #3218: the soak pins an app that
# way, and no node can ever take it). A replica that waits for any other
# reason (no room, every other node cordoned) is work left: the soak's
# cluster always has somewhere for it. While it waits it reads every
# app's ready instances, so a drain that takes an app below the count it had
# before shows as a dip. Then it uncordons the node and checks the drain has
# gone. Each drain appends one line to $evidence/drain/drains.txt:
#
#   EPOCH drain node=NODE done=S|- uncordoned=S|- left=WHAT dips=APP:LOW/BEFORE,...|none ok|fail DETAIL
#
# with done the seconds from the drain's start until nothing moving was left,
# uncordoned the seconds `relish uncordon` took to end it (`-` when it never
# did), left what the last status still listed (blocked, staying and waiting
# work, which may stay), and dips each app whose ready instances fell below the
# count before the drain, with its lowest count.

# How long a drain may take before the slot gives up on it.
drain_wait_budget=600

# Each app's ready instances in `relish apps --instances`, as
# `NAMESPACE/APP COUNT` lines.
drain_ready_counts() {
    instances_json 2>/dev/null | python3 -c '
import collections, json, sys
try:
    rows = json.load(sys.stdin)
except ValueError:
    rows = []
counts = collections.Counter()
for row in rows if isinstance(rows, list) else []:
    if row.get("state") == "ready":
        namespace = row.get("namespace") or "default"
        counts[namespace + "/" + str(row.get("app_name"))] += 1
for app, count in sorted(counts.items()):
    print(app, count)'
}

# Fold one reading of ready counts (stdin) into the lowest seen so far, kept
# as `APP LOW` lines in FILE.
drain_fold_low() {
    local file=$1
    python3 -c '
import sys
path = sys.argv[1]
low = {}
for line in open(path):
    app, count = line.split()
    low[app] = int(count)
for line in sys.stdin:
    app, count = line.split()
    low[app] = min(low.get(app, int(count)), int(count))
with open(path, "w") as out:
    for app, count in sorted(low.items()):
        out.write(f"{app} {count}\n")' "$file"
}

# The apps whose lowest count (LOW file) fell below their count before the
# drain (BEFORE file), as `APP:LOW/BEFORE,...`, or `none`.
drain_dips() {
    python3 -c '
import sys
def counts(path):
    return {app: int(count) for app, count in (line.split() for line in open(path) if line.strip())}
before, low = counts(sys.argv[1]), counts(sys.argv[2])
dips = [f"{app}:{low.get(app, 0)}/{count}" for app, count in sorted(before.items()) if low.get(app, 0) < count]
print(",".join(dips) or "none")' "$1" "$2"
}

# What a `relish -o json drain status` answer (stdin) still waits for, in a
# word: `moving` while anything moves, stops or is held, a replica waits for
# a node for a reason other than its labels, or there's no fresh report;
# `done` when nothing that moves is left; `unknown` for no answer. Prints the
# word, what's left in a short summary, and the reasons replicas wait for
# that the soak's cluster shouldn't give (`-` for none).
drain_state() {
    python3 -c '
import json, sys
try:
    status = json.load(sys.stdin)
except ValueError:
    print("unknown - -")
    raise SystemExit
if not isinstance(status, dict) or "phase" not in status:
    print("unknown - -")
    raise SystemExit
# A replica pinned by a required label waits for good, by the soak design.
stuck = sorted({str(entry.get("reason")) for entry in status.get("waiting") or []
                if entry.get("reason") != "no_label_match"})
waiting = any(status.get(key) for key in ("moving", "stopping", "jobs")) or status.get("awaiting_report") or stuck
left = ",".join(f"{key}:{len(status.get(key) or [])}"
                for key in ("moving", "waiting", "stopping", "jobs", "blocked", "stays")
                if status.get(key)) or "nothing"
print("moving" if waiting else "done", left, ",".join(stuck) or "-")'
}

# One drain, on the node this cycle picks.
feature_drain_cycle() {
    local index=$1 node started now status_word left=- stuck=- done_after=- uncordoned=- verdict=ok detail=
    local directory before low dips deadline
    node=$(( index % 3 + 1 ))
    [ "${down[node]:-0}" = 0 ] || { event --phase feature:drain:drain --verdict skip --detail "cycle $index: ${vm[node]} is down"; return 0; }
    directory=$evidence/drain/drain-$index
    mkdir -p "$directory" || return 1
    before=$directory/ready-before.txt
    low=$directory/ready-low.txt
    drain_ready_counts > "$before" || return 1
    cp "$before" "$low" || return 1
    started=$(date +%s)
    if ! rel drain "${vm[node]}" --timeout "${drain_wait_budget}s" --no-wait > "$directory/start.log" 2>&1; then
        verdict=fail
        detail="relish drain didn't start: $(tail -1 "$directory/start.log")"
    fi
    deadline=$(( started + drain_wait_budget ))
    # The deadline is checked after each status, not before the first: a
    # drain whose budget ran out before one reading would report nothing
    # left and the wrong reason.
    while [ "$verdict" = ok ]; do
        drain_ready_counts | drain_fold_low "$low"
        read -r status_word left stuck <<< "$(rel --output json drain status "${vm[node]}" 2> /dev/null | drain_state)"
        if [ "$status_word" = done ]; then
            done_after=$(( $(date +%s) - started ))
            break
        fi
        [ "$(date +%s)" -lt "$deadline" ] || break
        sleep 2
    done
    if [ "$verdict" = ok ] && [ "$done_after" = - ]; then
        verdict=fail
        if [ "${stuck:--}" = - ]; then
            detail="work still moving after $drain_wait_budget s ($left)"
        else
            detail="a replica still waits for a node that can take it after $drain_wait_budget s ($left: $stuck)"
        fi
    fi
    now=$(date +%s)
    if rel uncordon "${vm[node]}" > "$directory/uncordon.log" 2>&1 \
        && ! rel --output json drain status "${vm[node]}" > /dev/null 2>&1; then
        uncordoned=$(( $(date +%s) - now ))
    else
        verdict=fail
        detail="${detail:+$detail; }the drain didn't end on uncordon"
    fi
    dips=$(drain_dips "$before" "$low")
    if [ "$dips" != none ]; then
        verdict=fail
        detail="${detail:+$detail; }an app fell below its ready count before the drain"
    fi
    printf '%s drain node=%s done=%s uncordoned=%s left=%s dips=%s %s %s\n' \
        "$started" "${vm[node]}" "$done_after" "$uncordoned" "${left:--}" "$dips" "$verdict" \
        "${detail:-drained through the planner and uncordoned, no app below its count}" >> "$evidence/drain/drains.txt"
    if [ "$verdict" = ok ]; then
        feature_done drain drain "cycle $index: ${vm[node]} drained in $done_after s ($left left), uncordoned"
    else
        event --phase feature:drain:drain --verdict fail --detail "cycle $index: ${vm[node]}: $detail"
    fi
}

# The slot's budget (feature-layer.sh): the drain's wait and two minutes.
feature_drain_budget() { echo $(( drain_wait_budget + 120 )); }

feature_drain_plan() {
    echo feature:drain:drain
}

# At every settle and heavy check: the drains so far.
feature_drain_collect() {
    local directory=$1
    [ ! -f "$evidence/drain/drains.txt" ] || cp "$evidence/drain/drains.txt" "$directory/drain-drains.txt"
}

# Dropped, or the harness stops early: no node stays drained by the soak.
# Only a node still draining is uncordoned, so nothing else's cordon goes.
feature_drain_finish() {
    local node
    for node in 1 2 3; do
        [ "${down[node]:-0}" = 0 ] || continue
        rel --output json drain status "${vm[node]}" > /dev/null 2>&1 || continue
        rel uncordon "${vm[node]}" > /dev/null 2>&1 || true
    done
}
