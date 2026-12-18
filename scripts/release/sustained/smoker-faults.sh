# shellcheck shell=bash
# The harness sets the globals these functions read (evidence, vm, hold_min
# and the rest), and api_node reads the avoid they set.
# shellcheck disable=SC2154,SC2034
# Smoker's node and disk faults, and faults on the job campaign's own runs,
# for qualify-sustained.sh (the soak coverage plan's chunk E, #2646). Sourcing
# this file only defines functions and settings. The slots use the harness's
# helpers: rel, gsh, event, check, say, open_window, settle, wait_until,
# random_between, random_follower, instances_json, record_failure and
# job_mark_fault, and its evidence, smoker_tool, job_controller, vm, down,
# avoid, hold_min and hold_max.
#
# slot_smoker runs once a cycle, after the chaos slot, and takes the kinds in
# turn, so a compressed run's four cycles and an 8-hour final's eight reach
# every one:
#
#   disk-io        throttles soak-writer's disk I/O to 1 Mbit/s (its node's
#                  io.max) while it writes and fsyncs its volume
#   node-pressure  bounded CPU and memory pressure on a follower
#   node-drain     withdraws a follower's scheduler readiness; nothing new may
#                  be placed there while it lasts
#   node-kill      quiesces a follower's gossip, Raft and reporting, so the
#                  others see it fail, then lets it back
#
# Node faults never aim at the leader: Smoker's leader rail refuses them, and
# the leader-kill slot already covers losing it. Each fault is held for the
# schedule's fault hold, cleared by id and settled under the soak's usual
# settle rules, so the data checks (writer, Redis, policies) judge it like any
# other fault. What each was seen to do is an `effect:` event; a fault that
# can't be injected, or whose effect isn't seen, is a failure on probation.

smoker_kinds=(disk-io node-pressure node-drain node-kill)
smoker_index=0
# Node pressure on a 2 GiB, 2 vCPU soak node: 40% of the CPUs, and memory
# use up to 70%, which leaves the node about 600 MiB, over the plan's 384 MiB
# stop rule. A node already over 70% gets no extra memory pressure.
smoker_pressure_cpu=40
smoker_pressure_memory=70
# The throttle on soak-writer's disk: 1 Mbit/s, 125,000 bytes a second.
smoker_disk_limit=1mbps

# The node-pressure helper's cgroups (src/smoker/node_pressure.rs), read in the guest.
# shellcheck disable=SC2016  # expanded in the guest
smoker_pressure_report='for d in /sys/fs/cgroup/reliaburger-chaos/fault-*; do [ -d "$d" ] && echo "${d##*/} cpu.max $(cat "$d/cpu.max") memory.max $(cat "$d/memory.max")"; done; grep MemAvailable /proc/meminfo'

smoker_kind() { echo "${smoker_kinds[$1 % ${#smoker_kinds[@]}]}"; }

# A new check's failure: recorded, never failing the run (decision 2).
smoker_failure() { record_failure "$1" "$2" "${last_snapshot:-}" '' '' probation; }

# The node (index) an app's running instance is on.
smoker_app_node() {
    instances_json > "$evidence/.smoker-instances.json" 2>/dev/null || return 1
    node_index "$(python3 "$smoker_tool" app-node "$evidence/.smoker-instances.json" "$1")"
}

# smoker_inject KIND NODE DURATION: the `relish fault` that injects KIND.
smoker_inject() {
    local kind=$1 node=$2 duration=$3
    case $kind in
        disk-io) rel --output json fault disk-io soak-writer "$smoker_disk_limit" --duration "$duration" \
                     --acknowledge --reason v02 ;;
        node-pressure) rel --output json fault node-pressure "${vm[node]}" --cpu "$smoker_pressure_cpu%" \
                           --memory "$smoker_pressure_memory%" --duration "$duration" --acknowledge --reason v02 ;;
        node-drain|node-kill) rel --output json fault "$kind" "${vm[node]}" --duration "$duration" \
                                  --acknowledge --reason v02 ;;
    esac
}

# smoker_seen KIND NODE: what the fault does, read from the node. Prints a
# line for the record; fails when the effect isn't there.
smoker_seen() {
    local kind=$1 node=$2 seen
    case $kind in
        # A throttled cgroup's io.max names a byte rate; an unthrottled one is empty.
        disk-io) seen=$(gsh "$node" "grep -rsH --include=io.max -E 'bps=[0-9]' /sys/fs/cgroup" 2>&1) || true
                 printf '%s\n' "${seen:-no throttled io.max under /sys/fs/cgroup}"
                 [[ $seen == *bps=* ]] ;;
        node-pressure) seen=$(gsh "$node" "$smoker_pressure_report" 2>&1) || true
                       printf '%s\n' "$seen"
                       [[ $seen == *cpu.max* ]] ;;
    esac
}

