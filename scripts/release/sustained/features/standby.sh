# shellcheck shell=bash
# shellcheck disable=SC2154  # evidence, repository, features_dir, vm, down, address and the helpers are qualify-sustained.sh's
# The standby lane's hooks (#2114, the 0.4.2 plan's group 8;
# soak_features/standby.py says what the checker proves). Sourcing this file
# defines functions and does nothing else.
#
# Nodes 1 and 3 get Btrfs volumes and the node label soak-standby
# (sustained/node-loss.sh). Once the cluster runs, the lane applies
# soak-standby from its own manifest, not a features/standby.toml: the
# soak's core applies would then fail on a candidate that doesn't know
# `[app.x.standby]`, where this way the lane is dropped, on probation, with
# that reason. Its failover lane powers soak-standby's home off; this one
# watches the copy and, every fourth cycle from cycle 0, cuts the standby's
# pulls from the home (an nftables rule on the standby, TCP to the home's
# API port, which carries /v1/standby/stream) for longer than the window,
# expects standby_stale to fire on the home, heals it, and expects the alert
# to clear. Each probe is a line in $evidence/standby/probes.txt:
#
#   EPOCH probe home=NODE standby=NODE fired=S|- cleared=S|- ok|fail DETAIL
#
# with fired the seconds from the cut until the alert fired and cleared the
# seconds from the heal until it stopped. Every settle and heavy check adds
# a sample to $evidence/standby/samples.jsonl.

# shellcheck source=../node-loss.sh
. "$repository/scripts/release/sustained/node-loss.sh"

standby_max_loss=180
# Cut for the window (the alert fires once the copy is late, at 110 s), the
# alert's lag (a collection, 10 s, and two evaluations, 30 s each) and
# slack.
standby_cut_seconds=$(( standby_max_loss + 90 ))
# Healed, the next copy comes within an interval (90 s) or a retry (30 s);
# the alert clears at its next evaluation.
standby_clear_seconds=240
standby_table=soak_standby_probe

feature_standby_configure() {
    local node=$1
    node_loss_btrfs "$node" || return 1
    [[ " $NODE_LOSS_BTRFS_NODES " == *" $node "* ]] || return 0
    settings+=('node.labels.soak-standby="yes"')
    if [ -z "${standby_noted:-}" ]; then
        standby_noted=1
        meta deviations+ "node.toml \`[node.labels] soak-standby\` = \"yes\" on nodes $NODE_LOSS_BTRFS_NODES, for soak-standby (the standby and failover lanes); it's applied from the lane's own manifest once the cluster runs"
    fi
}

# Apply soak-standby and wait until its standby holds a copy. A candidate
# that doesn't know `[app.x.standby]` refuses the apply by name.
feature_standby_applied() {
    local directory=$evidence/standby deadline evidence_json
    mkdir -p "$directory" || return 1
    node_loss_standby_manifest > "$directory/soak-standby.toml" || return 1
    if ! rel apply --wait --timeout 300s -f "$directory/soak-standby.toml" > "$directory/apply.log" 2>&1; then
        if grep -q 'unknown field.*standby\|standby.*unknown field' "$directory/apply.log"; then
            echo "the candidate has no standby copies (0.4.2 group 3): $(tail -n 1 "$directory/apply.log")" >&2
        fi
        return 1
    fi
    deadline=$(( $(date +%s) + 600 ))
    while [ "$(date +%s)" -lt "$deadline" ]; do
        evidence_json=$(node_loss_standby_json "$directory/.diagnostics.json")
        case $evidence_json in *'"state": "current"'*) return 0 ;; esac
        sleep 10
    done
    echo "soak-standby's standby held no copy 600 s after the apply: $evidence_json" >&2
    return 1
}

# standby_cut STANDBY HOME on|off: drop (or stop dropping) the standby's TCP
# to the home's API port.
standby_cut() {
    local standby=$1 home_index=$2
    if [ "$3" = on ]; then
        gsh "$standby" "nft add table inet $standby_table && nft add chain inet $standby_table out '{ type filter hook output priority 0; }' && nft add rule inet $standby_table out ip daddr ${address[home_index]} tcp dport 9117 drop"
    else
        gsh "$standby" "nft delete table inet $standby_table 2> /dev/null; ! nft list table inet $standby_table > /dev/null 2>&1"
    fi
}

# standby_alert HOME: standby_stale's state on the home.
standby_alert() {
    api_get "$1" /v1/alerts > "$evidence/standby/.alerts.json" 2> /dev/null || { echo unknown; return 0; }
    node_loss_helper alert "$evidence/standby/.alerts.json"
}

