# shellcheck shell=bash
# The harness sets evidence, schedule and feature_checks_dir before it sources this.
# shellcheck disable=SC2154
# The capacity feature's hooks (the soak coverage plan's chunk A2, #2646):
# namespace quotas and autoscaling. capacity.toml beside this file has the
# workloads; scripts/release/soak_features/capacity.py judges what these
# hooks record. Sourcing this file defines functions and does nothing else.
#
# Each cycle's slot runs two probes, one after the other, and waits for each
# with the harness's wait_until, so the heavy checks and certificate
# rotations keep their cadence meanwhile:
#
#   quota      apply soak-quota-over (three replicas into a namespace with
#              room for two), sample until the council says the quota
#              blocks it, delete it, sample until it's gone
#   autoscale  (every cycle of a full schedule, every other one of a
#              compressed) make soak-autoscale burn for CAPACITY_BURN_SECONDS,
#              sample until it scales up, then until it's back at one, and a
#              minute more to see it stay there
#
# Each probe writes a timeline, one JSON object a line, to a file under
# $evidence/feature-capacity. A finished timeline moves to pending/, and the
# next settle or heavy check's collect hook moves it into that snapshot,
# where capacity.py judges it exactly once. The shell decides nothing about
# the verdict: it only knows when to stop waiting.

# Must match the `timeout` in soak-autoscale's command (capacity.toml).
CAPACITY_BURN_SECONDS=240
# The plan's deadlines: two replicas within five minutes of the burn's start,
# back to one within fifteen of its end, then a minute's watch for a flap.
CAPACITY_UP_SECONDS=300
CAPACITY_DOWN_SECONDS=900
CAPACITY_HOLD_SECONDS=60
# How long the quota probe waits for the block, and for the delete.
CAPACITY_QUOTA_SECONDS=120
CAPACITY_SAMPLE_EVERY=15
capacity_episode=

capacity_dir() {
    local directory=$evidence/feature-capacity
    mkdir -p "$directory/pending" && echo "$directory"
}

capacity_tool() {
    python3 "$feature_checks_dir/capacity.py" "$@"
}

# The over-quota app the quota probe applies: three replicas into a
# namespace that has room for two, so the scheduler must refuse it whole.
capacity_over_manifest() {
    cat <<'TOML'
[app.soak-quota-over]
namespace = "soak-quota"
image = "public.ecr.aws/docker/library/busybox@sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028"
command = ["/bin/sh", "-c", "trap 'exit 0' TERM; while true; do sleep 5; done"]
replicas = 3
cpu = "10m"
memory = "16Mi"
TOML
}

# capacity_note FILE EVENT [EXIT]: a harness step in a timeline.
capacity_note() {
    printf '{"t": %s, "event": "%s"%s}\n' "$(date +%s)" "$2" "${3:+, \"exit\": $3}" >> "$1"
}

# capacity_sample KIND FILE: ask the council and every node, add a sample to
# FILE, and print what the loop waits on (capacity.py says what).
capacity_sample() {
    local directory diagnostics instances
    directory=$(capacity_dir) || return 1
    diagnostics=$directory/.diagnostics.json
    instances=$directory/.instances.json
    api_get "$(api_node)" /v1/diagnostics/apps > "$diagnostics" 2>/dev/null || : > "$diagnostics"
    instances_json > "$instances" 2>/dev/null || : > "$instances"
    capacity_tool sample "$1" "$2" "$diagnostics" "$instances"
}

# A finished timeline waits in pending/ for the next check to collect it.
capacity_close() {
    local directory
    directory=$(capacity_dir) || return 1
    capacity_episode=
    mv "$1" "$directory/pending/"
}

capacity_autoscale_due() {
    [ "$schedule" != compressed ] || [ $(( $1 % 2 )) -eq 0 ]
}

capacity_quota_probe() {
    local index=$1 directory file status=waiting result=0 deadline
    directory=$(capacity_dir) || return 1
    file=$directory/quota-$index.jsonl
    : > "$file"
    capacity_episode=quota
    capacity_over_manifest > "$directory/quota-over.toml"
    rel apply -f "$directory/quota-over.toml" > "$directory/quota-apply-$index.log" 2>&1 || result=$?
    capacity_note "$file" apply "$result"
    deadline=$(( $(date +%s) + CAPACITY_QUOTA_SECONDS ))
    while :; do
        status=$(capacity_sample quota "$file") || status=unknown
        [ "$status" != blocked ] && [ "$(date +%s)" -lt "$deadline" ] || break
        wait_until $(( $(date +%s) + 5 ))
    done
    # A second look a sample later: blocked must stay blocked, not be a
    # moment before the scheduler's next pass places it.
    if [ "$status" = blocked ]; then
        wait_until $(( $(date +%s) + CAPACITY_SAMPLE_EVERY ))
        status=$(capacity_sample quota "$file") || status=unknown
    fi
    result=0
    rel delete soak-quota-over --namespace soak-quota > "$directory/quota-delete-$index.log" 2>&1 || result=$?
    capacity_note "$file" delete "$result"
    deadline=$(( $(date +%s) + CAPACITY_QUOTA_SECONDS ))
    local gone=unknown
    while :; do
        gone=$(capacity_sample quota "$file") || gone=unknown
        [ "$gone" != gone ] && [ "$(date +%s)" -lt "$deadline" ] || break
        wait_until $(( $(date +%s) + 5 ))
    done
    capacity_close "$file" || return 1
    if [ "$status" = blocked ] && [ "$gone" = gone ]; then
        feature_done capacity quota-probe "cycle $index: blocked, never placed, deleted"
    fi
}