# smoker_watch KIND NODE: one look during the hold. A killed node must be seen
# to fail; a drained node must take no new instance.
smoker_watch() {
    local kind=$1 node=$2 state placed
    case $kind in
        node-kill)
            [ -z "$smoker_failed_seen" ] || return 0
            rel --output json nodes > "$evidence/.smoker-nodes.json" 2>/dev/null || return 0
            state=$(python3 "$smoker_tool" node-state "$evidence/.smoker-nodes.json" "${vm[node]}") || return 0
            [ "$state" = alive ] || smoker_failed_seen="${vm[node]} $state after $(( $(date +%s) - smoker_injected_at )) s" ;;
        node-drain)
            instances_json > "$evidence/.smoker-drain-after.json" 2>/dev/null || return 0
            placed=$(python3 "$smoker_tool" placed "$evidence/.smoker-drain-before.json" \
                "$evidence/.smoker-drain-after.json" "${vm[node]}") || smoker_misplaced="$placed"
            smoker_placed=$placed ;;
    esac
}

slot_smoker() {
    local kind node hold result=0 output id log_name
    kind=$(smoker_kind "$smoker_index")
    smoker_index=$(( smoker_index + 1 ))
    log_name=smoker-$kind-$smoker_index
    output=$evidence/snapshots/$log_name.log
    hold=$(random_between smoker-hold "$hold_min" "$hold_max")
    if [ "$kind" = disk-io ]; then
        node=$(smoker_app_node soak-writer) || node=2
    else
        node=$(random_follower)
    fi
    say "fault: smoker $kind on ${vm[node]} for $hold s"
    open_window "smoker-$kind" 0 "${vm[node]}"
    # The API calls go through another node: a killed node's own API answers,
    # but nothing it says about the cluster is current.
    avoid=$node
    smoker_failed_seen='' smoker_misplaced='' smoker_placed=''
    case $kind in
        node-drain) instances_json > "$evidence/.smoker-drain-before.json" 2>/dev/null || true ;;
        node-kill)
            # The others may replace what runs there and the node stop its own
            # copies when it returns; a restart that causes is the harness's.
            instances_json > "$evidence/.smoker-instances.json" 2>/dev/null || true
            for id in $(python3 "$smoker_tool" instances-on "$evidence/.smoker-instances.json" "${vm[node]}" 2>/dev/null); do
                check expect "$evidence" workload-restart "$id"
            done ;;
    esac
    case $kind in node-kill|node-pressure) job_mark_fault "$node" "${current_slot%%:*}:smoker-$kind" ;; esac
    # Held for the hold; the fault's own duration is a backstop if the clear fails.
    smoker_inject "$kind" "$node" "$(( hold + 60 ))s" > "$output" 2>&1 || result=$?
    smoker_injected_at=$(date +%s)
    event --phase "fault:smoker-$kind" --target "${vm[node]}" --exit "$result" --command "$kind" \
        --detail "held $hold s" --verdict "$([ "$result" -eq 0 ] && echo ok || echo fail)"
    if [ "$result" -ne 0 ]; then
        smoker_failure "smoker-$kind" "could not inject $kind on ${vm[node]}: $(tail -n 2 "$output" | tr '\n' ' ' | cut -c1-200)"
    else
        smoker_hold "$kind" "$node" "$hold" "$log_name"
        smoker_clear "$kind" "$node" "$output"
    fi
    settle "fault:smoker-$kind" 300 || true
    avoid=0
}

# smoker_hold KIND NODE HOLD LOG: hold the fault, watching it, and record what it did.
smoker_hold() {
    local kind=$1 node=$2 hold=$3 log_name=$4 until next detail verdict=ok
    case $kind in
        disk-io|node-pressure)
            detail=$(smoker_seen "$kind" "$node") || verdict=fail ;;
    esac
    until=$(( smoker_injected_at + hold ))
    # Watch at least once: the hold ends on a whole second, so a clock tick right after the
    # injection could otherwise end it before the first look ("no listing").
    while :; do
        next=$(( $(date +%s) + 5 ))
        wait_until $(( next < until ? next : until ))
        smoker_watch "$kind" "$node"
        [ "$(date +%s)" -lt "$until" ] || break
    done
    case $kind in
        node-kill)
            if [ -n "$smoker_failed_seen" ]; then detail="seen as $smoker_failed_seen"
            else verdict=fail; detail="${vm[node]} was never seen other than alive in $hold s"; fi ;;
        node-drain)
            if [ -n "$smoker_misplaced" ]; then verdict=fail; detail="placed on the drained ${vm[node]}: $smoker_misplaced"
            else detail="no new instance on ${vm[node]} in $hold s (${smoker_placed:-no listing})"; fi ;;
    esac
    detail=$(printf '%s' "$detail" | tr '\n' ' ' | cut -c1-200)
    event --phase "effect:smoker-$kind" --target "${vm[node]}" --verdict "$verdict" --detail "$detail"
    [ "$verdict" = ok ] || smoker_failure "smoker-$kind" "$kind on ${vm[node]}: $detail; see $log_name.log"
}

