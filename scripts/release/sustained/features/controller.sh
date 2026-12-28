# shellcheck shell=bash
# The controllers feature (the soak coverage plan's chunk O, #2646): your
# own controller, written to the manual's contract, while the soak's faults
# run. Sourcing this file defines functions and does nothing else.
#
# features/controller.toml declares soak-ctl and soak-controller, a host
# `script` app running scripts/release/soak_controller.py. These hooks give
# every node what the controller needs, under
# /var/lib/reliaburger/soak-controller: the program, the node's name, the
# cluster CA, the count it keeps soak-owned at (`replicas`) and, once the
# cluster runs, a deployer token scoped to soak-ctl named soak-controller.
# Wherever the cluster places the controller, it finds them.
#
# Each cycle slot writes a new count to every node (2, 1, 2 ...) and
# waits until the cluster runs soak-owned at that count, owned by the
# controller (at most 120 s). Cycles 0, 3 and 6 also apply soak-owned
# without its owner, as an operator re-applying an old file would: the
# cluster must skip it and change nothing. Each check brings the
# controller's new log lines from every node that's up, and the leader
# kills the harness made since the last check; soak_features/controller.py
# judges them.
#
# The harness sets evidence, repository, feature_checks_dir, ca, vm and down.
# shellcheck disable=SC2154

CONTROLLER_DIR=/var/lib/reliaburger/soak-controller
CONTROLLER_NAMESPACE=soak-ctl
CONTROLLER_LIMIT=120
CONTROLLER_INITIAL_LIMIT=300

controller_helper() { python3 "$feature_checks_dir/controller.py" "$@"; }
controller_service() { python3 "$repository/scripts/release/soak_host_service.py" "$@"; }

# The node's allowlist with /bin/sh added (a `script` app runs under it),
# keeping whatever the harness and the features before this one allowed.
controller_allowlist() {
    local entry value='[]'
    for entry in ${settings[@]+"${settings[@]}"}; do
        case $entry in process_workloads.allowed_binaries=*) value=${entry#*=} ;; esac
    done
    case $value in
        *'"/bin/sh"'*) ;;
        '[]') value='["/bin/sh"]' ;;
        *) value="${value%]}, \"/bin/sh\"]" ;;
    esac
    echo "process_workloads.allowed_binaries=$value"
}

feature_controller_configure() {
    local node=$1
    settings+=("$(controller_allowlist)")
    { printf 'set -e\ncommand -v python3 > /dev/null\nmkdir -p %s\nchmod 0700 %s\n' "$CONTROLLER_DIR" "$CONTROLLER_DIR"
      printf 'cat > %s/soak_controller.py <<'"'"'SOAK_CONTROLLER_PROGRAM'"'"'\n' "$CONTROLLER_DIR"
      cat "$repository/scripts/release/soak_controller.py"
      printf 'SOAK_CONTROLLER_PROGRAM\nprintf "%%s\\n" %q > %s/node-name\n' "${vm[node]}" "$CONTROLLER_DIR"
      printf '[ -s %s/replicas ] || echo 1 > %s/replicas\n' "$CONTROLLER_DIR" "$CONTROLLER_DIR"
      printf 'cat > %s/ca.pem <<'"'"'SOAK_CONTROLLER_CA'"'"'\n' "$CONTROLLER_DIR"
      cat "$ca"
      printf 'SOAK_CONTROLLER_CA\n'
    } | gsh_in "$node" || return 1
    if [ -z "${controller_noted:-}" ]; then
        controller_noted=1
        # shellcheck disable=SC2016  # backticks are Markdown in the record
        meta deviations+ "node.toml \`[process_workloads] allowed_binaries\` adds /bin/sh, for soak-controller (the controllers feature), a host \`script\` app; each node's $CONTROLLER_DIR holds the controller, the cluster CA and, once the cluster runs, a deployer token scoped to $CONTROLLER_NAMESPACE"
    fi
}

feature_controller_want() { want+=(soak-controller=1); }

# controller_set COUNT: the count the controller keeps soak-owned at, on
# every node that's up.
controller_set() {
    local node status=0
    for node in 1 2 3; do
        [ "${down[node]:-0}" = 0 ] || continue
        gsh "$node" "echo $1 > $CONTROLLER_DIR/replicas.new && mv $CONTROLLER_DIR/replicas.new $CONTROLLER_DIR/replicas" || status=1
    done
    return "$status"
}

