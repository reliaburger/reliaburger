#!/usr/bin/env bash
# shellcheck disable=SC2016  # backquotes in printf formats are Markdown
# The process-runtime lane (#2646): a release candidate's `bun --runtime
# process` on one Linux host with no VM and no container runtime, the way
# the manual's "From source, without containers" runs it.
#
# It fetches the candidate's bun and relish for this architecture, checks
# each against candidate.json, makes a one-node cluster with `relish init`
# (mTLS, as every cluster has) and starts Bun on the process runtime with an
# `allowed_binaries` list. Then, on that node:
#
#   - an `exec` app (python3's HTTP server, by no_lookup_http.py) comes up ready;
#   - killed, it's restarted;
#   - applied with a new command, it rolls to it;
#   - an app with an image is refused (#914);
#   - `relish test --profile process-grill` passes.
#
# With --nodes 3 it runs the profile on three nodes instead, the full
# profile with its multi-node cases, which one node can't run. Each node is
# a `bun --cluster` in its own network namespace (10.88.0.1 to .3 on one
# bridge), so their APIs, gossip and workload ports don't collide. Node 1
# comes from `relish init`; nodes 2 and 3 enrol with join tokens against
# the pinned root CA, as on separate machines. The exec-app steps are the
# one-node lane's, so the three-node lane goes straight to the profile, and
# its verdict allows no required case to be skipped.
#
# It writes a Markdown record and the logs to the evidence directory, with
# each node's workload output (workload-logs-N.json, #3165). When
# a step fails it also prints, to its own stderr, the command that failed,
# the end of lane.log and the end of each Bun's log (#3159). It
# needs sudo once, to put bun at /usr/local/bin/bun, where `relish test`'s
# workload cases run it from; it removes it again if it wasn't there. With
# --nodes 3 it also uses sudo for the namespaces and their bridge, and Bun
# still runs as the user, as with one node.
#
# Usage:
#   scripts/release/qualify-process-runtime.sh [options]
#
#   --base-url URL          where the candidate's files are (default: the
#                           latest published release,
#                           https://github.com/reliaburger/reliaburger/releases/latest/download)
#   --qualified-digest SHA  require candidate.json to have this SHA-256
#   --evidence DIR          where the logs and record.md go (default: a fresh
#                           directory under /tmp)
#   --nodes 1|3             one node (default), or three in network namespaces
set -euo pipefail
# -E: functions inherit the ERR trap that names a failing command (#3159).
set -E

usage() { sed -n '3,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; }
fail() { printf 'process-runtime: %s\n' "$*" >&2; exit 1; }

here=$(cd "$(dirname "$0")" && pwd)
base_url=https://github.com/reliaburger/reliaburger/releases/latest/download
qualified_digest=
evidence=
nodes=1
while [ "$#" -gt 0 ]; do
    case $1 in
        --base-url) base_url=${2:-}; shift 2 ;;
        --qualified-digest) qualified_digest=${2:-}; shift 2 ;;
        --evidence) evidence=${2:-}; shift 2 ;;
        --nodes) nodes=${2:-}; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; fail "unknown argument: $1" ;;
    esac
done
case $nodes in 1|3) ;; *) fail '--nodes is 1 or 3' ;; esac
[ "$(uname -s)" = Linux ] || fail 'the process runtime lane runs on Linux: the release ships bun for Linux only'
case $base_url in
    https://*[?#@\\[:space:]]*|https:///*) fail 'the base URL must be HTTPS without credentials, query or fragment' ;;
    https://?*) base_url=${base_url%/} ;;
    *) fail 'the base URL must be HTTPS' ;;
esac
if [ -n "$qualified_digest" ] && ! [[ $qualified_digest =~ ^[0-9a-f]{64}$ ]]; then
    fail '--qualified-digest must be a SHA-256 in lowercase hex'
fi
case $(uname -m) in
    x86_64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    *) fail "no release binaries for $(uname -m)" ;;
esac
python=/usr/bin/python3
[ -x "$python" ] || fail "the exec app runs $python, and there's none"
"$python" "$here/require_python.py"
"$python" "$here/require_fast_lookup.py"
for tool in curl sudo; do command -v "$tool" >/dev/null || fail "$tool is required"; done
if [ "$nodes" = 3 ]; then
    for tool in ip setpriv openssl; do command -v "$tool" >/dev/null || fail "$tool is required for --nodes 3"; done
fi

