# shellcheck shell=bash
# shellcheck disable=SC2154  # the globals are qualify-sustained.sh's
# shellcheck disable=SC2034  # avoid is the harness's: api_node keeps off that node
# The `changes` feature (#3415, the torture report's promises 1, 2 and 7):
# constant changes through every node, and network faults between nodes that
# the soak doesn't have. Sourcing this file defines functions and sets
# constants, nothing else.
#
# It runs only when asked for (`--with-features changes`; FEATURES_BY_REQUEST
# in feature-layer.sh): it's the torture run's, not the release gate's.
#
# torture_changes.py runs on the host from the setup to the end and writes
# $evidence/changes.jsonl, which the history takes in. Every other fault of
# the soak (kills, power cuts, lost quorum, full disks) happens while it
# runs. Each cycle slot adds the ones below, one at a time, each held for the
# schedule's fault hold and then settled under the soak's usual rules:
#
#   isolate   the node and its two peers can't reach each other at all
#   deaf      the node hears nothing from its peers, and they hear it
#   mute      its peers hear nothing from the node, and it hears them
#   bridge    the node and one peer can't reach each other; the third node
#             still reaches both
#   loss      a third of what the node sends to its peers and hears from them
#             is dropped
#
# All of them are packet filters on one node, put in place and removed in one
# step each. The host still reaches every node, so both sides of a split can
# be asked. The filters count what they drop, and a fault that dropped
# nothing is a failure: nothing here judges what the cluster did with it.

changes_table=torture_changes
changes_loss_percent=33
# KIND:ROLE, in the order the slots take them. Every kind aims at the leader
# at least as often as at a follower, and a run of four has a whole split, a
# partial one and a one-way one.
changes_faults=(isolate:leader bridge:leader deaf:leader isolate:follower mute:leader loss:leader deaf:follower mute:follower)
changes_index=0
changes_pid=

changes_per_cycle() { if [ "$schedule" = compressed ]; then echo 2; else echo 4; fi; }
changes_fault() { echo "${changes_faults[$1 % ${#changes_faults[@]}]}"; }

feature_changes_budget() {
    # Each fault: its hold, up to about a minute to settle, and its commands.
    echo $(( $(changes_per_cycle) * (hold_max + 120) ))
}

feature_changes_plan() {
    local index=$1 each count
    count=$(changes_per_cycle)
    for (( each = index * count; each < (index + 1) * count; each++ )); do
        echo "feature:changes:$(changes_fault "$each")"
    done
}

# The two encrypted values the clients' apps carry in turn. Only the
# ciphertexts are kept.
changes_secrets() {
    local pubkey
    pubkey=$(rel secret pubkey 2>> "$evidence/changes/secrets.log") && [ -n "$pubkey" ] || return 1
    for _ in 1 2; do
        openssl rand -hex 24 | tr -d '\n' > "$evidence/changes/.value" || return 1
        rel secret encrypt --pubkey "$pubkey" --value-file "$evidence/changes/.value" 2>> "$evidence/changes/secrets.log" || return 1
        echo
    done | grep '^ENC\[AGE:' > "$evidence/changes/secrets.txt"
    rm -f "$evidence/changes/.value"
    [ "$(wc -l < "$evidence/changes/secrets.txt")" -eq 2 ]
}

# The hook runs after each of the setup's two applies, so it starts the
# program only once.
feature_changes_applied() {
    [ -z "$changes_pid" ] || return 0
    mkdir -p "$evidence/changes" || return 1
    [ -s "$evidence/changes/secrets.txt" ] || changes_secrets || { echo 'could not encrypt the values for the torture clients' >&2; return 1; }
    changes_start
}

changes_start() {
    python3 "$repository/scripts/release/torture_changes.py" run --history "$evidence/changes.jsonl" \
        --ca "$ca" --token-file "$evidence/.token" --secrets "$evidence/changes/secrets.txt" --seed "$seed" \
        --node "${vm[1]}=$api_port" --node "${vm[2]}=$(( api_port + 1 ))" --node "${vm[3]}=$(( api_port + 2 ))" \
        >> "$evidence/changes/client.log" 2>&1 < /dev/null &
    changes_pid=$!
}

# A run that is picked up again skips the setup, so its first slot starts the
# clients and goes on with the next fault.
changes_resume() {
    changes_index=$(python3 -c '
import json, sys
print(sum(1 for event in map(json.loads, open(sys.argv[1]))
          if event.get("phase", "").startswith("fault:changes-") and "exit" in event))' "$evidence/events.jsonl") || return 1
    changes_start
}

# changes_rules KIND NODE OTHER THIRD: the packet filter to put on NODE, for
# `nft -f`. OTHER is the peer a bridge cuts.
changes_rules() {
    local kind=$1 other=${address[$3]} third=${address[$4]} peers verdict='counter drop'
    peers="{ $other, $third }"
    [ "$kind" != bridge ] || peers=$other
    [ "$kind" != loss ] || verdict="numgen random mod 100 < $changes_loss_percent counter drop"
    printf 'table inet %s {\n' "$changes_table"
    printf ' chain in {\n  type filter hook input priority -10;\n'
    [ "$kind" = mute ] || printf '  ip saddr %s %s\n' "$peers" "$verdict"
    printf ' }\n chain out {\n  type filter hook output priority -10;\n'
    [ "$kind" = deaf ] || printf '  ip daddr %s %s\n' "$peers" "$verdict"
    printf ' }\n}\n'
}

# changes_cuts KIND NODE OTHER THIRD: the connections it cuts, each [from, to].
changes_cuts() {
    python3 - "$1" "${vm[$2]}" "${vm[$3]}" "${vm[$4]}" <<'PY'
import json, sys
kind, node, other, third = sys.argv[1:]
peers = [other] if kind == "bridge" else [other, third]
cuts = []
for peer in peers:
    if kind != "deaf":
        cuts.append([node, peer])
    if kind != "mute":
        cuts.append([peer, node])
print(json.dumps(cuts))
PY
}

# Put the filter in place, and take it away. Each is one transaction, and both
# can be repeated.
changes_inject() {
    local node=$2
    { printf 'nft -f - <<"RULES"\nadd table inet %s\ndelete table inet %s\n' "$changes_table" "$changes_table"
      changes_rules "$@"
      printf 'RULES\n'; } | gsh_in "$node"
}
changes_remove() {
    printf 'nft -f - <<"RULES"\nadd table inet %s\ndelete table inet %s\nRULES\n' "$changes_table" "$changes_table" | gsh_in "$1"
}
# How many packets the filter on NODE has dropped.
changes_dropped() {
    gsh "$1" "nft list table inet $changes_table" 2> /dev/null \
        | awk '{ for (i = 1; i < NF; i++) if ($i == "packets") sum += $(i + 1) } END { print sum + 0 }'
}

changes_history_kind() {
    case $1 in bridge) echo link_cut ;; loss) echo packet_loss ;; *) echo network_split ;; esac
}

