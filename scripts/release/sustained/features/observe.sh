# shellcheck shell=bash
# The `observe` soak feature's hooks (the soak coverage plan's chunk F): the
# pull-through cache, the event stream, and alerts with their webhooks.
# Sourcing this file only defines functions and their constants;
# soak_features/observe.py reads what they collect.
#
# Alerts: every guest runs soak_alert_receiver.py as a systemd unit on its
# private address, TCP 8190, with a secret this run makes. Each node's
# `[alerts] destinations` lists all three receivers, its own first: Bun posts
# to them one after another, and a receiver that doesn't answer holds the
# next one back by its three attempts, while a node's own receiver is up
# whenever the node is. The job in observe.toml fails every 15 minutes, so
# the leader has a job_run_failed to send at known times.

# The harness (qualify-sustained.sh) sources this and owns evidence, vm,
# address, down, limactl, repository and podinfo.
# shellcheck disable=SC2154
observe_port=8190
observe_guest=/var/lib/reliaburger/soak-observe
# Settle and heavy checks that ask `relish events` about one harness action.
observe_event_tries=6
# How long the last heavy check waits for every firing alert's resolve.
observe_resolve_wait=300
observe_installed=false
observe_action=
observe_action_tries=0
observe_waited=false

# The run's HMAC secret, made once and kept with the evidence.
observe_secret() {
    local file=$evidence/observe/.secret
    if [ ! -s "$file" ]; then
        mkdir -p "$evidence/observe" && chmod 700 "$evidence/observe" || return 1
        (umask 077; openssl rand -hex 32 > "$file") || return 1
    fi
    cat "$file"
}

# observe_destinations NODE SECRET: NODE's destinations as one TOML array,
# its own receiver first.
observe_destinations() {
    local node=$1 secret=$2 i list='' separator=''
    for i in "$node" $(( node % 3 + 1 )) $(( (node + 1) % 3 + 1 )); do
        list+="$separator{type = \"webhook\", url = \"http://${address[i]}:$observe_port/alerts\", secret = \"$secret\"}"
        separator=', '
    done
    printf '[%s]\n' "$list"
}

