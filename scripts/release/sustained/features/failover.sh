# shellcheck shell=bash
# shellcheck disable=SC2154  # evidence, repository, vm, down and the helpers are qualify-sustained.sh's
# shellcheck disable=SC2034  # avoid is the harness's: api_node keeps off that node
# The standby failover lane's hooks (#2114, the 0.4.2 plan's "Standby
# failover" fault kind; soak_features/failover.py says what the checker
# proves). Sourcing this file defines functions and does nothing else.
#
# On odd cycles (cycles 1, 5, ... on the compressed schedule,
# node_loss_cycle) the slot powers off the home of soak-standby (the standby
# lane's app, sustained/node-loss.sh), inside a fault window the soak
# settles, as the core's power-off slot does:
#
#   1. it reads the ledger's last line on the home and every node's boot id;
#   2. `power_off` (sustained/power.sh), noting when;
#   3. every five seconds, until soak-standby serves on another node (at
#      most failover_serve_wait): the resilience lane's sample, if it runs;
#   4. the new home's ledger summary, the failover's move record;
#   5. `power_on` of the old home, then until its copy is the standby's and
#      current again (at most failover_rejoin_wait), and the copies it kept
#      aside (`*.move-tombstone-*`);
#   6. one JSON line in $evidence/failover/slots.jsonl (failover.py lists
#      its fields), and a settle.
#
# A slot that finds no current copy to fail over to skips, and says why.
# Every settle and heavy check brings the cluster's failover records; heavy
# checks also the live ledger's summary and the copies kept aside on every
# node that's up.

# shellcheck source=../node-loss.sh
. "$repository/scripts/release/sustained/node-loss.sh"

failover_serve_wait=360
failover_rejoin_wait=480

# The lane needs automatic failover in the candidate and the standby lane's
# app in the run.
feature_failover_applied() {
    if ! node_loss_active standby; then
        echo "the failover lane needs the standby lane's soak-standby, and the standby lane isn't in this run" >&2
        return 1
    fi
    if ! "$relish" volumes failover --help > /dev/null 2>&1; then
        echo "the candidate has no failover (0.4.2 group 4: relish volumes failover)" >&2
        return 1
    fi
}

# failover_record FILE KEY=JSON...: write the slot's JSON line from the
# pieces the slot gathered.
failover_record() {
    python3 - "$@" >> "$evidence/failover/slots.jsonl" <<'PY'
import json, sys
record = {}
for argument in sys.argv[1:]:
    key, _, value = argument.partition("=")
    try:
        record[key] = json.loads(value)
    except ValueError:
        record[key] = value
print(json.dumps(record, sort_keys=True))
PY
}

# The failover record that moved soak-standby off NODE after EPOCH (ms), or null.
failover_move_after() {
    local node=$1 since_ms=$2
    rel --output json move status > "$evidence/failover/.moves.json" 2> /dev/null || { echo null; return 0; }
    node_loss_helper failovers "$evidence/failover/.moves.json" | python3 -c '
import json, sys
node, since = sys.argv[1], int(sys.argv[2])
found = None
for line in sys.stdin:
    move = json.loads(line)
    replica = move.get("replica") or {}
    app = replica.get("app") if isinstance(replica, dict) else None
    name = app.get("name") if isinstance(app, dict) else str(app or "")
    if move.get("source") == node and (move.get("requested_at_unix_ms") or 0) >= since and "soak-standby" in name:
        found = move
print(json.dumps(found))' "${vm[node]}" "$since_ms"
}