capacity_autoscale_episode() {
    local index=$1 directory file replicas started now up='' down=''
    directory=$(capacity_dir) || return 1
    file=$directory/autoscale-$index.jsonl
    : > "$file"
    capacity_episode=autoscale
    replicas=$(capacity_sample autoscale "$file") || replicas=unknown
    if [ "$replicas" != 1 ]; then
        # Not at its minimum before any load: the last episode never came
        # down, or something else scaled it. capacity.py says which.
        capacity_note "$file" not-at-min
        capacity_close "$file"
        return 0
    fi
    if ! rel exec soak-autoscale touch /tmp/burn > "$directory/autoscale-exec-$index.log" 2>&1; then
        capacity_note "$file" burn-refused 1
        capacity_close "$file"
        return 1
    fi
    started=$(date +%s)
    capacity_note "$file" burn-start
    while :; do
        wait_until $(( $(date +%s) + CAPACITY_SAMPLE_EVERY ))
        replicas=$(capacity_sample autoscale "$file") || replicas=unknown
        now=$(date +%s)
        if [ -z "$up" ] && [[ $replicas =~ ^[0-9]+$ ]] && [ "$replicas" -ge 2 ]; then
            up=$(( now - started ))
            feature_done capacity autoscale-up "cycle $index: $replicas replicas $up s into the burn"
        fi
        if [ -z "$up" ]; then
            [ "$now" -lt $(( started + CAPACITY_UP_SECONDS )) ] || break
            continue
        fi
        # Back at one only counts once the burn is over: one while it burns
        # is a flap, which capacity.py finds in the timeline.
        if [ -z "$down" ] && [ "$replicas" = 1 ] && [ "$now" -ge $(( started + CAPACITY_BURN_SECONDS )) ]; then
            down=$now
            feature_done capacity autoscale-down "cycle $index: back to 1 replica $(( now - started - CAPACITY_BURN_SECONDS )) s after the burn"
        fi
        if [ -n "$down" ]; then
            [ "$now" -lt $(( down + CAPACITY_HOLD_SECONDS )) ] || break
        else
            [ "$now" -lt $(( started + CAPACITY_BURN_SECONDS + CAPACITY_DOWN_SECONDS )) ] || break
        fi
    done
    capacity_close "$file"
}

feature_capacity_want() {
    want+=(soak-quota-fits=1 soak-autoscale=1)
}

# A run that stopped mid-probe (a resume, say) can leave the over-quota app
# behind: blocked for good, it would raise `quota-blocked` until the run fails.
capacity_clean() {
    rel delete soak-quota-over --namespace soak-quota > /dev/null 2>&1 || true
}

feature_capacity_applied() {
    capacity_clean
}

feature_capacity_cycle() {
    local index=$1 status=0
    capacity_quota_probe "$index" || status=1
    if capacity_autoscale_due "$index"; then
        capacity_autoscale_episode "$index" || status=1
    fi
    capacity_episode=
    return "$status"
}

feature_capacity_plan() {
    echo feature:capacity:quota-probe
    if capacity_autoscale_due "$1"; then
        echo feature:capacity:autoscale-up
        echo feature:capacity:autoscale-down
    fi
}

# Every settle and heavy check: what the council says about the feature's
# apps, which probe (if any) is running, and the timelines finished since
# the last check.
feature_capacity_collect() {
    local snapshot=$1 directory record
    directory=$(capacity_dir) || return 1
    api_get "$(api_node)" /v1/diagnostics/apps > "$snapshot/capacity-apps.json" 2>/dev/null \
        || rm -f "$snapshot/capacity-apps.json"
    printf '%s\n' "${capacity_episode:-none}" > "$snapshot/capacity-episode.txt"
    for record in "$directory"/pending/*.jsonl; do
        [ -f "$record" ] || continue
        mv "$record" "$snapshot/capacity-${record##*/}" || return 1
    done
}

feature_capacity_finish() {
    capacity_clean
}

# Dropped at setup (feature-layer.sh): capacity.toml's two apps go too.
feature_capacity_teardown() {
    capacity_clean
    feature_delete capacity soak-quota/soak-quota-fits soak-autoscale
}