# observe_install NODE SECRET: the receiver and its unit on NODE.
observe_install() {
    local node=$1 secret=$2
    with_timeout 30 "$limactl" copy "$repository/scripts/release/soak_alert_receiver.py" "${vm[node]}:/var/tmp/" > /dev/null || return 1
    gsh_in "$node" "${address[node]}" "$observe_port" "$observe_guest" < <(printf 'secret=%s\n' "$secret"; cat <<'GUEST'
set -e
umask 077
root=$3
mkdir -p "$root"
chmod 700 "$root"
install -m 600 /var/tmp/soak_alert_receiver.py "$root/"
rm -f /var/tmp/soak_alert_receiver.py
printf '%s\n' "$secret" > "$root/.secret"
cat > /etc/systemd/system/reliaburger-soak-alerts.service <<UNIT
[Unit]
Description=Soak alert webhook receiver
After=network-online.target
[Service]
ExecStart=/usr/bin/python3 $root/soak_alert_receiver.py serve --address $1 --port $2 --secret-file $root/.secret --log $root/deliveries.jsonl
Restart=always
RestartSec=1
UMask=0077
MemoryMax=32M
TasksMax=16
[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable --now reliaburger-soak-alerts.service > /dev/null
GUEST
    )
}

# Every receiver before the first node gets its destinations, so no node
# posts to one that isn't there yet. The checks are on probation, so a
# receiver that won't install is recorded and the soak goes on: the alert
# rows will show what it cost.
feature_observe_configure() {
    local node=$1 secret i
    secret=$(observe_secret) || return 1
    if [ "$observe_installed" != true ]; then
        for i in 1 2 3; do
            observe_install "$i" "$secret" || event --phase observe:receiver --target "${vm[i]}" --verdict fail --detail 'the alert receiver did not install'
        done
        observe_installed=true
        meta deviations+ "node.toml \`[alerts] destinations\` lists an HMAC-signed webhook receiver on every node's private address, TCP $observe_port, the node's own first (soak_alert_receiver.py, a systemd unit); the job \`soak-observe-fail\` fails on purpose every 15 minutes"
    fi
    settings+=("alerts.destinations=$(observe_destinations "$node" "$secret")")
}

# Each receiver answers from node 1, so the nodes can reach each other's.
# One that doesn't is recorded, not a stopped setup (probation, as above).
feature_observe_applied() {
    local i
    for i in 1 2 3; do
        if gsh 1 "python3 -c 'import sys, urllib.request; urllib.request.urlopen(sys.argv[1], timeout=5)' http://${address[i]}:$observe_port/health" > /dev/null; then
            event --phase observe:receiver --target "${vm[i]}" --verdict ok
        else
            say "observe: the alert receiver on ${vm[i]} doesn't answer from ${vm[1]}"
            event --phase observe:receiver --target "${vm[i]}" --verdict fail --detail "no answer from ${vm[1]}"
        fi
    done
}

# Dropped at setup (feature-layer.sh): the job that fails on purpose goes,
# so its failures stop. The receivers stay: the nodes' node.toml still
# names them.
feature_observe_teardown() {
    feature_delete observe soak-observe-fail
}

feature_observe_collect() {
    local directory=$1 kind=$2
    observe_events "$directory"
    [ "$kind" = heavy ] || return 0
    observe_images "$directory"
    api_get "$(api_node)" /v1/jobs/definitions > "$directory/observe-definitions.json" 2> /dev/null || rm -f "$directory/observe-definitions.json"
    # The drain has begun, so this is the last heavy check: give every firing
    # alert time to resolve now the load has gone.
    if [ -n "$(meta_get job_stop_at)" ] && [ "$observe_waited" != true ]; then
        observe_waited=true
        observe_wait_resolved "$directory"
    fi
    observe_deliveries "$directory"
}

# The newest harness action that should leave a cluster event: a fault slot's
# own event (not its settle, nor one that failed), as TS<tab>PHASE<tab>DETAIL.
observe_last_action() {
    tail -n 400 "$evidence/events.jsonl" 2> /dev/null | python3 -c '
import json, sys
last = None
for line in sys.stdin:
    try:
        event = json.loads(line)
    except ValueError:
        continue
    if event.get("phase", "").startswith("fault:") and "settle_seconds" not in event and event.get("verdict") not in ("fail", "settled", "skipped"):
        last = event
if last:
    print("%s\t%s\t%s" % (last.get("ts", 0), last["phase"], last.get("detail", "").replace("\t", " ")))
'
}

# What ACTION (a fault phase) should leave in `relish events`, as JSON: the
# kind, app and fault type of its event, or, for a Bun kill or a power-off,
# which no event names, every member answering. Nothing for the rest.
observe_expectation() {
    local app='' fault_type=''
    case $1 in
        fault:chaos-kill) app=frontend fault_type=Kill ;;
        fault:chaos-delay) app=frontend fault_type=Delay ;;
        fault:chaos-partition) app=soak-redis fault_type=Partition ;;
        fault:chaos-pause) app=frontend fault_type=Pause ;;
        fault:chaos-drop) app=frontend fault_type=Drop ;;
        fault:chaos-dns) app=soak-redis fault_type=DnsNxdomain ;;
        fault:chaos-cpu) app=frontend fault_type=CpuStress ;;
        fault:chaos-memory) app=frontend fault_type=MemoryPressure ;;
        fault:deploy-kill) printf '{"kind": "deploy", "app": "soak-identity"}\n'; return 0 ;;
        fault:bun-kill-*|fault:power-off) printf '{"members": true}\n'; return 0 ;;
        *) return 1 ;;
    esac
    printf '{"kind": "fault", "app": "%s", "fault_type": "%s"}\n' "$app" "$fault_type"
}

