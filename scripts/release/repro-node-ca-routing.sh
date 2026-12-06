#!/usr/bin/env bash
# Reproduce #2713: cross-node ingress routing answering 503 for minutes,
# starting about a minute after a Node CA rotation was finalised.
#
# What it does:
#   1. Builds a three-node quickstart cluster from a release's base URL with
#      qualify-staged-install.sh --keep, in an isolated RELIABURGER_HOME under
#      /tmp (API 39117-39119, ingress 38080, registry 35050, so a soak's
#      cluster on the default soak ports is left alone).
#   2. Sets node.toml on each node, one at a time (Bun SIGKILLed and
#      restarted by systemd, as the soak does): the label repro-backend=yes on
#      nodes 2 and 3, and [security] leaf_lifetime_override_secs as the soak
#      had it (3600; --leaf-lifetime 0 leaves it out).
#   3. Deploys podinfo as ca-repro, two replicas, ingress host
#      ca.repro.localhost, placed only on nodes 2 and 3. The host reaches the
#      ingress through node 1's forward, so every request crosses nodes, as
#      bg.soak.localhost's did in the soak.
#   4. Starts the recorders: a host-side prober (5 GET / a second through the
#      ingress, one JSON line each with status, latency and the node that
#      answered), each node's `journalctl -u reliaburger -f`, and every 10 s
#      each node's `relish nodes -o json` through that node's own API, the
#      API certificate each node serves, and the instance list.
#   5. Probes a 2-minute baseline, then for each round: `relish ca rotate
#      --role node` on the council leader with the quickstart's root CA backup
#      and age identity (the soak's signing inputs), `--finalize` every 5 s
#      until the council accepts it, then 10 more minutes of probing.
#   6. Summarises the non-2xx runs (start, end, count, codes, which nodes
#      answered) and prints REPRODUCED or NOT REPRODUCED. Failures under 5 s
#      apart are one run, successes between them included; REPRODUCED means
#      a run of at least 25 non-2xx (5 s of traffic) began after a rotation.
#      Every run is listed either way, shorter ones and baseline ones too.
#   7. Dumps each node's whole journal since the start, destroys the cluster
#      and uninstalls, unless --keep.
#
# Usage:
#   scripts/release/repro-node-ca-routing.sh --base-url URL [options]
#
#   --base-url URL          the release directory, e.g.
#                           https://github.com/reliaburger/reliaburger/releases/download/v0.3.5
#   --qualified-digest SHA  require candidate.json to have this SHA-256
#   --evidence DIR          where everything goes (default: a new
#                           /var/tmp/reliaburger-repro-2713.XXXXXX); must be
#                           empty or absent
#   --keep                  leave the cluster and the installation running
#   --rounds N              rotate and finalise the Node CA N times (default 2)
#   --window SECONDS        probing after each finalise (default 600)
#   --baseline SECONDS      probing before the first rotation (default 120)
#   --leaf-lifetime SECONDS node leaf lifetime override (default 3600, the
#                           soak's; 0 leaves node.toml's default)
#
# Exit status: 0 NOT REPRODUCED, 2 REPRODUCED, 1 the harness failed.
#
# Evidence (all under --evidence):
#   summary.txt, summary.json   the runs of non-2xx and the verdict
#   probe.jsonl                 one line per request: ts, iso, status,
#                               latency_ms, hostname (podinfo's), node, error,
#                               body (first 300 bytes of a non-2xx)
#   events.jsonl                baseline, rotate, finalise-refused, finalise,
#                               window-end, with times and relish's output
#   samples/nodes-N.jsonl       `relish nodes -o json` through node N's API
#   samples/served-N.jsonl      the API certificate node N serves (issuer,
#                               serial, dates, fingerprint)
#   samples/instances.jsonl     `relish apps --instances -o json`
#   journal/node-N.follow.log   journalctl -f, as it arrived
#   journal/node-N.log          the whole journal since the run began, at the end
#   wtf/                        `relish wtf -o json` every 2 minutes after a finalise
#   rotation/                   each rotate and finalise's output
#   config/                     each node.toml before and after, the app manifest
#   run.log, bootstrap.log      the harness's own log, the staged install's
#
# It takes 35 to 40 minutes with the default two rounds: ~7 min to install,
# ~5 min to reconfigure the nodes and deploy, 2 min baseline, then ~11 min a
# round, and 2 min to dump the journals and tear down.
#
# The Studio's quiet rules apply: run it only when nothing else loads the host
# (no soak, no cargo), since a starved host can make routing fail by itself.
set -euo pipefail