[ -n "$evidence" ] || evidence=$(mktemp -d "${TMPDIR:-/tmp}/reliaburger-process-runtime.XXXXXX")
mkdir -p "$evidence"
work=$(mktemp -d /tmp/rbpr.XXXXXX)
bun=$work/bun
relish=$work/relish
config=$work/init/reliaburger.toml
bun_pid=
placed_bun=false
bridge=rbpr0
namespaces_made=false
printf 'evidence: %s\nwork: %s\n' "$evidence" "$work"
# A step sends its output to lane.log, and a failing command ends the lane
# inside that redirection, so the EXIT trap would write there too. Keep the
# caller's stdout and stderr on 3 and 4 for it (#3159); a Bun, which
# outlives the step, gets neither.
exec 3>&1 4>&2

stage=preparing
step_started=
result=FAIL
rows=
version=
commit=
candidate_digest=
test_summary='not run'
failed_command=
# errexit ends the lane at the first failing command, so this is it.
trap 'failed_command=${failed_command:-"line $LINENO: $BASH_COMMAND"}' ERR

finish() {
    local status=$?
    trap - EXIT ERR
    exec 1>&3 2>&4
    if [ "$status" = 0 ] && [ "$stage" = finished ]; then
        result=PASS
    else
        rows+="| $stage | $(( $(date +%s) - ${step_started:-$(date +%s)} )) s | FAIL ($status) |"$'\n'
        printf 'process-runtime: "%s" failed: %s (exit %s)\n' "$stage" "${failed_command:-unknown}" "$status" >&2
        show_tail "$evidence/lane.log"
        for log in "$work"/bun*.log; do [ -e "$log" ] && show_tail "$log"; done
    fi
    keep_workload_logs
    if [ -n "$bun_pid" ]; then
        "$relish" delete web >/dev/null 2>&1 || true
        kill "$bun_pid" 2>/dev/null || true
        wait "$bun_pid" 2>/dev/null || true
    fi
    if [ "$namespaces_made" = true ]; then remove_namespaces; fi
    [ "$placed_bun" = true ] && sudo rm -f /usr/local/bin/bun
    pgrep -a -u "$(id -u)" -f "$work" > "$evidence/left-behind.txt" || true
    {
        printf '# Process runtime lane: %s\n\n' "${version:-unknown}"
        printf -- '- **Result:** %s%s\n' "$result" "$([ "$result" = PASS ] || printf ' (at: %s)' "$stage")"
        [ "$result" = PASS ] || printf -- '- **Failed command:** `%s`\n' "${failed_command:-unknown}"
        printf -- '- **Candidate:** `%s/candidate.json`, SHA-256 `%s`\n' "$base_url" "${candidate_digest:-unknown}"
        printf -- '- **Commit:** `%s`\n' "${commit:-unknown}"
        printf -- '- **Nodes:** %s\n' "$([ "$nodes" = 3 ] && echo 'three, one per network namespace' || echo one)"
        printf -- '- **Host:** %s, %s\n' "$(uname -srm)" "$(sed -n 's/^PRETTY_NAME=//p' /etc/os-release | tr -d '"')"
        printf -- '- **Date:** %s\n\n' "$(date -u +%FT%TZ)"
        printf '| Step | Took | Result |\n|---|---|---|\n%s\n' "$rows"
        printf '`relish test --profile process-grill`: %s\n\n' "$test_summary"
        printf 'Processes the lane left behind: %s\n' "$([ -s "$evidence/left-behind.txt" ] && echo 'see left-behind.txt' || echo none)"
    } > "$evidence/record.md"
    cp "$work"/bun*.log "$evidence"/ 2>/dev/null || true
    cat "$evidence/record.md"
    rm -rf "$work"
    exit "$status"
}
trap finish EXIT

# Each node's workload output, from its log store, while its Bun still runs
# (#3165). A workload that exits as it starts leaves its reason nowhere
# else: the runtime removes its owner directory, capture files and all.
# These are the newest rows from `relish test`'s namespaces plus every
# stderr line, at most the endpoint's 10,000 per node. A node that doesn't
# answer leaves its error in the file instead.
workload_logs_sql="SELECT timestamp, namespace, app, instance, stream, line FROM logs \
WHERE namespace LIKE 'rbtest-%' OR stream = 'stderr' ORDER BY timestamp DESC"
keep_workload_logs() {
    local index address
    [ -n "${RELIABURGER_TOKEN:-}" ] || return 0
    for index in $(seq "$nodes"); do
        address=127.0.0.1
        [ "$nodes" = 1 ] || address=10.88.0.$index
        curl -sS --fail-with-body --max-time 30 --cacert "$RELIABURGER_CA_CERT" \
            --header @<(printf 'Authorization: Bearer %s\n' "$RELIABURGER_TOKEN") \
            --get --data-urlencode "q=$workload_logs_sql" "https://$address:9117/v1/logs/sql" \
            > "$evidence/workload-logs-$index.json" 2>&1 || true
    done
}