# The token, made once, on every node.
controller_token() {
    local token node status=0
    token=$(cat "$evidence/controller/.token" 2> /dev/null) || token=
    if [ -z "$token" ]; then
        token=$(rel token create --name soak-controller --role deployer --namespaces "$CONTROLLER_NAMESPACE" \
            2>> "$evidence/controller/relish.log") || return 1
        [ -n "$token" ] || return 1
        (umask 077; printf '%s\n' "$token" > "$evidence/controller/.token") || return 1
    fi
    for node in 1 2 3; do
        [ "${down[node]:-0}" = 0 ] || continue
        printf 'set -e\numask 077\ncat > %s/token.new <<"TOKEN"\n%s\nTOKEN\nmv %s/token.new %s/token\n' \
            "$CONTROLLER_DIR" "$token" "$CONTROLLER_DIR" "$CONTROLLER_DIR" | gsh_in "$node" || status=1
    done
    return "$status"
}

# controller_wait COUNT LIMIT: wait until the cluster runs soak-owned at
# COUNT, owned by the controller; prints the seconds, or why not and fails.
controller_wait() {
    local count=$1 limit directory=$evidence/controller/read started deadline node reason
    limit=$(feature_wait "$2")
    [ "$limit" -ge 15 ] || limit=15
    mkdir -p "$directory" || return 1
    started=$(date +%s)
    deadline=$(( started + limit ))
    while :; do
        node=$(api_node) || node=
        if [ -n "$node" ]; then
            api_get "$node" /v1/diagnostics/apps > "$directory/apps.json" 2> /dev/null || : > "$directory/apps.json"
            instances_json > "$directory/instances.json" 2> /dev/null || echo '[]' > "$directory/instances.json"
            if reason=$(controller_helper converged --apps "$directory/apps.json" --instances "$directory/instances.json" --want "$count"); then
                echo $(( $(date +%s) - started ))
                return 0
            fi
        else
            reason="no node answers"
        fi
        [ "$(date +%s)" -lt "$deadline" ] || break
        sleep 3
    done
    echo "not at $count after $(( $(date +%s) - started )) s: $reason"
    return 1
}

controller_record() {
    local kind=$1 id=$2 start=$3 outcome=$4 detail=$5 field fields=()
    shift 5
    for field in "$@"; do fields+=(--field "$field"); done
    controller_service action --dir "$evidence/controller" --kind "$kind" --id "$id" --start "$start" --end "$(date +%s)" \
        --outcome "$outcome" ${detail:+--detail "$detail"} ${fields[@]+"${fields[@]}"}
}

feature_controller_applied() {
    local start result outcome=ok detail='' seconds=null
    mkdir -p "$evidence/controller" || return 1
    controller_token || return 1
    start=$(date +%s)
    if result=$(controller_wait 1 "$CONTROLLER_INITIAL_LIMIT"); then seconds=$result; else outcome=failed detail=$result; fi
    controller_record initial setup "$start" "$outcome" "$detail" want=1 "seconds=$seconds" || return 1
    [ "$outcome" = ok ]
}

# The count for cycle INDEX: 2, 1, 2, 1 ... Two at most: the soak's nodes
# have no admission room for more (test_soak_admission_budget.py).
controller_count() { echo $(( 1 + ($1 + 1) % 2 )); }

controller_scale() {
    local index=$1 count start result outcome=ok detail='' seconds=null
    count=$(controller_count "$index")
    start=$(date +%s)
    if ! controller_set "$count"; then
        outcome=failed detail="couldn't write the count to every node"
    elif result=$(controller_wait "$count" "$CONTROLLER_LIMIT"); then
        seconds=$result
    else
        outcome=failed detail=$result
    fi
    controller_record scale "c$index-scale" "$start" "$outcome" "$detail" "want=$count" "seconds=$seconds" || return 1
    [ "$outcome" = ok ] || return 1
    feature_done controller scale "c$index"
}

# An apply of soak-owned without its owner, at another count: the cluster
# skips it (the manual's "Owners"), and the controller's count stands.
controller_owner() {
    local index=$1 count file start output outcome=ok detail='' after
    count=$(controller_count "$index")
    file=$evidence/controller/unowned.toml
    python3 - "$repository/scripts/release/soak_controller.py" "$(( 3 - count ))" > "$file" <<'PY' || return 1
import importlib.util, sys
spec = importlib.util.spec_from_file_location("soak_controller", sys.argv[1])
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
print("".join(line + "\n" for line in module.manifest(int(sys.argv[2])).splitlines() if not line.startswith("owner ")))
PY
    start=$(date +%s)
    if ! output=$(rel apply -f "$file" 2>&1); then
        outcome=failed detail="relish apply failed: $(printf '%s' "$output" | tr '\n' ' ' | cut -c1-300)"
    elif ! printf '%s' "$output" | grep -q "owned by 'soak-controller'; skipped"; then
        outcome=failed detail="the apply didn't say it skipped the owned app: $(printf '%s' "$output" | tr '\n' ' ' | cut -c1-300)"
    else
        sleep 10
        if ! after=$(controller_wait "$count" 30); then
            outcome=failed detail="after the apply: $after"
        fi
    fi
    printf '%s\n' "$output" >> "$evidence/controller/relish.log"
    controller_record owner "c$index-owner" "$start" "$outcome" "$detail" "want=$count" || return 1
    [ "$outcome" = ok ] || return 1
    feature_done controller owner "c$index"
}