usage() { sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; }
fail() { printf 'repro: %s\n' "$*" >&2; exit 1; }

repository=$(cd "$(dirname "$0")/../.." && pwd)
helper=$repository/scripts/release/repro_node_ca_routing.py
checker=$repository/scripts/release/sustained_check.py
base_url=
qualified_digest=
evidence=
keep=false
rounds=2
window=600
baseline=120
leaf_lifetime=3600
while [ "$#" -gt 0 ]; do
    case $1 in
        --base-url) base_url=${2:-}; shift 2 ;;
        --qualified-digest) qualified_digest=${2:-}; shift 2 ;;
        --evidence) evidence=${2:-}; shift 2 ;;
        --keep) keep=true; shift ;;
        --rounds) rounds=${2:-}; shift 2 ;;
        --window) window=${2:-}; shift 2 ;;
        --baseline) baseline=${2:-}; shift 2 ;;
        --leaf-lifetime) leaf_lifetime=${2:-}; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; fail "unknown argument: $1" ;;
    esac
done
[ -n "$base_url" ] || { usage >&2; fail '--base-url is required'; }
for number in "$rounds" "$window" "$baseline" "$leaf_lifetime"; do
    [[ $number =~ ^[0-9]+$ ]] || fail "not a whole number: $number"
done
[ "$rounds" -ge 1 ] || fail '--rounds must be at least 1'
for tool in curl openssl perl python3; do command -v "$tool" > /dev/null || fail "$tool is required"; done

api_port=39117
ingress_port=38080
registry_port=35050
app='ca-repro'
ingress_host=ca.repro.localhost
podinfo=ghcr.io/stefanprodan/podinfo@sha256:ec73780a8425f59ea49f5bc8cdff0d598805a224fbaa1f86c67a244f250fa9da
sample_every=10
finalise_every=5
finalise_limit=600
wtf_every=120

if [ -z "$evidence" ]; then
    evidence=$(mktemp -d /var/tmp/reliaburger-repro-2713.XXXXXX)
else
    mkdir -p "$evidence"
    [ -z "$(ls -A "$evidence")" ] || fail "$evidence is not empty"
fi
evidence=$(cd "$evidence" && pwd)
mkdir -p "$evidence/samples" "$evidence/journal" "$evidence/wtf" "$evidence/rotation" "$evidence/config"
events=$evidence/events.jsonl
stop_file=$evidence/.stop
exec > >(tee -a "$evidence/run.log") 2>&1

say() { printf '%s %s\n' "$(date -u +%H:%M:%S)" "$*"; }
now() { perl -MTime::HiRes=time -e 'printf "%.3f\n", time'; }
event() { python3 "$helper" event --out "$events" "$@" || true; }

# with_timeout SECONDS COMMAND...: qualify-sustained.sh's, for the same
# reasons: macOS has no timeout(1), and limactl ignores SIGALRM. The command
# gets its own process group, which a timeout or a TERM to this wrapper kills.
# The script is a variable so a background follower can run perl itself, and
# $! is the process to TERM.
# shellcheck disable=SC2016  # Perl's variables, not the shell's
timeout_perl='
        my $seconds = shift;
        my $pid = fork() // die "fork: $!\n";
        if ($pid == 0) {
            setpgrp(0, 0);
            open(STDIN, "<", "/dev/null") if -t STDIN;
            exec(@ARGV) or die "exec: $!\n";
        }
        sub stop { kill("KILL", -$pid); waitpid($pid, 0); exit($_[0]); }
        $SIG{ALRM} = sub { stop(124) };
        $SIG{$_} = sub { stop(130) } for qw(INT TERM HUP);
        alarm($seconds);
        waitpid($pid, 0);
        exit($? & 127 ? 128 + ($? & 127) : $? >> 8);'
with_timeout() { perl -e "$timeout_perl" "$@"; }

real_home_state() {
    ls -1A "$HOME/.reliaburger" 2>/dev/null || true
    readlink "$HOME/.local/bin/relish" 2>/dev/null || true
}
real_before=$(real_home_state)

# --- the cluster ------------------------------------------------------------------

home=
relish=
limactl=
ca=
token=
vm=(none)
run_start=$(date +%s)