show_tail() { # show_tail FILE: its last 40 lines, on stderr
    printf -- '--- the last 40 lines of %s\n' "${1##*/}" >&2
    tail -40 "$1" >&2 || true
}

# One step: its name, then a command. It runs under errexit, not in a
# conditional, so the first failing command in it ends the lane; the EXIT
# trap then records the step as failed.
step() {
    local label=$1
    shift
    stage=$label
    step_started=$(date +%s)
    printf '\n== %s\n' "$label" | tee -a "$evidence/lane.log"
    "$@" >> "$evidence/lane.log" 2>&1
    rows+="| $label | $(( $(date +%s) - step_started )) s | pass |"$'\n'
}

# Poll a check for up to SECONDS; succeed as soon as it does.
within() {
    local seconds=$1 started
    shift
    started=$(date +%s)
    until "$@"; do
        [ $(( $(date +%s) - started )) -lt "$seconds" ] || { printf 'not within %s s: %s\n' "$seconds" "$*"; return 1; }
        sleep 1
    done
}

sha256() { sha256sum "$1" | awk '{print $1}'; }
web() { "$relish" apps web -o json | "$python" -c "import json,sys; i=json.load(sys.stdin)[0]; print(i['$1'])"; }
# An instance whose check passes is `ready` (#634), whatever the runtime says.
# A pull request that changes this lane runs it against the latest published
# release (process-runtime.yml), and releases before 0.4.0 still call it
# `running`, so both words count until 0.4.0 is the latest release.
ready() { case "$(web state)" in ready | running) return 0 ;; *) return 1 ;; esac; }
restarted() { [ "$(web restart_count)" -ge 1 ] && ready; }
serves() { [ "$(curl -fsS --max-time 2 http://127.0.0.1:18080/version 2>/dev/null)" = "$1" ]; }

fetch() {
    curl -fsSL --retry 3 -o "$work/candidate.json" "$base_url/candidate.json"
    candidate_digest=$(sha256 "$work/candidate.json")
    if [ -n "$qualified_digest" ] && [ "$candidate_digest" != "$qualified_digest" ]; then
        printf 'candidate.json has SHA-256 %s, not the qualified %s\n' "$candidate_digest" "$qualified_digest"
        return 1
    fi
    local identity
    identity=$("$python" "$here/process_runtime.py" identity "$work/candidate.json")
    read -r version commit <<<"$identity"
    for binary in bun relish; do
        curl -fsSL --retry 3 -o "$work/$binary" "$base_url/$binary-linux-$arch"
        chmod 755 "$work/$binary"
    done
    "$python" "$here/process_runtime.py" verify "$work/candidate.json" "bun-linux-$arch" "$bun"
    "$python" "$here/process_runtime.py" verify "$work/candidate.json" "relish-linux-$arch" "$relish"
    # candidate.json says `v0.3.5`; `relish --version` says `relish 0.3.5 (6c93075)`.
    local reported
    reported=$("$relish" --version)
    printf '%s\n' "$reported" >&2
    grep -q "relish ${version#v} (${commit:0:7})" <<<"$reported"
}

place_bun() {
    if [ -e /usr/local/bin/bun ]; then
        cmp -s /usr/local/bin/bun "$bun" || { echo '/usr/local/bin/bun exists and is another bun'; return 1; }
    else
        sudo install -m 755 "$bun" /usr/local/bin/bun
        placed_bun=true
    fi
}

make_cluster() {
    printf 'lane passphrase %s\n' "$RANDOM$RANDOM" > "$work/passphrase"
    (cd "$work" && "$relish" init init --node-id gate-1 --root-backup "$work/root-backup.age" \
        --passphrase-file "$work/passphrase")
    "$python" "$here/process_runtime.py" config "$config" "$work" "$python"
    export RELIABURGER_CA_CERT=$work/init/identity/root-ca.crt
    (cd "$work" && exec "$bun" --cluster --runtime process --config "$config" > "$work/bun.log" 2>&1 3>&- 4>&-) &
    bun_pid=$!
    within 90 "$relish" status
    RELIABURGER_TOKEN=$("$relish" token create --name lane-admin --role admin -o json \
        | "$python" -c 'import json,sys; print(json.load(sys.stdin)["token"])')
    export RELIABURGER_TOKEN
    "$relish" status
}