# standby_wait_alert HOME STATE SECONDS: seconds until standby_stale is (or,
# for STATE `inactive`, stops being) firing, or `-`.
standby_wait_alert() {
    local home_index=$1 wanted=$2 seconds=$3 started state
    started=$(date +%s)
    while [ $(( $(date +%s) - started )) -lt "$seconds" ]; do
        state=$(standby_alert "$home_index")
        if { [ "$wanted" = firing ] && [ "$state" = firing ]; } \
            || { [ "$wanted" = inactive ] && [ "$state" = inactive ]; }; then
            echo $(( $(date +%s) - started ))
            return 0
        fi
        sleep 10
    done
    echo -
}

feature_standby_cycle() {
    local index=$1 home_index standby_node standby fired=- cleared=- verdict=ok detail='' started directory
    [ $(( index % 4 )) -eq 0 ] || return 0
    directory=$evidence/standby
    started=$(date +%s)
    home_index=$(node_loss_node_of soak-standby) || home_index=
    standby=$(node_loss_standby_json "$directory/.diagnostics.json")
    standby_node=$(python3 -c 'import json, sys; print((json.loads(sys.argv[1]) or {}).get("node") or "")' "$standby" 2> /dev/null)
    standby_node=$(node_index "$standby_node" 2> /dev/null) || standby_node=
    if [ -z "$home_index" ] || [ -z "$standby_node" ] || [ "${down[home_index]}" = 1 ] || [ "${down[standby_node]}" = 1 ]; then
        event --phase feature:standby:probe --verdict skip --detail "cycle $index: no home and standby both up ($standby)"
        return 0
    fi
    open_window standby-probe 0 "$standby_node"
    if standby_cut "$standby_node" "$home_index" on > "$directory/cut-$index.log" 2>&1; then
        fired=$(standby_wait_alert "$home_index" firing "$(feature_wait "$standby_cut_seconds")")
        [ "$fired" != - ] || { verdict=fail; detail="standby_stale didn't fire within $standby_cut_seconds s of the cut"; }
    else
        verdict=fail
        detail="couldn't cut ${vm[standby_node]} off ${vm[home_index]}: $(tail -n 1 "$directory/cut-$index.log")"
    fi
    if ! standby_cut "$standby_node" "$home_index" off >> "$directory/cut-$index.log" 2>&1; then
        verdict=fail
        detail="${detail:+$detail; }the cut on ${vm[standby_node]} wasn't removed"
    fi
    close_window close
    if [ "$verdict" = ok ]; then
        cleared=$(standby_wait_alert "$home_index" inactive "$(feature_wait "$standby_clear_seconds")")
        [ "$cleared" != - ] || { verdict=fail; detail="standby_stale still fired $standby_clear_seconds s after the heal"; }
    fi
    printf '%s probe home=%s standby=%s fired=%s cleared=%s %s %s\n' "$started" "${vm[home_index]}" "${vm[standby_node]}" \
        "$fired" "$cleared" "$verdict" "${detail:-fired while cut off, cleared once healed}" >> "$directory/probes.txt"
    if [ "$verdict" = ok ]; then
        feature_done standby probe "cycle $index: fired after $fired s, cleared $cleared s after the heal"
    else
        event --phase feature:standby:probe --verdict fail --detail "cycle $index: $detail"
    fi
}

feature_standby_budget() {
    if [ $(( $1 % 4 )) -eq 0 ]; then echo $(( standby_cut_seconds + standby_clear_seconds + 120 )); else echo 30; fi
}

feature_standby_plan() {
    [ $(( $1 % 4 )) -ne 0 ] || echo feature:standby:probe
}

# At every settle and heavy check: one sample of the copy and its alert.
feature_standby_collect() {
    local directory=$1 home_index standby alert=unknown window=false
    mkdir -p "$evidence/standby" || return 1
    home_index=$(node_loss_node_of soak-standby) || home_index=
    standby=$(node_loss_standby_json "$evidence/standby/.diagnostics.json")
    [ -z "$home_index" ] || [ "${down[home_index]}" = 1 ] || alert=$(standby_alert "$home_index")
    [ -z "${window_label:-}" ] || window=true
    printf '{"t": %s, "window": %s, "home": "%s", "standby": %s, "alert": "%s"}\n' "$(date +%s)" "$window" \
        "${home_index:+${vm[home_index]}}" "$standby" "$alert" >> "$evidence/standby/samples.jsonl"
    cp "$evidence/standby/samples.jsonl" "$directory/standby-samples.jsonl"
    [ ! -f "$evidence/standby/probes.txt" ] || cp "$evidence/standby/probes.txt" "$directory/standby-probes.txt"
}

# The harness stops early, or the lane is dropped: no cut stays in place.
feature_standby_finish() {
    local node
    for node in 1 2 3; do
        [ "${down[node]:-0}" = 0 ] || continue
        gsh "$node" "nft delete table inet $standby_table 2> /dev/null || true" > /dev/null 2>&1 || true
    done
}

feature_standby_teardown() { feature_delete standby soak-standby; }