# At each settle and heavy check, up to observe_event_tries times an action:
# the action and what `relish events` says about it.
observe_events() {
    local directory=$1 line ts phase detail expect app
    line=$(observe_last_action) || return 0
    [ -n "$line" ] || return 0
    IFS=$'\t' read -r ts phase detail <<< "$line"
    expect=$(observe_expectation "$phase") || return 0
    if [ "$ts:$phase" != "$observe_action" ]; then
        observe_action=$ts:$phase
        observe_action_tries=0
    fi
    [ "$observe_action_tries" -lt "$observe_event_tries" ] || return 0
    observe_action_tries=$(( observe_action_tries + 1 ))
    python3 -c 'import json, sys; print(json.dumps(dict(ts=int(sys.argv[1]), phase=sys.argv[2], detail=sys.argv[3], expect=json.loads(sys.argv[4]))))' \
        "$ts" "$phase" "$detail" "$expect" > "$directory/observe-action.json"
    app=$(python3 -c 'import json, sys; print(json.loads(sys.argv[1]).get("app", ""))' "$expect")
    if [ -n "$app" ]; then
        rel_budget=30 rel --output json events --app "$app" --limit 200 > "$directory/observe-events.json" 2> "$directory/observe-events.err" || true
    else
        rel_budget=30 rel --output json events --limit 1 > "$directory/observe-events.json" 2> "$directory/observe-events.err" || true
    fi
}

# Every digest-pinned upstream image the soak applies, and each live node's
# image listing.
observe_images() {
    local directory=$1 i
    { grep -hoE '[a-z0-9.-]+\.[a-z]+(:[0-9]+)?/[A-Za-z0-9._/-]+@sha256:[0-9a-f]{64}' "$evidence/workloads.toml" "$podinfo" 2> /dev/null || true; } \
        | LC_ALL=C sort -u > "$directory/observe-expected-images.txt"
    for i in 1 2 3; do
        [ "${down[i]}" = 0 ] || continue
        api_get "$i" /v1/images > "$directory/observe-images-${vm[i]}.json" 2> /dev/null || rm -f "$directory/observe-images-${vm[i]}.json"
        observe_platform "$i" > "$directory/observe-platform-${vm[i]}.txt" 2> /dev/null || rm -f "$directory/observe-platform-${vm[i]}.txt"
    done
}

# The platform NODE pulls (linux/arm64 or linux/amd64), asked once. The cache
# keeps the layers of the platforms its nodes pull, and only the index entry
# of the rest (docs/manual/11_images-and-volumes.md), so that's what each
# node's listing must have.
observe_platform_of=()
observe_platform() {
    local node=$1 machine
    if [ -z "${observe_platform_of[node]:-}" ]; then
        machine=$(gsh "$node" 'uname -m') || return 1
        case $machine in
            aarch64|arm64) observe_platform_of[node]=linux/arm64 ;;
            x86_64|amd64) observe_platform_of[node]=linux/amd64 ;;
            *) return 1 ;;
        esac
    fi
    echo "${observe_platform_of[node]}"
}

# Each live node's receiver log.
observe_deliveries() {
    local directory=$1 i
    for i in 1 2 3; do
        [ "${down[i]}" = 0 ] || continue
        gsh "$i" "cat $observe_guest/deliveries.jsonl 2> /dev/null || true" > "$directory/observe-alerts-${vm[i]}.jsonl" \
            || rm -f "$directory/observe-alerts-${vm[i]}.jsonl"
    done
}

# Until no metric alert's last delivery is a firing, or observe_resolve_wait
# seconds: the receiver's own `unresolved` reads the logs.
observe_wait_resolved() {
    local directory=$1 deadline=$(( $(date +%s) + observe_resolve_wait )) logs=$1/observe-wait
    mkdir -p "$logs"
    while :; do
        observe_deliveries "$logs"
        python3 "$repository/scripts/release/soak_alert_receiver.py" unresolved "$logs"/observe-alerts-*.jsonl > "$logs/unresolved.txt" && break
        [ "$(date +%s)" -lt "$deadline" ] || break
        sleep 20
    done
    event --phase observe:resolve-wait --detail "$(wc -l < "$logs/unresolved.txt" | tr -d ' ') unresolved after $(( observe_resolve_wait - deadline + $(date +%s) )) s"
}