web_app() { # web_app <directory>
    cat > "$work/web.toml" <<EOF
[app.web]
exec = "$python"
command = ["$here/no_lookup_http.py", "18080", "--bind", "127.0.0.1", "--directory", "$work/site/$1"]
port = 18080

[app.web.health]
path = "/version"
interval = 2
timeout = 2
threshold_unhealthy = 3
threshold_healthy = 1
EOF
    "$relish" apply "$work/web.toml"
}

deploy() {
    mkdir -p "$work/site/v1" "$work/site/v2"
    echo v1 > "$work/site/v1/version"
    echo v2 > "$work/site/v2/version"
    web_app v1
    within 60 serves v1
    # A cluster places the app after apply returns, and an instance that
    # already answers can still be waiting for its first health check.
    within 30 ready
}

restart() {
    local pid
    pid=$(web pid)
    kill -9 "$pid"
    within 60 restarted
    within 30 serves v1
    [ "$(web pid)" != "$pid" ]
}

roll() {
    web_app v2
    within 60 serves v2
    "$relish" history web
}

refuse_image() {
    cat > "$work/image.toml" <<'EOF'
[app.image]
image = "docker.io/library/nginx:1.27"
port = 18081
EOF
    local output status=0
    output=$("$relish" apply "$work/image.toml" 2>&1) || status=$?
    printf '%s\n' "$output"
    # A cluster takes the app and its scheduler refuses to place it ("no
    # ready node has a container runtime to run its image"); a standalone
    # node refuses the apply itself ("needs a container runtime"). Either is
    # the refusal #914 asks for. What mustn't happen is an instance that runs.
    if [ "$status" != 0 ]; then
        grep -q 'needs a container runtime' <<<"$output"
    else
        within 60 refused
        "$relish" apps -o json
    fi
    "$relish" delete image
}

refused() {
    "$relish" apps -o json | "$python" -c '
import json, sys
apps = [a for a in json.load(sys.stdin) if a["app"] == "image"]
sys.exit(not (apps and apps[0]["running"] == 0
              and "container runtime" in (apps[0].get("reason") or "")))'
}

# COMMAND... as this user, inside network namespace NAMESPACE.
in_namespace() {
    local namespace=$1
    shift
    sudo ip netns exec "$namespace" setpriv --reuid="$(id -u)" --regid="$(id -g)" --init-groups \
        env HOME="$HOME" PATH="$PATH" "$@"
}

make_namespaces() {
    local index namespace
    for index in 1 2 3; do
        if grep -qw "rbpr$index" <<<"$(ip netns list)"; then echo "namespace rbpr$index exists already"; return 1; fi
    done
    if ip link show "$bridge" >/dev/null 2>&1; then echo "$bridge exists already"; return 1; fi
    namespaces_made=true
    sudo ip link add "$bridge" type bridge
    sudo ip addr add 10.88.0.254/24 dev "$bridge"
    sudo ip link set "$bridge" up
    for index in 1 2 3; do
        namespace=rbpr$index
        sudo ip netns add "$namespace"
        sudo ip link add "rbprv$index" type veth peer name eth0 netns "$namespace"
        sudo ip link set "rbprv$index" master "$bridge" up
        sudo ip -n "$namespace" addr add "10.88.0.$index/24" dev eth0
        sudo ip -n "$namespace" link set eth0 up
        sudo ip -n "$namespace" link set lo up
    done
}

# signal_namespace NAMESPACE SIGNAL: signal every process in it. A process
# can exit between `ip netns pids` listing it and `kill` reaching it. kill
# then fails, and xargs with it (exit 123), so the caller checks instead that
# the namespace empties (#3159).
signal_namespace() {
    sudo ip netns pids "$1" 2>/dev/null | xargs -r sudo kill "-$2" 2>/dev/null || true
}

# Stop every process in the namespaces, then remove them and the bridge.
remove_namespaces() {
    local index signal
    for signal in TERM KILL; do
        for index in 1 2 3; do signal_namespace "rbpr$index" "$signal"; done
        [ "$signal" = KILL ] || sleep 5
    done
    for index in 1 2 3; do sudo ip netns del "rbpr$index" 2>/dev/null || true; done
    sudo ip link del "$bridge" 2>/dev/null || true
}