# smoker_clear KIND NODE OUTPUT: lift the fault the injection in OUTPUT made.
smoker_clear() {
    local kind=$1 node=$2 output=$3 id
    if [ "$kind" = disk-io ]; then
        rel fault clear soak-writer --namespace default >> "$output" 2>&1 && return 0
    elif id=$(python3 "$smoker_tool" fault-id "$output" 2>/dev/null); then
        rel fault clear "$id" --node "${vm[node]}" --acknowledge >> "$output" 2>&1 && return 0
    fi
    smoker_failure "smoker-$kind" "could not clear $kind on ${vm[node]}; it expires at its duration"
}

# Faults on the job campaign's runs, in the jobs tiers (those with node
# faults): a cycle kills two running attempts of a long work run, the next
# pauses one for 30 s. A killed command in a reusable executor is a failed
# attempt and retries; a paused one carries on. The controller checks the run
# task by task when it drains (job_soak.py: account_job_faults).
job_fault_kinds=(kill pause)
job_fault_index=0
# How many runs a fault tries. The controller's snapshot is a few seconds old,
# so the run it picks may have finished its last commands before the fault
# lands; Bun then rejects the fault for "no running instances", and the slot
# moves to another run.
job_fault_tries=3
job_fault_kind() { echo "${job_fault_kinds[$1 % ${#job_fault_kinds[@]}]}"; }

slot_job_fault() {
    local kind target name id mode result output missed=() try exclude=() note='' landed=''
    kind=$(job_fault_kind "$job_fault_index")
    job_fault_index=$(( job_fault_index + 1 ))
    for (( try = 1; try <= job_fault_tries; try++ )); do
        exclude=()
        [ "${#missed[@]}" -eq 0 ] || for name in "${missed[@]}"; do exclude+=(--exclude "$name"); done
        if ! target=$(python3 "$job_controller" fault-target "$evidence/jobs" "$kind" ${exclude[@]+"${exclude[@]}"}); then
            if [ "${#missed[@]}" -eq 0 ]; then
                event --phase "fault:job-$kind" --verdict skipped --detail 'no long work run had attempts running'
                return 0
            fi
            break
        fi
        read -r name id mode <<< "$target"
        output=$evidence/snapshots/job-fault-$kind-$job_fault_index.log
        [ "$try" -eq 1 ] || output=$evidence/snapshots/job-fault-$kind-$job_fault_index-try$try.log
        say "fault: job $kind on $mode run $name"
        [ "$try" -gt 1 ] || open_window "job-$kind"
        result=0
        case $kind in
            kill) rel --output json fault kill "$name" --count 2 --acknowledge --reason v02 > "$output" 2>&1 || result=$? ;;
            pause) rel --output json fault pause "$name" --duration 30s --acknowledge --reason v02 > "$output" 2>&1 || result=$? ;;
        esac
        # A run that ended under the fault is a miss, not a refusal: Bun had
        # nothing of it to signal. Any other refusal is the fault's failure.
        if [ "$result" -ne 0 ] && grep -qE "no running instances of $name([^-0-9a-z]|\$)" "$output"; then
            missed+=("$name")
            continue
        fi
        landed=1
        [ "${#missed[@]}" -eq 0 ] || note=" (${missed[*]} had no commands running)"
        [ "$result" -ne 0 ] || python3 "$job_controller" fault-mark "$evidence/jobs" "$kind" "$name" "$id" "$mode" \
            || event --phase harness-error --target jobs --detail "could not mark the $kind on $name"
        event --phase "fault:job-$kind" --target "$name" --exit "$result" --command "$kind" --detail "$mode run $id$note" \
            --verdict "$([ "$result" -eq 0 ] && echo ok || echo fail)"
        [ "$result" -eq 0 ] || smoker_failure "job-$kind" "could not $kind $name: $(tail -n 2 "$output" | tr '\n' ' ' | cut -c1-200)"
        break
    done
    if [ -z "$landed" ]; then
        event --phase "fault:job-$kind" --verdict skipped \
            --detail "every run it tried had no commands running when the fault landed: ${missed[*]}"
        settle "fault:job-$kind" 300 || true
        return 0
    fi
    # The pause lifts itself after 30 s; the clear is a backstop.
    [ "$kind" != pause ] || wait_until $(( $(date +%s) + 35 ))
    rel fault clear "$name" > /dev/null 2>&1 || true
    settle "fault:job-$kind" 300 || true
}