feature_failover_cycle() {
    local index=$1 home_index to started cut_at tail pre_seq pre_t serving=null rejoined=null move=null ledger='' tombstones=''
    local boots='{}' node deadline standby directory
    node_loss_cycle "$index" || return 0
    directory=$evidence/failover
    mkdir -p "$directory" || return 1
    started=$(date +%s)
    home_index=$(node_loss_node_of soak-standby) || home_index=
    standby=$(node_loss_standby_json "$directory/.diagnostics.json")
    if [ -z "$home_index" ] || [ "${down[home_index]}" = 1 ]; then
        failover_record t="$started" cycle="$index" skip='"soak-standby isn'"'"'t serving"' standby="$standby"
        event --phase feature:failover:failover --verdict skip --detail "cycle $index: soak-standby isn't serving"
        return 0
    fi
    case $standby in
        *'"state": "current"'*) ;;
        *)
            failover_record t="$started" cycle="$index" from="\"${vm[home_index]}\"" skip='"no current copy to fail over to"' standby="$standby"
            event --phase feature:failover:failover --verdict skip --detail "cycle $index: no current copy ($standby)"
            return 0
            ;;
    esac
    tail=$(node_loss_ledger_tail "$home_index" 2> /dev/null) || tail=
    read -r pre_seq pre_t <<< "$tail"
    for node in 1 2 3; do
        [ "${down[node]}" = 0 ] || continue
        boots=$(python3 -c 'import json, sys; b = json.loads(sys.argv[1]); b[sys.argv[2]] = sys.argv[3]; print(json.dumps(b))' \
            "$boots" "${vm[node]}" "$(node_loss_boot "$node")")
    done
    say "feature failover: power off ${vm[home_index]}, soak-standby's home"
    open_window failover-power-off 1 "$home_index"
    avoid=$home_index
    node_loss_begin "$home_index" failover
    power_off "$home_index"
    cut_at=$(date +%s)
    event --phase fault:failover-power-off --target "${vm[home_index]}" --command 'limactl stop --force' --detail "soak-standby's home"
    deadline=$(( cut_at + failover_serve_wait ))
    to=
    while [ "$(date +%s)" -lt "$deadline" ]; do
        node_loss_sample "$home_index"
        to=$(node_loss_node_of soak-standby "${vm[home_index]}") || to=
        if [ -n "$to" ] && [ "$to" != "$home_index" ]; then
            serving=$(( $(date +%s) - cut_at ))
            break
        fi
        to=
        sleep 5
    done
    if [ -n "$to" ]; then
        ledger=$(node_loss_ledger_summary "$to" 2> /dev/null) || ledger=
        move=$(failover_move_after "$home_index" "$(( (started - 60) * 1000 ))")
    fi
    power_on "$home_index" || event --phase fault:failover-power-off --target "${vm[home_index]}" --verdict fail --detail 'relish local start failed'
    node_loss_end "$home_index"
    boots=$(python3 -c 'import json, sys; b = json.loads(sys.argv[1]); b[sys.argv[2] + "+"] = sys.argv[3]; print(json.dumps(b))' \
        "$boots" "${vm[home_index]}" "$(node_loss_boot "$home_index")")
    if [ -n "$to" ]; then
        deadline=$(( $(date +%s) + failover_rejoin_wait ))
        local back_from
        back_from=$(date +%s)
        while [ "$(date +%s)" -lt "$deadline" ]; do
            standby=$(node_loss_standby_json "$directory/.diagnostics.json")
            if python3 -c 'import json, sys; s = json.loads(sys.argv[1]) or {}; raise SystemExit(0 if s.get("node") == sys.argv[2] and s.get("state") == "current" else 1)' \
                "$standby" "${vm[home_index]}"; then
                rejoined=$(( $(date +%s) - back_from ))
                break
            fi
            sleep 10
        done
    fi
    tombstones=$(node_loss_tombstones "$home_index" 2> /dev/null) || tombstones=
    settle fault:failover-power-off 480 probation || true
    avoid=0
    failover_record t="$started" cycle="$index" from="\"${vm[home_index]}\"" to="\"${to:+${vm[to]}}\"" cut_at="$cut_at" \
        pre="{\"seq\": ${pre_seq:-null}, \"t\": ${pre_t:-null}}" serving_after="$serving" rejoined_after="$rejoined" \
        boots="$boots" move="$move" \
        ledger="$(python3 -c 'import json, sys; print(json.dumps(sys.argv[1]))' "$ledger")" \
        tombstones="$(python3 -c '
import json, sys
sections, path = {}, None
for line in sys.argv[1].splitlines():
    if line.startswith("@@ "):
        path = line[3:]
        sections[path] = ""
    elif path is not None:
        sections[path] += line + "\n"
print(json.dumps(sections))' "$tombstones")"
    if [ -n "$to" ] && [ "$rejoined" != null ] && [ "$move" != null ]; then
        feature_done failover failover "cycle $index: ${vm[home_index]} -> ${vm[to]} serving after $serving s, standby again after $rejoined s"
    else
        event --phase feature:failover:failover --verdict fail \
            --detail "cycle $index: ${vm[home_index]}: serving after ${serving} s, failover record $([ "$move" = null ] && echo missing || echo found), standby again after $rejoined s"
    fi
}

feature_failover_budget() {
    if node_loss_cycle "$1"; then echo $(( failover_serve_wait + 600 + failover_rejoin_wait + 480 )); else echo 30; fi
}

feature_failover_plan() {
    ! node_loss_cycle "$1" || echo feature:failover:failover
}

# At every settle and heavy check: the cluster's failover records and the
# slots so far; at heavy checks, the live ledger and the copies kept aside.
feature_failover_collect() {
    local directory=$1 kind=$2 home_index node
    mkdir -p "$evidence/failover" || return 1
    if rel --output json move status > "$evidence/failover/.moves.json" 2> /dev/null; then
        node_loss_helper failovers "$evidence/failover/.moves.json" > "$directory/failover-moves.jsonl"
    fi
    [ ! -f "$evidence/failover/slots.jsonl" ] || cp "$evidence/failover/slots.jsonl" "$directory/failover-slots.jsonl"
    [ "$kind" = heavy ] || return 0
    home_index=$(node_loss_node_of soak-standby) || home_index=
    if [ -n "$home_index" ] && [ "${down[home_index]}" = 0 ]; then
        node_loss_ledger_summary "$home_index" > "$directory/failover-ledger.txt" 2> /dev/null || rm -f "$directory/failover-ledger.txt"
    fi
    for node in $NODE_LOSS_BTRFS_NODES; do
        [ "${down[node]}" = 0 ] || continue
        node_loss_tombstones "$node" 2> /dev/null >> "$directory/failover-tombstones.txt" || true
    done
}

# Dropped, or the harness stops early, mid-slot: no node stays off.
feature_failover_finish() {
    local node
    for node in 1 2 3; do
        [ "${down[node]:-0}" = 1 ] || continue
        power_on "$node" || true
    done
}