bootstrap() {
    say "installing a quickstart cluster from $base_url (qualify-staged-install.sh --keep; about 7 minutes)"
    local staged=("$repository/scripts/release/qualify-staged-install.sh" --base-url "$base_url" --keep
                  --record "$evidence/bootstrap-record.md")
    [ -z "$qualified_digest" ] || staged+=(--qualified-digest "$qualified_digest")
    staged+=(-- --api-port "$api_port" --ingress-port "$ingress_port" --registry-port "$registry_port")
    local result=0
    "${staged[@]}" > "$evidence/bootstrap.log" 2>&1 || result=$?
    home=$(sed -n 's/^RELIABURGER_HOME: //p' "$evidence/bootstrap.log" | head -n 1)
    case $home in
        /tmp/rbq.*|/private/tmp/rbq.*) ;;
        '') fail "the staged install made no RELIABURGER_HOME (exit $result); see $evidence/bootstrap.log" ;;
        *) fail "refusing to use RELIABURGER_HOME=$home" ;;
    esac
    [ -f "$home/clusters/laptop/state.json" ] \
        || fail "the staged install failed before a cluster existed (exit $result); see $evidence/bootstrap.log"
    # Only the tour after the install failed: the cluster is there to use.
    [ "$result" -eq 0 ] || say "the staged install's tour failed (exit $result, $(sed -n 's/^- Failed during: //p' "$evidence/bootstrap-record.md")); the cluster is installed, carrying on"
}

discover() {
    export RELIABURGER_HOME=$home RELIABURGER_NO_MODIFY_PATH=1 LIMA_HOME=$home/lima
    relish=$home/bin/relish
    limactl=$(find "$home/tools" -path '*/bin/limactl' -type f 2>/dev/null | head -n 1)
    if [ ! -x "$relish" ] || [ -z "$limactl" ]; then fail "no relish or limactl in $home"; fi
    local index name
    while read -r index name; do vm[index]=$name; done < <(python3 -c '
import json, sys
for index, node in enumerate(json.load(open(sys.argv[1]))["nodes"], 1):
    print(index, node["name"])' "$home/clusters/laptop/state.json")
    [ "${#vm[@]}" -eq 4 ] || fail 'the reproduction needs a three-node quickstart cluster'
    ca=$home/clusters/laptop/security/identity/root-ca.crt
    token=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["token"])' "$home/context.json")
    mkdir -p "$evidence/.private"
    chmod 700 "$evidence/.private"
    (umask 077 && printf 'Authorization: Bearer %s\n' "$token" > "$evidence/.private/auth-header")
    printf '%s\n' "${vm[1]}" "${vm[2]}" "${vm[3]}" > "$evidence/nodes.txt"
    say "cluster: ${vm[1]} ${vm[2]} ${vm[3]} (RELIABURGER_HOME=$home)"
}

gsh() { local node=$1; shift; with_timeout 120 "$limactl" shell --workdir / "${vm[node]}" sudo bash -c "$*"; }
gsh_in() { local node=$1; shift; with_timeout 180 "$limactl" shell --workdir / "${vm[node]}" sudo bash -s -- "$@"; }

api_url() { printf 'https://127.0.0.1:%s' "$(( api_port + $1 - 1 ))"; }
rel_on() {
    local node=$1 budget=${rel_budget:-120}; shift
    RELIABURGER_TOKEN=$token with_timeout "$budget" "$relish" --endpoint "$(api_url "$node")" --ca-cert "$ca" "$@"
}
# The first node whose API answers /v1/health.
api_node() {
    local i
    for i in 1 2 3; do
        if curl -fsS --max-time 3 --cacert "$ca" --connect-to "${vm[i]}:9117:127.0.0.1:$(( api_port + i - 1 ))" \
            "https://${vm[i]}:9117/v1/health" > /dev/null 2>&1; then
            echo "$i"
            return
        fi
    done
    echo 1
}
rel() { rel_on "$(api_node)" "$@"; }
node_index() { local i; for i in 1 2 3; do [ "${vm[i]}" != "$1" ] || { echo "$i"; return 0; }; done; return 1; }
current_leader() {
    rel --output json nodes > "$evidence/.nodes.json" 2>/dev/null || return 1
    node_index "$(python3 "$checker" nodes-json "$evidence/.nodes.json" leader | head -n 1)"
}