start_node() { # start_node INDEX LISTEN
    (cd "$work" && exec sudo ip netns exec "rbpr$1" setpriv --reuid="$(id -u)" --regid="$(id -g)" \
        --init-groups env HOME="$HOME" PATH="$PATH" \
        "$bun" --cluster --runtime process --config "$work/n$1.toml" --listen "$2" \
        >> "$work/bun-$1.log" 2>&1 < /dev/null 3>&- 4>&-) &
}

three_alive() {
    "$relish" nodes -o json | "$python" -c '
import json, sys
nodes = json.load(sys.stdin)
sys.exit(not (len(nodes) == 3 and all(node["state"] == "alive" for node in nodes)))'
}

make_three_nodes() {
    local index ca token
    printf 'lane passphrase %s\n' "$RANDOM$RANDOM" > "$work/passphrase"
    (cd "$work" && "$relish" init init --node-id gate-1 --root-backup "$work/root-backup.age" \
        --passphrase-file "$work/passphrase")
    "$python" "$here/process_runtime.py" config "$config" "$work" "$python"
    "$python" "$here/process_runtime.py" cluster "$config" "$work/n1.toml" gate-1 10.88.0.1 "$work"
    ca=$work/init/identity/root-ca.crt
    export RELIABURGER_CA_CERT=$ca
    fingerprint=sha256:$(openssl x509 -in "$ca" -outform der | sha256sum | cut -d' ' -f1)
    # The first admin token comes over loopback while the token store is
    # empty, and Bun refuses any other listener until then.
    start_node 1 127.0.0.1:9117
    within 90 in_namespace rbpr1 env RELIABURGER_CA_CERT="$ca" "$relish" status
    token=$(in_namespace rbpr1 env RELIABURGER_CA_CERT="$ca" "$relish" token create \
        --name lane-admin --role admin -o json | "$python" -c 'import json,sys; print(json.load(sys.stdin)["token"])')
    signal_namespace rbpr1 TERM
    within 30 bash -c '[ -z "$(sudo ip netns pids rbpr1)" ]'
    start_node 1 0.0.0.0:9117
    export RELIABURGER_TOKEN=$token RELIABURGER_ENDPOINT=https://10.88.0.1:9117
    within 90 "$relish" status
    for index in 2 3; do
        (umask 077 && "$relish" join-token create --node-id "gate-$index" --ttl 15m > "$work/join-$index")
        in_namespace "rbpr$index" "$relish" join --token-file "$work/join-$index" --node-id "gate-$index" \
            --ca-fingerprint "$fingerprint" --identity-dir "$work/n$index/identity" https://10.88.0.1:9117
        "$python" "$here/process_runtime.py" cluster "$config" "$work/n$index.toml" "gate-$index" \
            "10.88.0.$index" "$work/n$index" 10.88.0.1:9443
        start_node "$index" 0.0.0.0:9117
    done
    within 120 three_alive
    "$relish" nodes
    "$relish" council
}

# On one node the profile's multi-node cases can't run, so `relish test`
# exits non-zero even when everything else passes. The lane judges the JSON
# report instead (process_runtime.py verdict): the same rules, except that
# on one node it names those cases as not run, and on three it allows no
# required case to be skipped.
acceptance() {
    "$relish" test --profile process-grill --timeout 300s -o json \
        > "$evidence/relish-test.json" 2> "$evidence/relish-test.stderr" || true
    test_summary=$("$python" "$here/process_runtime.py" summary "$evidence/relish-test.json")
    verdict=$("$python" "$here/process_runtime.py" verdict "$evidence/relish-test.json" --nodes "$nodes") || {
        printf '%s\n' "$verdict"
        test_summary+="; $(tr '\n' ';' <<<"$verdict")"
        return 1
    }
    printf '%s\n' "$verdict"
    [ -z "$verdict" ] || test_summary+=$'\n\n'"- ${verdict//$'\n'/$'\n'- }"
}

step "fetch and check the candidate" fetch
step "bun at /usr/local/bin/bun" place_bun
if [ "$nodes" = 3 ]; then
    step "network namespaces rbpr1 to rbpr3 on $bridge" make_namespaces
    step "three-node cluster on the process runtime" make_three_nodes
else
    step "one-node cluster on the process runtime" make_cluster
    step "exec app ready" deploy
    step "restart after a kill" restart
    step "roll to a new command" roll
    step "image app refused" refuse_image
fi
step "relish test --profile process-grill" acceptance
stage=finished
