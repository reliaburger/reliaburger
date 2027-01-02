# shellcheck shell=bash
# shellcheck disable=SC2154  # the globals are qualify-failover-recovery.sh's
# What the failover profile notes in the torture history's format
# (docs/design/torture-history.md), for the torture report's promise 4
# (#3416). Sourced by qualify-failover-recovery.sh after sustained/history.sh.
# Nothing here can fail the profile: every function returns 0, and what goes
# wrong is in history.jsonl.err.
#
# The history is whole as it's written: history_log is history.jsonl itself.

fh_now() { python3 -c 'import time; print(int(time.time() * 1000))'; }
# fh_run COMMAND...: failover_history.py, under the recorder's own rules.
fh_run() {
    local history_tool=$here/failover_history.py
    history_run "$@"
}
fh_open() {
    history_run open "$history_log" --run "failover-recovery-$started" --harness failover-recovery --seed "$seed" \
        --node "${vm[1]}" --node "${vm[2]}" --node "${vm[3]}" \
        --missing "readings between the start and the end of each fault" \
        --missing "why the cluster held a failover back" \
        --missing "whole seconds only, in what was read from the ledgers"
}
fh_close() { [ ! -s "$history_log" ] || history_run close "$history_log"; }

# fh_begin KIND INDEX [FIELD=VALUE]: a fault that lasts until fh_end, one of
# each kind for a node. Its id is kept in a file, since power-ons run in the
# background and bash 3.2 has no associative arrays.
fh_begin() {
    if [ $# -gt 2 ]; then
        history_run fault "$history_log" start --kind "$1" --node "${vm[$2]}" --field "$3"
    else
        history_fault_start "$1" "$2"
    fi > "$evidence/.fault-$1-$2" || true
}
fh_id() { cat "$evidence/.fault-$1-$2" 2> /dev/null || true; }
fh_active() { history_fault_active "$(fh_id "$1" "$2")" "$3"; }
fh_clear() { history_fault_clear "$(fh_id "$1" "$2")"; }
# fh_end KIND INDEX STATUS: it's gone, if what removed it said so.
fh_end() {
    [ "$3" -eq 0 ] || return 0
    history_fault_end "$(fh_id "$1" "$2")"
    rm -f "$evidence/.fault-$1-$2"
}
# fh_cuts INDEX: every connection between the node and its peers, both ways.
fh_cuts() {
    local peer comma='' cuts=''
    for peer in 1 2 3; do
        [ "$peer" != "$1" ] || continue
        cuts+="$comma[\"${vm[$1]}\",\"${vm[peer]}\"],[\"${vm[peer]}\",\"${vm[$1]}\"]"
        comma=,
    done
    echo "[$cuts]"
}

# fh_deploy MAX-LOSS CLAIM: the app is applied with that window, in minutes as
# "3m". Prints the token history_answer takes.
fh_deploy() {
    history_run call "$history_log" --op deploy --claim "$2" \
        --field "apps=[{\"namespace\":\"default\",\"app\":\"$app\",\"max_loss_s\":$(( ${1%m} * 60 ))}]"
}

fh_standby() { # what the cluster says of the standby now
    local began
    began=$(fh_now)
    standby_json > "$evidence/.history-standby.json" 2> /dev/null || return 0
    fh_run standby "$history_log" --began-ms "$began" --file "$evidence/.history-standby.json" --node "$(writing_nodes)"
}
fh_clocks() { # every machine's clock, each read between two readings of this one's
    local index began clock
    for index in 1 2 3; do
        [ "${down[index]}" = 0 ] || continue
        began=$(fh_now)
        clock=$(gsh "$index" 'date +%s.%N' 2> /dev/null) || continue
        fh_run clock "$history_log" --began-ms "$began" --node "${vm[index]}" --clock "$clock"
    done
}
# fh_scenario SETTLED-MS: the ledgers and the failover of the scenario that has
# just been written down. Its final readings began at SETTLED-MS.
fh_scenario() {
    tail -n 1 "$evidence/scenarios.jsonl" > "$evidence/.history-scenario.json" 2> /dev/null || return 0
    fh_run scenario "$history_log" --began-ms "$1" --file "$evidence/.history-scenario.json"
}