# One leader, three live council members.
wait_cluster() {
    local deadline=$(( $(date +%s) + $1 )) file=$evidence/.nodes.json
    while [ "$(date +%s)" -lt "$deadline" ]; do
        if rel --output json nodes > "$file" 2>/dev/null \
            && [ "$(python3 "$checker" nodes-json "$file" council | wc -l)" -eq 3 ] \
            && [ "$(python3 "$checker" nodes-json "$file" alive | wc -l)" -eq 3 ] \
            && [ "$(python3 "$checker" nodes-json "$file" leader | wc -l)" -eq 1 ]; then
            return 0
        fi
        sleep 5
    done
    return 1
}

wait_node_ready() {
    local node=$1 deadline=$(( $(date +%s) + 180 ))
    local answer
    while :; do
        answer=$(curl -fsS --max-time 5 --cacert "$ca" -H @"$evidence/.private/auth-header" \
            --connect-to "${vm[node]}:9117:127.0.0.1:$(( api_port + node - 1 ))" \
            "https://${vm[node]}:9117/v1/readiness" 2>/dev/null) || answer=
        case $answer in *'"ready":true'*) return 0 ;; esac
        [ "$(date +%s)" -lt "$deadline" ] || return 1
        sleep 3
    done
}

# node.toml for the run: the backend label on nodes 2 and 3, and the soak's
# leaf lifetime. Applied one node at a time, as the soak's configure_nodes:
# a SIGKILL (systemd restarts Bun with the new file), then the node and the
# council healthy again before the next.
configure_nodes() {
    local node settings file
    for node in 3 2 1; do
        file=$evidence/config/node-$node
        gsh "$node" 'cat /etc/reliaburger/node.toml' > "$file.orig.toml" || fail "could not read ${vm[node]}'s node.toml"
        cp "$file.orig.toml" "$file.repro.toml"
        settings=()
        [ "$node" -eq 1 ] || settings+=('node.labels.repro-backend="yes"')
        [ "$leaf_lifetime" -eq 0 ] || settings+=("security.leaf_lifetime_override_secs=$leaf_lifetime")
        [ "${#settings[@]}" -gt 0 ] || continue
        python3 "$checker" toml-set "$file.repro.toml" "${settings[@]}"
        say "node.toml on ${vm[node]}: ${settings[*]}"
        gsh_in "$node" < <(printf 'set -e\numask 077\ncat > /etc/reliaburger/node.toml.new <<"TOML"\n%s\nTOML\nmv /etc/reliaburger/node.toml.new /etc/reliaburger/node.toml\n' "$(cat "$file.repro.toml")") \
            || fail "could not write ${vm[node]}'s node.toml"
        # shellcheck disable=SC2016  # the guest's shell expands it
        gsh "$node" 'kill -9 "$(systemctl show -p MainPID --value reliaburger.service)"' || true
        sleep 5
        wait_node_ready "$node" || fail "${vm[node]} not ready after its node.toml changed (see journalctl on it)"
        wait_cluster 300 || fail "the cluster is not healthy after reconfiguring ${vm[node]}"
    done
    local deadline=$(( $(date +%s) + 180 ))
    until rel --output json nodes > "$evidence/.nodes.json" 2>/dev/null && python3 - "$evidence/.nodes.json" "${vm[2]}" "${vm[3]}" <<'PY'
import json, sys
labels = {node["node_id"]: node.get("labels", {}) for node in json.load(open(sys.argv[1]))}
sys.exit(0 if all(labels.get(name, {}).get("repro-backend") == "yes" for name in sys.argv[2:]) else 1)
PY
    do
        [ "$(date +%s)" -lt "$deadline" ] || fail 'the repro-backend labels never reached the cluster'
        sleep 5
    done
}

write_manifest() {
    cat > "$evidence/config/$app.toml" <<TOML
[app.$app]
image = "$podinfo"
command = ["./podinfo", "--port=9898"]
port = 9898
replicas = 2
memory = "16Mi-64Mi"

[app.$app.health]
path = "/readyz"
interval = 2
timeout = 1

[app.$app.ingress]
host = "$ingress_host"
path = "/"

[app.$app.placement]
required = ["repro-backend=yes"]
TOML
}

