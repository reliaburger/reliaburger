# shellcheck shell=bash
# shellcheck disable=SC2154  # vm, down, evidence, features_dir, ca and api_port are qualify-sustained.sh's
# The soak kitchen's hooks (the soak coverage plan's chunk A1; kitchen.toml
# says what the two apps do, soak_features/kitchen.py what the checker
# proves). Sourcing this file defines functions and does nothing else.
#
# The kitchen keeps a generation of its own, which only its cycle slot
# rolls, outside fault windows. Its apps come from kitchen.toml's template
# with a `[use.soak-kitchen]` that kitchen_manifest adds: the core's applies
# carry the template alone, which expands to nothing, so they never roll
# the kitchen and never undo a roll of its own.

# The host path both apps mount, on every node.
kitchen_host_path=/srv/soak-kitchen
# How long a roll may take before it counts as failed.
kitchen_roll_budget=300
# The probe each node's /v1/exec runs in its soak-kitchen instance: what the
# instance is (its start nonce and generation), its runtime knobs, its
# sidecar's nonce and the app's last fetch of it, and the node's token as
# the host path shows it. One `key=value` a line.
# shellcheck disable=SC2016  # expanded in the instance, not here
kitchen_probe='read nonce generation < /tmp/kitchen-id
echo "nonce=$nonce"
echo "generation=$generation"
echo "capeff=$(awk "/^CapEff:/ {print \$2}" /proc/1/status)"
echo "somaxconn=$(cat /proc/sys/net/core/somaxconn)"
if [ -c /dev/fuse ]; then echo fuse=char; else echo fuse=missing; fi
echo "helper=$(wget -q -T 3 -O - http://127.0.0.1:8081/nonce 2>/dev/null)"
echo "helper_last=$(cat /tmp/helper-last 2>/dev/null)"
echo "token=$(cat /kitchen/token 2>/dev/null)"
echo "now=$(date +%s)"'
# What each node shows of the kitchen, read as root on the node: its clock,
# Bun's PID (a change means Bun restarted under the running apps), the
# token and heartbeat, then both journals.
# shellcheck disable=SC2016
kitchen_node_report='d=/srv/soak-kitchen
echo "now=$(date +%s)"
echo "bun_pid=$(systemctl show -p MainPID --value reliaburger.service)"
echo "token=$(cat $d/token 2>/dev/null)"
echo "heartbeat=$(cat $d/heartbeat 2>/dev/null)"
echo "@@ kitchen.log"
tail -n 2000 $d/kitchen.log 2>/dev/null
echo "@@ pantry.log"
tail -n 2000 $d/pantry.log 2>/dev/null
true'

# The JSON body of an exec that runs the probe.
kitchen_probe_request() {
    python3 -c 'import json, sys; print(json.dumps({"command": ["/bin/sh", "-c", sys.argv[1]]}))' "$kitchen_probe"
}

# The probe's lines from an exec's JSON answer on stdin, then probe_error=...
# when the probe didn't run cleanly.
kitchen_probe_lines() {
    python3 -c '
import json, sys
try:
    answer = json.load(sys.stdin)
except ValueError:
    answer = None
if not isinstance(answer, dict):
    print("probe_error=the exec answer is not JSON"); raise SystemExit
sys.stdout.write(str(answer.get("output") or ""))
if answer.get("exit_code") != 0:
    print("\nprobe_error=the probe exited %s" % answer.get("exit_code"))'
}

# Run the probe in NODE's soak-kitchen instance through NODE's own API, which
# runs only its local instances. `relish exec` falls back to another node's
# instance when NODE's isn't running (#2682), and the probe would read that
# node's host path under NODE's name. Prints the agent's JSON answer.
kitchen_exec() {
    local node=$1
    kitchen_probe_request | curl -fsS --max-time 60 --cacert "$ca" -H @"$evidence/.auth-header" \
        -H 'Content-Type: application/json' --data-binary @- \
        --connect-to "${vm[node]}:9117:127.0.0.1:$(( api_port + node - 1 ))" \
        "https://${vm[node]}:9117/v1/exec/soak-kitchen/default"
}

# Each node allows the kitchen's host path and knobs, and gets an empty
# host path with a token naming the node. /dev/fuse must be there: the
# kernel's fuse module, which Ubuntu builds in, makes it.
feature_kitchen_configure() {
    local node=$1 token
    token="kitchen-${vm[node]}-$(openssl rand -hex 8)" || return 1
    settings+=(
        "storage.allowed_host_paths=[\"$kitchen_host_path\"]"
        'runtime.allowed_capabilities=["CAP_IPC_OWNER"]'
        'runtime.allowed_sysctls=["net.core.somaxconn"]'
        'runtime.allowed_devices=["/dev/fuse"]'
    )
    gsh "$node" "set -e
rm -rf $kitchen_host_path
mkdir -p $kitchen_host_path
chmod 0777 $kitchen_host_path
printf '%s\n' '$token' > $kitchen_host_path/token
chmod 0644 $kitchen_host_path/token
[ -c /dev/fuse ] || modprobe fuse
[ -c /dev/fuse ]" || return 1
    if [ -z "${kitchen_noted:-}" ]; then
        kitchen_noted=1
        meta deviations+ "node.toml \`[storage] allowed_host_paths\` = [\"$kitchen_host_path\"] and \`[runtime]\` allows CAP_IPC_OWNER, net.core.somaxconn and /dev/fuse, for the soak kitchen; each node's $kitchen_host_path is emptied, world-writable (a container's root is an unprivileged host user) and holds a token naming the node"
    fi
}

