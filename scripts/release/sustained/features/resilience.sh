# shellcheck shell=bash
# shellcheck disable=SC2154  # evidence, repository, ca, api_port, vm, down and the helpers are qualify-sustained.sh's
# shellcheck disable=SC2034  # avoid is the harness's: api_node keeps off that node
# The resilience assessment lane's hooks (#631, the 0.4.2 plan's groups 6
# and 8; soak_features/resilience.py says what the checker proves). Sourcing
# this file defines functions and does nothing else.
#
# The lane compares what `GET /v1/resilience` predicts for losing a node
# with what losing it does. The failover lane's slot loses soak-standby's
# home on its node-loss cycles (node_loss_cycle: odd ones, or 1, 5, ...
# compressed), and calls node_loss_begin, node_loss_sample and
# node_loss_end (sustained/node-loss.sh) around it. Without the failover
# lane, this lane's own slot does the same on those cycles with a node the
# run's seed picks, powered off for resilience_hold seconds. Each loss is a
# line in $evidence/resilience/losses.jsonl.
#
# The lane also applies soak-spread, two replicas with `survive_node_loss =
# true`, from its own manifest once the cluster runs, so the assessment
# always has a declared goal to answer for.

# shellcheck source=../node-loss.sh
. "$repository/scripts/release/sustained/node-loss.sh"

# NODE_LOSS_HOLD in soak_features/resilience.py.
resilience_hold=210

resilience_manifest() {
    cat <<'TOML'
[app.soak-spread]
image = "public.ecr.aws/docker/library/busybox@sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028"
memory = "4Mi-16Mi"
command = ["/bin/sh", "-c", "trap 'exit 0' TERM; while true; do sleep 1; done"]
replicas = 2

[app.soak-spread.placement]
survive_node_loss = true
TOML
}

# The HTTP status of GET PATH on NODE's API (000 for no answer).
resilience_status() {
    curl -s -o /dev/null -w '%{http_code}' --max-time 20 --cacert "$ca" -H @"$evidence/.auth-header" \
        --connect-to "${vm[$1]}:9117:127.0.0.1:$(( api_port + $1 - 1 ))" "https://${vm[$1]}:9117$2" || true
}

feature_resilience_applied() {
    local directory=$evidence/resilience code
    mkdir -p "$directory" || return 1
    # 200, or 503 while the leader can't assess; a candidate without the
    # assessment has no route.
    code=$(resilience_status "$(api_node)" /v1/resilience)
    case $code in
        200|503) ;;
        *) echo "the candidate has no resilience assessment (0.4.2 group 6: GET /v1/resilience answered $code)" >&2; return 1 ;;
    esac
    resilience_manifest > "$directory/soak-spread.toml" || return 1
    rel apply --wait --timeout 300s -f "$directory/soak-spread.toml" > "$directory/apply.log" 2>&1
}

feature_resilience_cycle() {
    local index=$1 node deadline
    node_loss_cycle "$index" || return 0
    # The failover lane's slot makes this cycle's loss.
    ! node_loss_active failover || return 0
    node=$(random_between resilience-node 1 3)
    if [ "${down[node]}" = 1 ]; then
        event --phase feature:resilience:loss --verdict skip --detail "cycle $index: ${vm[node]} is down"
        return 0
    fi
    say "feature resilience: power off ${vm[node]} for $resilience_hold s"
    open_window resilience-power-off 1 "$node"
    avoid=$node
    node_loss_begin "$node" resilience
    power_off "$node"
    event --phase fault:resilience-power-off --target "${vm[node]}" --command 'limactl stop --force' --detail "held $resilience_hold s"
    deadline=$(( $(date +%s) + resilience_hold ))
    while [ "$(date +%s)" -lt "$deadline" ]; do
        node_loss_sample "$node"
        sleep 5
    done
    power_on "$node" || event --phase fault:resilience-power-off --target "${vm[node]}" --verdict fail --detail 'relish local start failed'
    node_loss_end "$node"
    settle fault:resilience-power-off 480 probation || true
    avoid=0
}

feature_resilience_budget() {
    if node_loss_cycle "$1" && ! node_loss_active failover; then echo $(( resilience_hold + 600 + 480 + 60 )); else echo 30; fi
}

feature_resilience_plan() {
    ! node_loss_cycle "$1" || echo feature:resilience:loss
}

feature_resilience_collect() {
    local directory=$1
    [ ! -f "$evidence/resilience/losses.jsonl" ] || cp "$evidence/resilience/losses.jsonl" "$directory/resilience-losses.jsonl"
}

feature_resilience_finish() {
    local node
    for node in 1 2 3; do
        [ "${down[node]:-0}" = 1 ] || continue
        power_on "$node" || true
    done
}

feature_resilience_teardown() { feature_delete resilience soak-spread; }