deploy() {
    write_manifest
    say "deploying $app (podinfo, 2 replicas on the repro-backend nodes, host $ingress_host)"
    rel_budget=400 rel apply --wait --timeout 300s -f "$evidence/config/$app.toml" > "$evidence/config/apply.log" 2>&1 \
        || fail "relish apply failed; see $evidence/config/apply.log"
    local deadline=$(( $(date +%s) + 120 ))
    until curl -fsS --max-time 3 -H "Host: $ingress_host" "http://127.0.0.1:$ingress_port/" > /dev/null 2>&1; do
        [ "$(date +%s)" -lt "$deadline" ] || fail "$ingress_host does not answer through 127.0.0.1:$ingress_port"
        sleep 2
    done
    rel --output json apps --instances > "$evidence/config/placement.json" 2>/dev/null || true
    say "placement: $(python3 - "$evidence/config/placement.json" "$app" 2>/dev/null <<'PY' || echo unknown
import json, sys
rows = [row for row in json.load(open(sys.argv[1])) if row.get("app_name") == sys.argv[2]]
print(", ".join("%s on %s (%s)" % (row.get("id"), row.get("node"), row.get("state")) for row in rows) or "unknown")
PY
)"
}

# --- the recorders ----------------------------------------------------------------

alive() { [ ! -f "$stop_file" ] && kill -0 "$$" 2>/dev/null; }

# record WHAT NODE FILE STARTED STATUS: one sampler line.
record() {
    local what=$1 node=$2 file=$3 started=$4 status=$5 private=$evidence/.private
    python3 "$helper" record --out "$file" --ts "$started" --node "$node" --what "$what" --exit "$status" \
        --seconds "$(perl -e 'printf "%.3f", $ARGV[1] - $ARGV[0]' "$started" "$(now)")" \
        --stdout "$private/$what-$node.out" --stderr "$private/$what-$node.err" \
        ${6:+--instances-out "$6"} || true
}

# Every 10 s: `relish nodes -o json` through NODE's own API, and the API
# certificate NODE serves.
sample_node() {
    local node=$1 next started status private=$evidence/.private
    while alive; do
        next=$(( $(date +%s) + sample_every ))
        started=$(now); status=0
        RELIABURGER_TOKEN=$token with_timeout 9 "$relish" --endpoint "$(api_url "$node")" --ca-cert "$ca" \
            --output json nodes > "$private/nodes-$node.out" 2> "$private/nodes-$node.err" || status=$?
        record nodes "${vm[node]}" "$evidence/samples/nodes-$node.jsonl" "$started" "$status"
        started=$(now); status=0
        { with_timeout 6 openssl s_client -connect "127.0.0.1:$(( api_port + node - 1 ))" -servername "${vm[node]}" \
            < /dev/null 2> "$private/served-$node.err" \
            | openssl x509 -noout -issuer -subject -serial -startdate -enddate -fingerprint -sha256 \
            > "$private/served-$node.out" 2>> "$private/served-$node.err"; } || status=$?
        record served "${vm[node]}" "$evidence/samples/served-$node.jsonl" "$started" "$status"
        while alive && [ "$(date +%s)" -lt "$next" ]; do sleep 1; done
    done
}

# Every 10 s: the instance list, which also tells the probe which node an
# instance id is on.
sample_instances() {
    local next started status
    while alive; do
        next=$(( $(date +%s) + sample_every ))
        started=$(now); status=0
        rel_budget=9 rel --output json apps --instances > "$evidence/.private/instances-any.out" \
            2> "$evidence/.private/instances-any.err" || status=$?
        record instances any "$evidence/samples/instances.jsonl" "$started" "$status" "$evidence/samples/instances-latest.json"
        while alive && [ "$(date +%s)" -lt "$next" ]; do sleep 1; done
    done
}

# NODE's Bun journal as it arrives. A dropped `limactl shell` reconnects
# from a few seconds back, so a line may appear twice, never not at all; the
# end of the run dumps the whole journal anyway.
follow_journal() {
    local node=$1 since=$run_start log=$evidence/journal/node-$1.follow.log
    while alive; do
        printf -- '-- following from @%s, %s\n' "$since" "$(date -u +%FT%TZ)" >> "$log"
        perl -e "$timeout_perl" 86400 "$limactl" shell --workdir / "${vm[node]}" sudo journalctl -u reliaburger -f \
            --since "@$since" -o short-iso-precise --no-pager >> "$log" 2>> "$evidence/journal/node-$node.follow.err" &
        echo "$!" > "$evidence/.private/follow-$node.pid"
        wait "$!" || true
        since=$(( $(date +%s) - 3 ))
        alive || break
        sleep 2
    done
}