# The template and its use at generation GENERATION, as one manifest.
kitchen_manifest() {
    cat "$features_dir/kitchen.toml"
    printf '\n[use.soak-kitchen]\ntemplate = "soak-kitchen"\ngeneration = %s\n' "$1"
}

# The newest START generation of each app on NODE, as `kitchen G pantry G`.
kitchen_started() {
    gsh "$1" "for app in kitchen pantry; do
printf '%s ' \$app
grep ' START ' $kitchen_host_path/\$app.log 2>/dev/null | tail -n 1 | sed -n 's/.* gen=\\([0-9]*\\).*/\\1/p' | tr -d '\\n'
printf ' '
done"
}

# Apply GENERATION and wait until both apps on every node that's up have
# started it. Appends `EPOCH apply gen=G ok|fail SECONDS WHY: DETAIL` to
# $evidence/kitchen/rolls.txt, which every heavy check copies for the checker.
kitchen_roll() {
    local generation=$1 why=$2 started deadline node line pending verdict=ok detail
    mkdir -p "$evidence/kitchen"
    kitchen_manifest "$generation" > "$evidence/kitchen/use-$generation.toml"
    started=$(date +%s)
    if ! rel apply -f "$evidence/kitchen/use-$generation.toml" > "$evidence/kitchen/apply-$generation-$started.log" 2>&1; then
        verdict=fail
        detail="relish apply failed: $(tail -n 2 "$evidence/kitchen/apply-$generation-$started.log" | tr '\n' ' ')"
    else
        deadline=$(( started + kitchen_roll_budget ))
        while :; do
            pending=
            for node in 1 2 3; do
                [ "${down[node]:-0}" = 0 ] || continue
                line=$(kitchen_started "$node" 2>/dev/null) || line=
                [ "$line" = "kitchen $generation pantry $generation " ] || pending+=" ${vm[node]}:${line:-no answer}"
            done
            [ -n "$pending" ] || break
            if [ "$(date +%s)" -ge "$deadline" ]; then
                verdict=fail
                detail="not started everywhere within $kitchen_roll_budget s:$pending"
                break
            fi
            sleep 10
        done
    fi
    printf '%s apply gen=%s %s %s %s: %s\n' "$started" "$generation" "$verdict" "$(( $(date +%s) - started ))" \
        "$why" "${detail:-every node started it}" >> "$evidence/kitchen/rolls.txt"
    [ "$verdict" = ok ]
}

# At setup (after each of its two applies): the kitchen at its generation,
# 1 on a fresh run. The second apply changes nothing and returns at once.
feature_kitchen_applied() {
    [ -n "${kitchen_generation:-}" ] || kitchen_generation=$(meta_get kitchen_generation)
    [ -n "$kitchen_generation" ] || kitchen_generation=1
    meta kitchen_generation "$kitchen_generation"
    kitchen_roll "$kitchen_generation" setup
}

# Each cycle's slot: the next generation, rolled through every node. Every
# old instance gets its pre_stop and SIGUSR1, every new pantry its init.
feature_kitchen_cycle() {
    local index=$1
    [ -n "${kitchen_generation:-}" ] || kitchen_generation=$(meta_get kitchen_generation)
    kitchen_generation=$(( ${kitchen_generation:-1} + 1 ))
    meta kitchen_generation "$kitchen_generation"
    if kitchen_roll "$kitchen_generation" "cycle $index"; then
        feature_done kitchen roll "cycle $index: generation $kitchen_generation"
    else
        event --phase feature:kitchen:roll --verdict fail --detail "cycle $index: generation $kitchen_generation; see kitchen/rolls.txt"
    fi
}

# The slot's budget (feature-layer.sh): one roll at its slowest, and a minute.
feature_kitchen_budget() { echo $(( kitchen_roll_budget + 60 )); }

feature_kitchen_plan() {
    echo feature:kitchen:roll
}

# Dropped at setup (feature-layer.sh): both apps go, so a half-rolled
# kitchen can't fail the soak's own checks.
feature_kitchen_teardown() {
    feature_delete kitchen soak-kitchen soak-pantry
}

# At each heavy check: the rolls so far, and from every node that's up the
# probe of its soak-kitchen instance and the node's own view.
feature_kitchen_collect() {
    local directory=$1 kind=$2 node status answer probe
    [ "$kind" = heavy ] || return 0
    [ ! -f "$evidence/kitchen/rolls.txt" ] || cp "$evidence/kitchen/rolls.txt" "$directory/kitchen-rolls.txt"
    for node in 1 2 3; do
        [ "${down[node]:-0}" = 0 ] || continue
        status=0
        probe=$directory/kitchen-probe-${vm[node]}.txt
        answer=$(kitchen_exec "$node" 2> "$probe") || status=$?
        if [ "$status" -eq 0 ]; then
            printf '%s' "$answer" | kitchen_probe_lines > "$probe"
        else
            echo "probe_error=exit $status" >> "$probe"
        fi
        gsh "$node" "$kitchen_node_report" > "$directory/kitchen-node-${vm[node]}.txt" 2>/dev/null \
            || rm -f "$directory/kitchen-node-${vm[node]}.txt"
    done
}
