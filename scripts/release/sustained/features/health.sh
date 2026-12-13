# shellcheck shell=bash
# shellcheck disable=SC2154  # vm, down, evidence, ca and api_port are qualify-sustained.sh's
# The health lifecycle's hooks (#634; health.toml says what the three apps
# do, soak_features/health.py what the checker proves). Sourcing this file
# defines functions and does nothing else.
#
# Each cycle's slot flips soak-health-flip on one node: it removes the file
# the instance's check asks for, waits for the node to withdraw it and for
# every node's routing to stop sending it traffic, puts the file back and
# waits for it to return. The instance must not restart. Each flip appends
# one line to $evidence/health/flips.txt:
#
#   EPOCH flip node=NODE instance=ID withdrawn=S routed_out=S restored=S \
#       restarts=BEFORE->AFTER ok|fail DETAIL
#
# with each S the seconds from the file's removal (or, for restored, its
# return) to the moment, or `-` when it never came.

# How long each wait of a flip may take.
health_wait_budget=90

# Run `/bin/sh -c SCRIPT` in NODE's instance of APP through NODE's own API,
# which runs only its local instances (#2682). Prints the agent's answer.
health_exec() {
    local node=$1 app=$2 script=$3
    python3 -c 'import json, sys; print(json.dumps({"command": ["/bin/sh", "-c", sys.argv[1]]}))' "$script" \
        | curl -fsS --max-time 60 --cacert "$ca" -H @"$evidence/.auth-header" \
            -H 'Content-Type: application/json' --data-binary @- \
            --connect-to "${vm[node]}:9117:127.0.0.1:$(( api_port + node - 1 ))" \
            "https://${vm[node]}:9117/v1/exec/$app/default"
}

# The soak-health-flip instance on NODE in the cluster's status, as
# `ID STATE RESTARTS HOST_PORT`, or nothing.
health_flip_instance() {
    instances_json 2>/dev/null | python3 -c '
import json, sys
node = sys.argv[1]
try:
    rows = json.load(sys.stdin)
except ValueError:
    rows = []
for row in rows if isinstance(rows, list) else []:
    if row.get("app_name") == "soak-health-flip" and row.get("node") == node:
        print(row.get("id"), row.get("state"), row.get("restart_count", 0), row.get("host_port") or 0)
        break' "${vm[$1]}"
}

# Whether any node that's up still routes to INSTANCE (on NODE, at
# HOST_PORT) as a healthy backend. Saves each node's view under DIR.
health_still_routed() {
    local node=$1 instance=$2 host_port=$3 directory=$4 other routed=1
    for other in 1 2 3; do
        [ "${down[other]:-0}" = 0 ] || continue
        api_get "$other" /v1/resolve > "$directory/resolve-${vm[other]}.json" 2>/dev/null || continue
        if python3 -c '
import json, sys
path, node, instance, port = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
try:
    view = json.load(open(path))
except ValueError:
    raise SystemExit(1)
entries = view if isinstance(view, list) else view.get("services", [])
for entry in entries:
    if entry.get("app_name") != "soak-health-flip":
        continue
    for backend in entry.get("backends", []):
        ours = backend.get("instance_id") == instance or (
            backend.get("host_port") == port and str(backend.get("instance_id", "")).startswith(node + ":"))
        if ours and backend.get("healthy"):
            raise SystemExit(0)
raise SystemExit(1)' "$directory/resolve-${vm[other]}.json" "${vm[node]}" "$instance" "$host_port"; then
            routed=0
        fi
    done
    return "$routed"
}

# Seconds since EPOCH, or `-` when STATUS isn't 0.
health_since() { if [ "$2" -eq 0 ]; then echo $(( $(date +%s) - $1 )); else echo -; fi; }

feature_health_want() {
    want+=(soak-health-cache=3 soak-health-db=3 soak-health-flip=3)
}