recorders=()
start_recorders() {
    local node names=()
    for node in 1 2 3; do names+=(--node "${vm[node]}"); done
    python3 "$helper" probe --out "$evidence/probe.jsonl" --port "$ingress_port" --host "$ingress_host" --rate 5 \
        "${names[@]}" --instances "$evidence/samples/instances-latest.json" --stop-file "$stop_file" \
        --parent "$$" > "$evidence/probe.log" 2>&1 &
    recorders+=("$!")
    sample_instances & recorders+=("$!")
    for node in 1 2 3; do
        sample_node "$node" & recorders+=("$!")
        follow_journal "$node" & recorders+=("$!")
    done
    say "recorders started: the probe (5 a second through 127.0.0.1:$ingress_port), journals, nodes and certificates every ${sample_every} s"
}

stop_recorders() {
    local pid file
    touch "$stop_file"
    for file in "$evidence"/.private/follow-*.pid; do
        [ -f "$file" ] || continue
        kill -TERM "$(cat "$file")" 2>/dev/null || true
    done
    for pid in "${recorders[@]+"${recorders[@]}"}"; do
        wait "$pid" 2>/dev/null || true
    done
    recorders=()
}

# --- the rotation -----------------------------------------------------------------

# The root CA backup and its age identity, one a line: as the installer
# printed them in the bootstrap log, else where the quickstart writes them.
root_backup() {
    local line backup identity identities
    line=$(grep -m 1 'root CA: only in ' "$evidence/bootstrap.log" 2>/dev/null || true)
    backup=$(printf '%s' "$line" | sed -n 's/.*root CA: only in \(.*\), which .* opens;.*/\1/p')
    identity=$(printf '%s' "$line" | sed -n 's/.*root CA: only in .*, which \(.*\) opens;.*/\1/p')
    if [ -z "$backup" ] || [ ! -f "$backup" ] || [ ! -f "$identity" ]; then
        backup=$home/clusters/laptop/security/root-ca-backup.age
        identities=("$home"/root-backup-keys/root-*.age-identity)
        identity=${identities[0]}
    fi
    [ -f "$backup" ] && [ -f "$identity" ] || return 1
    printf '%s\n%s\n' "$backup" "$identity"
}

# Rotate the Node CA on the council leader, as the soak's rotation feature
# does (rotation_ca in sustained/features/rotation.sh).
rotate() {
    local round=$1 paths backup identity leader output status=0
    paths=$(root_backup) || fail 'no root CA backup and age identity found'
    backup=$(printf '%s\n' "$paths" | sed -n 1p)
    identity=$(printf '%s\n' "$paths" | sed -n 2p)
    leader=$(current_leader) || leader=$(api_node)
    say "round $round: relish ca rotate --role node on ${vm[leader]}"
    output=$(rel_budget=90 rel_on "$leader" ca rotate --role node --root-backup "$backup" --identity "$identity" 2>&1) \
        || status=$?
    printf '%s\n' "$output" > "$evidence/rotation/rotate-$round.log"
    if [ "$status" -ne 0 ]; then
        event --kind rotate-failed --round "$round" --detail "$output"
        fail "round $round: relish ca rotate --role node exited $status: $output"
    fi
    event --kind rotate --round "$round" --detail "leader ${vm[leader]}: $output"
}

# Finalise as soon as the council allows it: every 5 s, for up to 10 min.
finalise() {
    local round=$1 deadline leader output status attempt=0
    deadline=$(( $(date +%s) + finalise_limit ))
    while :; do
        attempt=$(( attempt + 1 ))
        leader=$(current_leader) || leader=$(api_node)
        status=0
        output=$(rel_budget=90 rel_on "$leader" ca rotate --role node --finalize 2>&1) || status=$?
        printf '%s attempt %s on %s, exit %s\n%s\n' "$(date -u +%FT%TZ)" "$attempt" "${vm[leader]}" "$status" "$output" \
            >> "$evidence/rotation/finalise-$round.log"
        if [ "$status" -eq 0 ]; then
            event --kind finalise --round "$round" --detail "leader ${vm[leader]}, attempt $attempt: $output"
            say "round $round: finalised on attempt $attempt"
            return 0
        fi
        event --kind finalise-refused --round "$round" --detail "$output"
        if [ "$(date +%s)" -ge "$deadline" ]; then
            event --kind finalise-timeout --round "$round"
            say "round $round: the finalise was still refused after ${finalise_limit} s: $output"
            return 1
        fi
        sleep "$finalise_every"
    done
}

