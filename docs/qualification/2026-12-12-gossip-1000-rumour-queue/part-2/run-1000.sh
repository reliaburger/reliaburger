#!/usr/bin/env bash
# One 1,000-node hollow run with the given binary, plus the listener watcher.
# Usage: run-1000.sh BINARY OUT_DIR
# The settings are qualify-hollow-nodes.sh --sizes 1000 --ports 36000-48000.
set -u
bin=$1
out=$2
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$out"
"$here/listen-watch.sh" "$out/listen.log" &
watcher=$!
spinners=
# SPINNERS=6 loads the host as part 1's runs 3 and 6 did.
count=${SPINNERS:-0}
while [ "$count" -gt 0 ]; do
    ( while :; do :; done ) &
    spinners="$spinners $!"
    count=$((count - 1))
done
trap 'kill $watcher $spinners 2>/dev/null; pkill -f hollow_council_member 2>/dev/null' EXIT
date -u +"start %H:%M:%S" > "$out/runs.log"
RELIABURGER_HOLLOW_PORTS=36000-48000 \
RELIABURGER_HOLLOW_NODES=1000 RELIABURGER_HOLLOW_STEADY_SECS=60 RELIABURGER_HOLLOW_CHURN=0.1 \
RELIABURGER_HOLLOW_MAX_LOAD=40 RELIABURGER_HOLLOW_REPORT=$out/hollow-1000.json \
RELIABURGER_HOLLOW_COUNCIL_LOG=$out/council-1000.log \
    "$bin" --ignored --exact hollow_fleet_measurement --nocapture > "$out/fleet-1000.log" 2>&1
status=$?
date -u +"end %H:%M:%S status $status" >> "$out/runs.log"
refused=$(grep 'report worker: admission at' "$out/fleet-1000.log" | grep -vc 'reporting is quiesced' || true)
resets=$(grep 'report worker: admission at' "$out/fleet-1000.log" | grep -c 'reset by peer' || true)
echo "refused $refused resets $resets" >> "$out/runs.log"
cat "$out/runs.log"