changes_one() {
    local kind=$1 role=$2 node other third hold result=0 dropped=0 fault fields=() log
    if [ "$role" = leader ]; then node=$(current_leader) || node=1; else node=$(random_follower); fi
    [ "${down[node]}" = 0 ] || return 1
    other=$(( node % 3 + 1 )); third=$(( other % 3 + 1 ))
    # A bridge cuts the leader off from either follower.
    if [ "$(random_between changes-peer 0 1)" = 1 ]; then local swap=$other; other=$third; third=$swap; fi
    hold=$(random_between changes-hold "$hold_min" "$hold_max")
    log=$evidence/changes/fault-$changes_index.log
    say "fault: changes $kind on the $role ${vm[node]} for $hold s"
    open_window "changes-$kind" 1 "${vm[node]}"
    # The soak's own requests go to a node that still has a majority.
    avoid=$node
    changes_expect_restarts "$node"
    job_mark_fault "$node" "${current_slot%%:*}:changes-$kind"
    if [ "$kind" = loss ]; then fields=("detail=$changes_loss_percent% each way, to and from its peers"); else
        fields=("cuts=$(changes_cuts "$kind" "$node" "$other" "$third")"); fi
    fault=$(history_fault_start_with "$(changes_history_kind "$kind")" "$node" "${fields[@]}")
    changes_inject "$kind" "$node" "$other" "$third" > "$log" 2>&1 || result=$?
    history_fault_active "$fault" "$result"
    event --phase "fault:changes-$kind" --target "${vm[node]}" --exit "$result" --command "$kind" --detail "$role, held $hold s"
    if [ "$result" -ne 0 ]; then
        record_failure "changes-$kind" "could not inject $kind on ${vm[node]}; see ${log##*/}"
    else
        wait_until $(( $(date +%s) + hold ))
        dropped=$(changes_dropped "$node") || dropped=0
        event --phase "effect:changes-$kind" --target "${vm[node]}" --detail "$dropped packets dropped in $hold s"
        [ "$dropped" -gt 0 ] || record_failure "changes-$kind" "$kind on ${vm[node]} dropped nothing, so it tested nothing"
    fi
    # Even after a failed injection, which may have half happened.
    history_fault_clear "$fault"
    if changes_remove "$node" >> "$log" 2>&1; then
        history_fault_end "$fault"
        [ "$result" -ne 0 ] || [ "$dropped" -eq 0 ] || feature_done changes "$kind:$role" "${vm[node]}, $hold s"
    else
        record_failure "changes-$kind" "could not remove $kind from ${vm[node]}; see ${log##*/}"
    fi
    settle "fault:changes-$kind" 300 || true
    avoid=0
}

# The others may replace what runs on a node they can't reach, and the node
# stop its own copies when it's back (as slot_smoker's node-kill).
changes_expect_restarts() {
    local id
    instances_json > "$evidence/changes/.instances.json" 2> /dev/null || return 0
    for id in $(python3 "$smoker_tool" instances-on "$evidence/changes/.instances.json" "${vm[$1]}" 2> /dev/null); do
        check expect "$evidence" workload-restart "$id"
    done
}

feature_changes_cycle() {
    local each fault count status=0
    if [ -z "$changes_pid" ]; then
        changes_resume || return 1
    elif ! kill -0 "$changes_pid" 2> /dev/null; then
        record_failure changes-client "the torture clients stopped; see changes/client.log"
        changes_start
    fi
    count=$(changes_per_cycle)
    for (( each = 0; each < count; each++ )); do
        # One that couldn't finish in the slot is left for the next cycle.
        [ "$(feature_time_left)" -ge $(( hold_max + 30 )) ] || break
        fault=$(changes_fault "$changes_index")
        changes_one "${fault%%:*}" "${fault#*:}" || status=1
        changes_index=$(( changes_index + 1 ))
    done
    return "$status"
}

# SIGTERM: each client hears its last answer, then everything is read once more.
feature_changes_finish() {
    [ -n "$changes_pid" ] || return 0
    kill -TERM "$changes_pid" 2> /dev/null || true
    local until=$(( $(date +%s) + 180 ))
    while kill -0 "$changes_pid" 2> /dev/null && [ "$(date +%s)" -lt "$until" ]; do sleep 1; done
    if kill -KILL "$changes_pid" 2> /dev/null; then
        changes_pid=
        echo 'the torture clients did not stop in 180 s, so the last reading may be missing' >&2
        return 1
    fi
    changes_pid=
}