# One flip, on the node this cycle picks.
feature_health_cycle() {
    local index=$1 node line id state before host_port removed returned verdict=ok detail=
    local withdrawn=- routed_out=- restored=- after='?' deadline status directory
    node=$(( index % 3 + 1 ))
    [ "${down[node]:-0}" = 0 ] || { event --phase feature:health:flip --verdict skip --detail "cycle $index: ${vm[node]} is down"; return 0; }
    directory=$evidence/health/flip-$index
    mkdir -p "$directory" || return 1
    line=$(health_flip_instance "$node")
    read -r id state before host_port <<< "$line"
    if [ -z "${id:-}" ] || [ "$state" != running ]; then
        event --phase feature:health:flip --verdict fail --detail "cycle $index: no running soak-health-flip on ${vm[node]} (${line:-none})"
        return 0
    fi
    removed=$(date +%s)
    health_exec "$node" soak-health-flip 'rm -f /srv/flip/health' > "$directory/remove.json" 2>&1 || { verdict=fail; detail="the exec that removes the file failed"; }
    if [ "$verdict" = ok ]; then
        deadline=$(( removed + health_wait_budget ))
        status=1
        while [ "$(date +%s)" -lt "$deadline" ]; do
            read -r _ state _ _ <<< "$(health_flip_instance "$node")"
            if [ "$state" = unhealthy ]; then status=0; break; fi
            sleep 2
        done
        withdrawn=$(health_since "$removed" "$status")
        status=1
        while [ "$(date +%s)" -lt "$deadline" ]; do
            if ! health_still_routed "$node" "$id" "$host_port" "$directory"; then status=0; break; fi
            sleep 2
        done
        routed_out=$(health_since "$removed" "$status")
        [ "$withdrawn" != - ] && [ "$routed_out" != - ] || { verdict=fail; detail="not withdrawn everywhere within $health_wait_budget s"; }
    fi
    returned=$(date +%s)
    health_exec "$node" soak-health-flip 'echo ok > /srv/flip/health' > "$directory/restore.json" 2>&1 \
        || { verdict=fail; detail="${detail:+$detail; }the exec that restores the file failed"; }
    deadline=$(( returned + health_wait_budget ))
    status=1
    while [ "$(date +%s)" -lt "$deadline" ]; do
        read -r _ state after _ <<< "$(health_flip_instance "$node")"
        if [ "$state" = running ] && health_still_routed "$node" "$id" "$host_port" "$directory"; then status=0; break; fi
        sleep 2
    done
    restored=$(health_since "$returned" "$status")
    [ "$restored" != - ] || { verdict=fail; detail="${detail:+$detail; }not back in service within $health_wait_budget s"; }
    read -r _ _ after _ <<< "$(health_flip_instance "$node")"
    [ "${after:-?}" = "$before" ] || { verdict=fail; detail="${detail:+$detail; }restarted while it was flipped"; }
    printf '%s flip node=%s instance=%s withdrawn=%s routed_out=%s restored=%s restarts=%s->%s %s %s\n' \
        "$removed" "${vm[node]}" "$id" "$withdrawn" "$routed_out" "$restored" "$before" "${after:-?}" \
        "$verdict" "${detail:-withdrawn and restored without a restart}" >> "$evidence/health/flips.txt"
    if [ "$verdict" = ok ]; then
        feature_done health flip "cycle $index: ${vm[node]} withdrawn in $withdrawn s, routed out in $routed_out s, back in $restored s"
    else
        event --phase feature:health:flip --verdict fail --detail "cycle $index: ${vm[node]}: $detail"
    fi
}

# The slot's budget (feature-layer.sh): three waits and a minute.
feature_health_budget() { echo $(( 3 * health_wait_budget + 60 )); }

feature_health_plan() {
    echo feature:health:flip
}

# Dropped at setup (feature-layer.sh): all three apps go.
feature_health_teardown() {
    feature_delete health soak-health-cache soak-health-db soak-health-flip
}

# At every settle and heavy check: the flips so far, and the probe
# processes in each node's soak-health-db (a leaked `wget` is a probe the
# timeout didn't kill).
feature_health_collect() {
    local directory=$1 node answer
    [ ! -f "$evidence/health/flips.txt" ] || cp "$evidence/health/flips.txt" "$directory/health-flips.txt"
    for node in 1 2 3; do
        [ "${down[node]:-0}" = 0 ] || continue
        # BusyBox ps: PID, then the command line. The ps itself and this
        # shell are the exec's own.
        answer=$(health_exec "$node" soak-health-db 'ps -o pid,args' 2>/dev/null) || continue
        printf '%s' "$answer" > "$directory/health-procs-${vm[node]}.json"
    done
}