feature_controller_cycle() {
    local index=$1 status=0
    controller_scale "$index" || status=1
    if [ $(( index % 3 )) -eq 0 ]; then controller_owner "$index" || status=1; fi
    return "$status"
}

feature_controller_budget() {
    if [ $(( $1 % 3 )) -eq 0 ]; then echo $(( CONTROLLER_LIMIT + 90 + 60 )); else echo $(( CONTROLLER_LIMIT + 60 )); fi
}

feature_controller_plan() {
    echo feature:controller:scale
    if [ $(( $1 % 3 )) -eq 0 ]; then echo feature:controller:owner; fi
}

# controller_pull NODE OUT: append NODE's new controller lines to OUT.
controller_pull() {
    local node=$1 out=$2 offset raw=$evidence/controller/.raw-$1 offset_file=$evidence/controller/offset-$1
    offset=$(cat "$offset_file" 2> /dev/null) || offset=0
    [[ $offset =~ ^[0-9]+$ ]] || offset=0
    gsh "$node" "f=$CONTROLLER_DIR/log.jsonl; o=$offset; [ -f \$f ] || { echo 0; exit 0; }
s=\$(stat -c %s \$f); [ \$s -ge \$o ] || o=0; echo \$o; tail -c +\$((o + 1)) \$f | head -c 4194304" > "$raw" || return 0
    controller_helper pull --raw "$raw" --node "${vm[node]}" --offset-file "$offset_file" --out "$out"
}

# controller_kills OUT: the leader kills logged since the last check, one
# line each.
controller_kills() {
    local out=$1 offset_file=$evidence/controller/events-offset
    python3 - "$evidence/events.jsonl" "$offset_file" "$out" <<'PY'
import json, sys
path, offset_path, out = sys.argv[1:]
try:
    offset = int(open(offset_path).read().strip())
except (OSError, ValueError):
    offset = 0
try:
    data = open(path, "rb").read()
except OSError:
    sys.exit(0)
if len(data) < offset:
    offset = 0
whole = data[offset:data.rfind(b"\n") + 1] if data.rfind(b"\n") >= offset else b""
kills = []
for line in whole.splitlines():
    try:
        event = json.loads(line)
    except ValueError:
        continue
    # One line per kill: the harness logs the fault again, under the same
    # phase, when the cluster settles after it (with settle_seconds), and
    # that line is no second kill (#3220).
    if isinstance(event, dict) and event.get("phase") == "fault:bun-kill-leader" \
            and event.get("settle_seconds") is None and event.get("verdict") in (None, "ok"):
        kills.append(json.dumps({"ts": event.get("ts"), "target": event.get("target")}) + "\n")
if kills:
    with open(out, "a") as written:
        written.write("".join(kills))
open(offset_path, "w").write(f"{offset + len(whole)}\n")
PY
}

feature_controller_collect() {
    local directory=$1 node
    mkdir -p "$evidence/controller" || return 1
    controller_service drain --dir "$evidence/controller" --out "$directory" --name controller || return 1
    rm -f "$directory/controller-server.json"
    for node in 1 2 3; do
        [ "${down[node]:-0}" = 0 ] || continue
        controller_pull "$node" "$directory/controller-log.jsonl" || return 1
    done
    controller_kills "$directory/controller-kills.jsonl"
}

# Dropped at setup (feature-layer.sh): the controller goes first, so it
# can't put soak-owned back, then soak-owned and the token.
feature_controller_teardown() {
    local status=0
    mkdir -p "$evidence/controller" || return 1
    feature_delete controller "$CONTROLLER_NAMESPACE/soak-controller" "$CONTROLLER_NAMESPACE/soak-owned" || status=1
    rel token revoke soak-controller >> "$evidence/controller/relish.log" 2>&1 || true
    return "$status"
}
