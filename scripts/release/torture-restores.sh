#!/usr/bin/env bash
# The torture run's restores in a row (#3421, the 1.0 report's promise 10):
# qualify-clean-restore.sh, over and over, each round with a cluster of its
# own that is destroyed and restored onto new machines.
#
# Each round leaves ROUND-N/record.md, ROUND-N/history.jsonl (the torture
# history, docs/design/torture-history.md) and the lane's transcripts in the
# evidence directory. The count is only what the rounds said: rounds.jsonl has
# a line for each as it ends, and summary.md is written again after each.
#
# It stops at the first round that fails, because a failed round keeps its
# VMs for a look and ends the row anyway; when a release gate takes the host
# (power_cut/quiet.py); and when less than --min-free-gib of disk is left. A
# round that was cut short counts as neither passed nor failed. Run it again
# with the same --evidence to go on: it keeps the finished rounds.
#
# Stop it with SIGTERM to this script: the round under way first finishes the
# command it's in (at most half an hour, during the first setup), then deletes
# its VMs, its object store and its cluster home. The VMs are in a LIMA_HOME of
# the round's own, so no other VM is ever touched.
#
# Usage:
#   scripts/release/torture-restores.sh --rounds N --evidence DIR [--min-free-gib G] -- LANE-ARGUMENT...
#
#   --rounds N          how many finished rounds to reach
#   --evidence DIR      where everything goes
#   --min-free-gib G    the free disk a round needs to start (default 80)
#   LANE-ARGUMENT...    for qualify-clean-restore.sh, such as --base-url URL
#                       --qualified-digest SHA; not --record, --evidence or --keep
#
# Exits 0 when N rounds passed, 1 when one failed, 2 on a usage error and 3
# when it stopped early for another reason.
set -euo pipefail

usage() { sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; }
refuse() { printf 'torture-restores: %s\n' "$*" >&2; exit 2; }

rounds=
evidence=
min_free_gib=80
while [[ $# -gt 0 ]]; do
    case $1 in
        --rounds | --evidence | --min-free-gib) [[ $# -ge 2 ]] || refuse "$1 needs a value" ;;
    esac
    case $1 in
        --rounds) rounds=$2; shift 2 ;;
        --evidence) evidence=$2; shift 2 ;;
        --min-free-gib) min_free_gib=$2; shift 2 ;;
        --) shift; break ;;
        -h | --help) usage; exit 0 ;;
        *) refuse "unknown argument: $1" ;;
    esac
done
[[ $rounds =~ ^[1-9][0-9]*$ ]] || refuse '--rounds takes a whole number, at least 1'
[[ -n $evidence ]] || refuse '--evidence is missing'
[[ $min_free_gib =~ ^[0-9]+$ ]] || refuse '--min-free-gib takes a whole number'
for argument in "$@"; do
    case $argument in
        --) break ;;
        --record | --evidence | --keep) refuse "$argument is set for each round" ;;
    esac
done

here=$(cd "$(dirname "$0")" && pwd)
lane=${TORTURE_RESTORE_LANE:-$here/qualify-clean-restore.sh}
mkdir -p "$evidence"
evidence=$(cd "$evidence" && pwd)
results=$evidence/rounds.jsonl
touch "$results"

say() { printf '%s torture-restores: %s\n' "$(date -u +%H:%M:%S)" "$*"; }
free_gib() { df -Pk "$evidence" | awk 'NR == 2 { print int($4 / 1048576) }'; }
count() { grep -c "\"result\": \"$1\"" "$results" || true; }
summary() {
    python3 - "$results" > "$evidence/summary.md" <<'PY'
import json, sys
rows = [json.loads(line) for line in open(sys.argv[1])]
said = {name: sum(row["result"] == name for row in rows) for name in ("pass", "fail", "cut-short")}
print("# Restores in a row\n")
print(f"{said['pass']} passed, {said['fail']} failed, {said['cut-short']} cut short and not counted.\n")
print("| Round | Result | Took | Files |\n|---|---|---|---|")
for row in rows:
    print(f"| {row['round']} | {row['result']} | {row['seconds']} s | `{row['directory']}` |")
PY
}

child=
stopping=no
stop() {
    stopping=yes
    say 'stopping once the round under way has cleaned up'
    [[ -z $child ]] || kill -TERM "$child" 2> /dev/null || true
}
trap stop INT TERM HUP

while [[ $(count pass) -lt $rounds ]]; do
    [[ $(count fail) -eq 0 ]] || { say "a round failed: see $evidence/summary.md"; exit 1; }
    [[ $stopping == no ]] || { say 'stopped'; exit 3; }
    if ! reason=$(python3 "$here/power_cut/quiet.py" check); then say "stopping: $reason"; exit 3; fi
    if [[ $(free_gib) -lt $min_free_gib ]]; then say "stopping: less than $min_free_gib GiB of disk is free"; exit 3; fi
    round=$(( $(wc -l < "$results") + 1 ))
    directory=round-$(printf '%03d' "$round")
    # A round that was killed with this script left a directory and no line.
    while [[ -e $evidence/$directory ]]; do round=$(( round + 1 )); directory=round-$(printf '%03d' "$round"); done
    mkdir "$evidence/$directory"
    say "round $round"
    began=$(date +%s)
    status=0
    # In the background, so that a signal reaches the trap while it runs.
    "$lane" --record "$evidence/$directory/record.md" --evidence "$evidence/$directory" "$@" \
        > "$evidence/$directory/lane.log" 2>&1 < /dev/null &
    child=$!
    wait "$child" || status=$?
    # A trapped signal ends the wait early; the round is still cleaning up.
    while kill -0 "$child" 2> /dev/null; do wait "$child" || status=$?; done
    child=
    if [[ $stopping == yes ]]; then result=cut-short
    elif [[ $status -eq 0 ]]; then result=pass
    else result=fail; fi
    printf '{"round": %d, "directory": "%s", "result": "%s", "exit": %d, "seconds": %d}\n' \
        "$round" "$directory" "$result" "$status" "$(( $(date +%s) - began ))" >> "$results"
    summary
    say "round $round: $result"
done
say "$(count pass) rounds passed: $evidence/summary.md"