# Non-2xx answers among the probe's last N lines.
recent_failures() {
    tail -n "$1" "$evidence/probe.jsonl" 2>/dev/null | grep -vc '"status": 2[0-9][0-9]' || true
}

# Probe for SECONDS, with a progress line a minute and, after a finalise,
# `relish wtf -o json` every two minutes.
watch_window() {
    local label=$1 seconds=$2 wtf=$3 end next_wtf next_say
    end=$(( $(date +%s) + seconds ))
    next_wtf=$(( $(date +%s) + 60 ))
    next_say=$(( $(date +%s) + 60 ))
    while [ "$(date +%s)" -lt "$end" ]; do
        if [ "$wtf" = yes ] && [ "$(date +%s)" -ge "$next_wtf" ]; then
            rel_budget=100 rel --output json wtf > "$evidence/wtf/$label-$(date -u +%H%M%S).json" 2>&1 || true
            next_wtf=$(( $(date +%s) + wtf_every ))
        fi
        if [ "$(date +%s)" -ge "$next_say" ]; then
            say "$label: $(recent_failures 300) non-2xx in the last minute; $(( end - $(date +%s) )) s to go"
            next_say=$(( $(date +%s) + 60 ))
        fi
        sleep 5
    done
}

# --- the end ----------------------------------------------------------------------

verdict_status=
summarise() {
    [ -f "$evidence/probe.jsonl" ] || return 0
    verdict_status=0
    python3 "$helper" summarise --probe "$evidence/probe.jsonl" --events "$events" \
        --json "$evidence/summary.json" > "$evidence/summary.txt" || verdict_status=$?
    cat "$evidence/summary.txt"
}

dump_journals() {
    local node
    for node in 1 2 3; do
        gsh "$node" "journalctl -u reliaburger --since @$run_start -o short-iso-precise --no-pager" \
            > "$evidence/journal/node-$node.log" 2> "$evidence/journal/node-$node.err" \
            || say "could not dump ${vm[node]}'s journal; the follow log is all there is"
    done
}

teardown() {
    local cluster
    [ -n "$home" ] && [ -x "$home/bin/relish" ] || return 0
    for cluster in "$home"/clusters/*/; do
        [ -d "$cluster" ] || continue
        "$home/bin/relish" local destroy --name "$(basename "$cluster")" --yes >> "$evidence/teardown.log" 2>&1 \
            || { say "relish local destroy failed; $home is left in place"; return 1; }
    done
    "$home/bin/relish" uninstall --yes >> "$evidence/teardown.log" 2>&1 \
        || { say "relish uninstall failed; $home is left in place"; return 1; }
    rm -rf "$home"
}

finish() {
    local status=$?
    trap - EXIT
    set +e
    stop_recorders
    if [ "${#vm[@]}" -eq 4 ]; then dump_journals; fi
    summarise
    if [ "$keep" = true ] && [ -n "$home" ]; then
        say "kept: RELIABURGER_HOME=$home LIMA_HOME=$home/lima $home/bin/relish ..."
    elif ! teardown; then
        status=1
    fi
    if [ "$(real_home_state)" != "$real_before" ]; then
        say "$HOME/.reliaburger or $HOME/.local/bin/relish changed during the run"
        status=1
    fi
    if [ "$status" -eq 0 ] && [ -n "$verdict_status" ]; then status=$verdict_status; fi
    say "evidence: $evidence"
    exit "$status"
}
trap finish EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP

say "evidence: $evidence"
bootstrap
discover
wait_cluster 300 || fail 'the new cluster is not healthy'
configure_nodes
deploy
start_recorders
event --kind baseline
say "baseline: ${baseline} s of probing before any rotation"
watch_window baseline "$baseline" no
for round in $(seq 1 "$rounds"); do
    rotate "$round"
    if ! finalise "$round"; then
        say 'stopping: a rotation that is not finalised blocks the next'
        break
    fi
    watch_window "round-$round" "$window" yes
    event --kind window-end --round "$round"
done
say 'done probing'
