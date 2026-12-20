#!/usr/bin/env bash
# The exit test of #656: on a quickstart cluster, `relish drain` empties a
# node of what can restart elsewhere and names the rest.
#
# Runs against a three-node laptop cluster that `relish setup --quickstart
# --nodes 3` already built, and leaves it running. Use a throwaway cluster:
# the run restarts one node's Bun once (to allow a host path there),
# cordons and drains nodes, and deletes the apps it made (all named `dq-*`,
# in the default namespace) when it ends. The host-path setting and the
# directory stay on that node.
#
#   RELIABURGER_HOME=/path/to/cluster-home \
#     scripts/release/qualify-drain.sh --relish /path/to/relish
#
# What it checks, on the last node `relish local status` lists:
#   - a cordon keeps new work off a node, and an uncordon lets it back;
#   - a drain moves a three-replica app and a single-replica app, each
#     replacement serving before the old replica stops (the ingress answers
#     200 throughout);
#   - a managed-volume app and a host-path app block it by name, a daemon
#     set's copy stays, a single-attempt job is waited for and a
#     `replay_unknown` job goes back to the queue;
#   - a timeout leaves the node cordoned and stops nothing;
#   - `--force` stops the blocked apps, leaves their data and says so, and
#     the node then runs nothing but the daemon set's copy;
#   - uncordon puts the stopped apps back on their data and the node back
#     into scheduling;
#   - a drain with nothing to wait for but blocked apps exits 1 at once;
#   - a node with nothing blocked (another one) drains to exit 0;
#   - a read-only token can't cordon, drain or uncordon.
# It writes a Markdown record and keeps every transcript beside it.
set -euo pipefail

usage() {
    echo "usage: RELIABURGER_HOME=DIR $0 [--relish PATH] [--evidence DIR] [--record FILE] [--job-seconds N]" >&2
    exit 2
}

relish=relish
evidence=
record=
job_seconds=150
while [[ $# -gt 0 ]]; do
    case $1 in
        --relish) relish=${2:?}; shift 2 ;;
        --evidence) evidence=${2:?}; shift 2 ;;
        --record) record=${2:?}; shift 2 ;;
        --job-seconds) job_seconds=${2:?}; shift 2 ;;
        *) usage ;;
    esac
done
export RELIABURGER_HOME=${RELIABURGER_HOME:-$HOME/.reliaburger}
[[ -n $evidence ]] || evidence=$(mktemp -d "${TMPDIR:-/tmp}/reliaburger-drain.XXXXXX")
mkdir -p "$evidence"
[[ -n $record ]] || record=$evidence/record.md
started=$(date -u +%Y-%m-%dT%H:%M:%SZ)
image='public.ecr.aws/docker/library/busybox@sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028'
host_path=/srv/reliaburger-drain-qualify
drain_timeout=45

say() { printf '%s %s\n' "$(date -u +%H:%M:%S)" "$*"; }
die() { say "FAIL: $*" >&2; exit 1; }
r() { "$relish" "$@"; }
# pyq EXPRESSION [ARG...]: print a Python expression over the JSON on stdin
# (`d`), with the arguments in `a`.
pyq() {
    local expression=$1
    shift
    python3 -c 'import json, sys
d = json.load(sys.stdin)
a = sys.argv[2:]
print(eval(sys.argv[1]))' "$expression" "$@"
}

rows=()
failures=0
row() { # NAME PASS|FAIL|INFO DETAIL
    rows+=("| $1 | $2 | $3 |")
    say "$2: $1: $3"
    if [[ $2 == FAIL ]]; then failures=$((failures + 1)); fi
}
# check NAME DETAIL COMMAND...: PASS when the command succeeds.
check() {
    local name=$1 detail=$2
    shift 2
    if "$@"; then row "$name" PASS "$detail"; else row "$name" FAIL "$detail"; fi
}
wait_until() { # SECONDS COMMAND...
    local deadline=$(($(date +%s) + $1))
    shift
    until "$@" >/dev/null 2>&1; do
        [[ $(date +%s) -lt $deadline ]] || return 1
        sleep 2
    done
}

# --- the cluster ---------------------------------------------------------
r local status -o json > "$evidence/local-status.json" || die "relish local status: is RELIABURGER_HOME a quickstart cluster's?"
nodes=()
while IFS= read -r name; do nodes+=("$name"); done < <(pyq '"\n".join(n["name"] for n in d["nodes"])' < "$evidence/local-status.json")
[[ ${#nodes[@]} -eq 3 ]] || die "needs a three-node quickstart cluster, found ${#nodes[@]} node(s)"
target=${nodes[2]}
others=("${nodes[0]}" "${nodes[1]}")
ingress=$(pyq 'd["service_endpoints"]["ingress_http"]' < "$RELIABURGER_HOME/context.json")
limactl=$(echo "$RELIABURGER_HOME"/tools/lima-*/bin/limactl)
on_target() { LIMA_HOME="$RELIABURGER_HOME/lima" "$limactl" shell "$target" sudo "$@"; }
r nodes -o json > "$evidence/nodes-before.json"
say "draining $target of ${nodes[*]}; ingress $ingress; evidence in $evidence"

# instances APP: one line per instance, "node state pid".
instances() {
    r apps "$1" -o json 2>/dev/null | pyq '"\n".join("%s %s %s" % (i["node"], i["state"], i["pid"]) for i in d)' | awk NF
}
ready_on() { instances "$1" | awk -v node="$2" '$1 == node && $2 == "ready"' | wc -l | tr -d ' '; }
ready() { instances "$1" | awk '$2 == "ready"' | wc -l | tr -d ' '; }
is_ready() { [[ $(ready "$1") -eq $2 ]]; } # APP COUNT
# running_on JOB: the nodes its running instances are on, space separated.
running_on() { instances "$1" | awk '$2 == "running" {print $1}' | sort | tr '\n' ' ' | sed 's/ $//'; }
cordoned_by() { # NODE: the reasons, space separated
    r nodes -o json | pyq '" ".join(c["reason"] for n in d if n["node_id"] == a[0] for c in n["cordoned_by"])' "$1"
}
all_alive() { [[ $(r nodes -o json | pyq 'sum(n["state"] == "alive" for n in d)') -eq 3 ]]; }

probe_pids=()
cleanup() {
    local pid node
    for pid in ${probe_pids[@]+"${probe_pids[@]}"}; do kill "$pid" 2>/dev/null || true; done
    for node in "${nodes[@]}"; do r uncordon "$node" >/dev/null 2>&1 || true; done
    for app in dq-web dq-solo dq-db dq-files dq-ship dq-late dq-back; do
        r delete "$app" >/dev/null 2>&1 || true
    done
}
trap cleanup EXIT

app() { # NAME REPLICAS COMMAND
    cat <<EOF
[app.$1]
image = "$image"
command = ["/bin/sh", "-c", "$3"]
port = 8080
replicas = $2
cpu = "50m-200m"
memory = "16Mi-48Mi"
[app.$1.health]
path = "/"
interval = 1
timeout = 1
threshold_healthy = 1
[app.$1.env]
PATH = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin"
[[app.$1.config_file]]
path = "/www/index.html"
content = "$1\n"
EOF
}
serve='exec httpd -f -p 8080 -h /www'
{
    app dq-db 1 "[ -f /data/marker ] || date -u +%s > /data/marker; $serve"
    printf '[[app.dq-db.volumes]]\npath = "/data"\n\n'
    app dq-files 1 "[ -f /import/marker ] || date -u +%s > /import/marker; $serve"
    printf '[[app.dq-files.volumes]]\nsource = "%s"\npath = "/import"\n\n' "$host_path"
    app dq-solo 1 "$serve"
    printf '[app.dq-solo.ingress]\nhost = "dq-solo.localhost"\n'
} > "$evidence/pinned.toml"
{
    app dq-web 3 "$serve"
    printf '[app.dq-web.ingress]\nhost = "dq-web.localhost"\n\n'
    app dq-ship '"*"' "$serve"
} > "$evidence/movers.toml"
app dq-late 2 "$serve" > "$evidence/late.toml"
app dq-back 3 "$serve" > "$evidence/back.toml"
cat > "$evidence/jobs.toml" <<EOF
[job.dq-once]
image = "$image"
command = ["/bin/sh", "-c", "echo once-started; sleep $job_seconds; echo once-done"]
cpu = "50m-100m"
memory = "16Mi-32Mi"
max_attempts = 1
task_timeout_secs = 900

[job.dq-again]
image = "$image"
command = ["/bin/sh", "-c", "echo again-started; sleep $job_seconds; echo again-done"]
cpu = "50m-100m"
memory = "16Mi-32Mi"
max_attempts = 4
replay_unknown = true
task_timeout_secs = 900
EOF

# --- a host path on the target -------------------------------------------
if ! on_target grep -q "allowed_host_paths = \[\"$host_path\"\]" /etc/reliaburger/node.toml; then
    if on_target grep -q '^allowed_host_paths' /etc/reliaburger/node.toml; then
        die "$target's node.toml already sets allowed_host_paths; add $host_path to it and restart its Bun"
    fi
    say "allowing $host_path on $target and restarting its Bun"
    on_target sed -i "s|^volumes = .*|&\nallowed_host_paths = [\"$host_path\"]|" /etc/reliaburger/node.toml
    on_target grep -q "allowed_host_paths = \[\"$host_path\"\]" /etc/reliaburger/node.toml \
        || die "couldn't add allowed_host_paths to $target's node.toml"
    on_target mkdir -p "$host_path"
    on_target chmod 777 "$host_path"
    on_target systemctl restart reliaburger
    sleep 10
fi
on_target mkdir -p "$host_path"
wait_until 90 all_alive || die "not every node is alive"
wait_until 90 r local status || die "relish local status isn't ready"

# --- 1. cordon ------------------------------------------------------------
for node in "${others[@]}"; do
    r cordon "$node" -o json > "$evidence/cordon-$node.json"
done
check "cordon" "\`relish cordon\` on ${others[*]}: each answers cordoned by \`operator\`, and \`relish nodes\` agrees" \
    test "$(cordoned_by "${others[0]}")$(cordoned_by "${others[1]}")" = operatoroperator
r nodes > "$evidence/nodes-cordoned.txt"
r apply "$evidence/pinned.toml" > "$evidence/apply-pinned.txt" 2>&1
r batch "$evidence/jobs.toml" -o json > "$evidence/batch.json" 2> "$evidence/batch.err"
batch=$(pyq 'd["batch_id"]' < "$evidence/batch.json")
pinned_placed() {
    [[ $(ready_on dq-db "$target")$(ready_on dq-files "$target")$(ready_on dq-solo "$target") == 111 ]] \
        && [[ $(running_on dq-once)$(running_on dq-again) == "$target$target" ]]
}
check "a cordoned node takes no new work" "three apps and two jobs submitted with ${others[*]} cordoned all run on $target" \
    wait_until 120 pinned_placed
r top > "$evidence/top-pinned.txt" 2>&1 || true

# --- 2. uncordon ----------------------------------------------------------
for node in "${others[@]}"; do
    r uncordon "$node" -o json > "$evidence/uncordon-$node.json"
done
r apply "$evidence/movers.toml" > "$evidence/apply-movers.txt" 2>&1
movers_placed() {
    is_ready dq-web 3 && is_ready dq-ship 3 \
        && [[ $(ready_on dq-web "${others[0]}")$(ready_on dq-web "${others[1]}")$(ready_on dq-web "$target") == 111 ]]
}
check "uncordon" "${others[*]} uncordoned; a three-replica app then has one ready replica on each node, and a daemon set one each" \
    wait_until 120 movers_placed
r top > "$evidence/top-before.txt" 2>&1 || true
db_pid=$(instances dq-db | awk '{print $3}')
files_pid=$(instances dq-files | awk '{print $3}')
db_marker=$(r exec dq-db -- cat /data/marker 2>/dev/null)
files_marker=$(r exec dq-files -- cat /import/marker 2>/dev/null)

# The ingress, five times a second, for both apps that move.
probe() { # HOST FILE
    while :; do
        printf '%s %s\n' "$(date -u +%H:%M:%S)" \
            "$(curl -s -o /dev/null -m 2 -w '%{http_code}' -H "Host: $1" "$ingress/")" >> "$2"
        sleep 0.2
    done
}
# A new route takes a moment to reach the ingress, so wait for it first.
answers() { [[ $(curl -s -o /dev/null -m 2 -w '%{http_code}' -H "Host: $1" "$ingress/") == 200 ]]; }
wait_until 60 answers dq-web.localhost || die "the ingress doesn't answer for dq-web"
wait_until 60 answers dq-solo.localhost || die "the ingress doesn't answer for dq-solo"
probe dq-web.localhost "$evidence/probe-web.log" &
probe_pids+=($!)
probe dq-solo.localhost "$evidence/probe-solo.log" &
probe_pids+=($!)
# How many replicas of each are ready, every second.
# A sample counts only when the API answered for both.
(while :; do
    if web=$(r apps dq-web -o json 2>/dev/null) && solo=$(r apps dq-solo -o json 2>/dev/null); then
        printf '%s web %s solo %s\n' "$(date -u +%H:%M:%S)" \
            "$(pyq 'sum(i["state"] == "ready" for i in d)' <<< "$web")" \
            "$(pyq 'sum(i["state"] == "ready" for i in d)' <<< "$solo")" >> "$evidence/ready.log"
    fi
    sleep 1
done) &
probe_pids+=($!)
sleep 3

# --- 3. a drain that times out ---------------------------------------------
(sleep 8
    r wtf > "$evidence/drain-1-wtf.txt" 2>&1
    r wtf -o json > "$evidence/drain-1-wtf.json" 2>&1
    r nodes > "$evidence/drain-1-nodes.txt" 2>&1
    r status > "$evidence/drain-1-status.txt" 2>&1) &
set +e
r drain "$target" --timeout "${drain_timeout}s" > "$evidence/drain-1.txt" 2>&1
code=$?
set -e
wait $! || true
r drain status "$target" -o json > "$evidence/drain-1-status.json"
r drain status "$target" > "$evidence/drain-1-status-human.txt"
check "drain, timed out" "\`relish drain $target --timeout ${drain_timeout}s\` exits 1 and says its timeout passed; the status's phase is \`timed_out\`" \
    test "$code$(pyq 'd["phase"]' < "$evidence/drain-1-status.json")$(grep -c 'its timeout passed' "$evidence/drain-1.txt")" = 1timed_out1
check "restartable replicas moved" "nothing left \`moving\` or \`stopping\`; dq-web has 3 ready replicas and dq-solo 1, none on $target" \
    test "$(pyq 'len(d["moving"]) + len(d["stopping"])' < "$evidence/drain-1-status.json")$(ready dq-web)$(ready dq-solo)$(ready_on dq-web "$target")$(ready_on dq-solo "$target")" = 03100
check "blocked workloads named" "the status names dq-db (\`managed_volume\`) and dq-files (\`host_path\`) as blocked" \
    test "$(pyq '" ".join(sorted(b["app"]["name"] + ":" + b["blocker"] for b in d["blocked"]))' < "$evidence/drain-1-status.json")" = "dq-db:managed_volume dq-files:host_path"
check "the daemon set stays" "the status lists dq-ship under \`stays\`, and its copy on $target is ready" \
    test "$(pyq '" ".join(s["app"]["name"] for s in d["stays"])' < "$evidence/drain-1-status.json")$(ready_on dq-ship "$target")" = dq-ship1
check "a single-attempt job is waited for" "the status's only job is dq-once, with \`requeued\` false, and it still runs on $target" \
    test "$(pyq '" ".join("%s:%s" % (j["job"], j["requeued"]) for j in d["jobs"])' < "$evidence/drain-1-status.json")$(running_on dq-once)" = "dq-once:False$target"
again_on=$(running_on dq-again)
check "a replay_unknown job is requeued" "dq-again no longer runs on $target; it runs on: $again_on" \
    test -n "$again_on" -a "$again_on" != "$target"
check "a timeout stops nothing blocked" "dq-db and dq-files are ready on $target with the pids they had before the drain" \
    test "$(instances dq-db | awk '{print $1 $2 $3}')$(instances dq-files | awk '{print $1 $2 $3}')" = "${target}ready${db_pid}${target}ready${files_pid}"
check "a timeout leaves the node cordoned" "\`relish nodes\` shows $target cordoned by \`drain\`" \
    test "$(cordoned_by "$target")" = drain
r apply "$evidence/late.toml" > "$evidence/apply-late.txt" 2>&1
wait_until 90 is_ready dq-late 2 || true
check "nothing new lands on the drained node" "a two-replica app applied now has both replicas ready, none on $target" \
    test "$(ready dq-late)$(ready_on dq-late "$target")" = 20
if grep -qi 'drain' "$evidence/drain-1-wtf.txt"; then
    row "\`relish wtf\` during the drain" INFO "names the drain (\`drain-1-wtf.txt\`)"
else
    row "\`relish wtf\` during the drain" INFO "says nothing of the drain or the cordon: $(tail -1 "$evidence/drain-1-wtf.txt") (\`drain-1-wtf.txt\`)"
fi

# --- 4. a forced drain ------------------------------------------------------
set +e
r drain "$target" --force > "$evidence/drain-2-force.txt" 2>&1
code=$?
set -e
r drain status "$target" -o json > "$evidence/drain-2-status.json"
r top > "$evidence/top-forced.txt" 2>&1 || true
r apps > "$evidence/apps-forced.txt" 2>&1 || true
check "drain --force" "\`relish drain $target --force\` exits 0 once dq-once has finished; the phase is \`drained\`" \
    test "$code$(pyq 'd["phase"]' < "$evidence/drain-2-status.json")" = 0drained
check "forced stops are reported as stops" "the status lists dq-db and dq-files under \`stopped\` with their blockers, and nothing under \`moving\` or \`blocked\`" \
    test "$(pyq '" ".join(sorted(s["app"]["name"] + ":" + s["blocker"] for s in d["stopped"])) + str(len(d["moving"]) + len(d["blocked"]))' < "$evidence/drain-2-status.json")" = "dq-db:managed_volume dq-files:host_path0"
check "a forced stop isn't a move" "dq-db and dq-files have no instance on any node" \
    test "$(instances dq-db | wc -l | tr -d ' ')$(instances dq-files | wc -l | tr -d ' ')" = 00
running_on_target=$(r top -o json | pyq '" ".join(sorted(i["app_name"] for i in d if i["node"] == a[0] and i["state"] != "stopped"))' "$target")
check "the drained node holds nothing that restarts" "all $target still runs: $running_on_target" \
    test "$running_on_target" = dq-ship
check "forced stops leave data in place" "both markers are still on $target's disk, unchanged" \
    test "$(on_target cat "/var/lib/reliaburger/volumes/default/dq-db/data/marker")$(on_target cat "$host_path/marker")" = "$db_marker$files_marker"
r batch-status "$batch" -o json > "$evidence/batch-status.json" 2>&1 || true
job_done() {
    r batch-status "$batch" -o json > "$evidence/batch-status.json" 2>/dev/null
    [[ $(pyq '"%s %s %s" % (d["status"], d["succeeded"], d["failed"])' < "$evidence/batch-status.json") == "Succeeded 2 0" ]]
}
check "both jobs finish" "batch $batch: 2 succeeded, 0 failed (dq-once on $target, dq-again after its requeue)" \
    wait_until $((job_seconds + 120)) job_done

# --- 5. uncordon the drained node -------------------------------------------
r uncordon "$target" -o json > "$evidence/uncordon-target.json"
back_on_data() {
    [[ $(ready_on dq-db "$target")$(ready_on dq-files "$target") == 11 ]] \
        && [[ $(r exec dq-db -- cat /data/marker 2>/dev/null)$(r exec dq-files -- cat /import/marker 2>/dev/null) == "$db_marker$files_marker" ]]
}
check "uncordon puts stopped apps back on their data" "dq-db and dq-files are ready on $target again and read the markers they wrote before the drain" \
    wait_until 120 back_on_data
set +e
r drain status "$target" > "$evidence/drain-status-after-uncordon.txt" 2>&1
code=$?
set -e
check "uncordon ends the drain" "\`relish drain status $target\` exits 1 (it isn't being drained), and \`relish nodes\` shows no cordon" \
    test "$code$(cordoned_by "$target")" = 1
r apply "$evidence/back.toml" > "$evidence/apply-back.txt" 2>&1
back_placed() { is_ready dq-back 3 && [[ $(ready_on dq-back "$target") -eq 1 ]]; }
check "the node schedules again" "a three-replica app applied now gets a ready replica on $target" \
    wait_until 120 back_placed

# --- 6. a drain with only blocked work --------------------------------------
set +e
r drain "$target" -o json > "$evidence/drain-3.json" 2> "$evidence/drain-3.err"
code=$?
set -e
check "drain, only blocked work left" "\`relish drain $target\` moves dq-back's replica and exits 1 while still \`draining\`, with 2 blocked and nothing moving; it names \`--force\` and \`uncordon\`" \
    test "$code$(pyq 'd["phase"] + str(len(d["blocked"])) + str(len(d["moving"]) + len(d["stopping"]))' < "$evidence/drain-3.json")$(grep -c -- '--force.*uncordon' "$evidence/drain-3.err")" = 1draining201
r drain status "$target" > "$evidence/drain-3-status-human.txt" 2>&1 || true
r uncordon "$target" > "$evidence/uncordon-target-2.txt" 2>&1

# --- 7. a node with nothing blocked ------------------------------------------
second=${others[0]}
set +e
r drain "$second" > "$evidence/drain-4.txt" 2>&1
code=$?
set -e
r drain status "$second" -o json > "$evidence/drain-4-status.json"
running_on_second=$(r top -o json | pyq '" ".join(sorted(set(i["app_name"] for i in d if i["node"] == a[0] and i["state"] != "stopped")))' "$second")
check "a node with nothing blocked drains" "\`relish drain $second\` (the node with the ingress forward) exits 0, phase \`drained\`; it still runs only: $running_on_second" \
    test "$code$(pyq 'd["phase"]' < "$evidence/drain-4-status.json")$running_on_second" = 0draineddq-ship

# --- 8. authorisation ---------------------------------------------------------
token=$(r token create --name "dq-read-only-$$" --role read-only --ttl-days 1 -o json 2>/dev/null | pyq 'd["token"]')
: > "$evidence/read-only-token.txt"
refused=0
for command in "cordon ${others[1]}" "drain ${others[1]} --no-wait" "uncordon $second"; do
    echo "+ relish $command" >> "$evidence/read-only-token.txt"
    # shellcheck disable=SC2086
    if ! RELIABURGER_TOKEN=$token "$relish" $command >> "$evidence/read-only-token.txt" 2>&1 \
        && [[ $(tail -1 "$evidence/read-only-token.txt") == *"status 403"* ]]; then
        refused=$((refused + 1))
    fi
done
check "a read-only token is refused" "cordon, drain and uncordon each answer 403 with a read-only token; $second stays cordoned by \`drain\`" \
    test "$refused$(cordoned_by "$second")$(cordoned_by "${others[1]}")" = 3drain
r uncordon "$second" > "$evidence/uncordon-second.txt" 2>&1

# --- the ingress, over the whole run -------------------------------------------
for pid in "${probe_pids[@]}"; do kill "$pid" 2>/dev/null || true; done
probe_pids=()
for name in web solo; do
    total=$(wc -l < "$evidence/probe-$name.log" | tr -d ' ')
    bad=$(awk '$2 != 200' "$evidence/probe-$name.log" | wc -l | tr -d ' ')
    check "dq-$name kept serving" "$total requests through the ingress over every drain, $bad not 200 (\`probe-$name.log\`)" \
        test "$total" -gt 100 -a "$bad" -eq 0
done
least_web=$(awk '{print $3}' "$evidence/ready.log" | sort -n | head -1)
least_solo=$(awk '{print $5}' "$evidence/ready.log" | sort -n | head -1)
check "replacements before stops" "sampled each second, dq-web never had fewer than $least_web ready replicas (of 3) and dq-solo never fewer than $least_solo (of 1) (\`ready.log\`)" \
    test "$least_web" -ge 3 -a "$least_solo" -ge 1

# --- the record ------------------------------------------------------------------
verdict=PASS
[[ $failures -eq 0 ]] || verdict=FAIL
{
    echo "## The script's record: $verdict"
    echo
    echo "$started to $(date -u +%Y-%m-%dT%H:%M:%SZ). A three-node quickstart cluster, drained by \`scripts/release/qualify-drain.sh\`."
    echo
    echo "| | |"
    echo "|---|---|"
    echo "| relish | \`$(r --version)\` |"
    echo "| Nodes | $(pyq '", ".join("%s (bun %s)" % (n["node_id"], n["version"]) for n in d)' < "$evidence/nodes-before.json") |"
    echo "| Host | $(sw_vers -productName 2>/dev/null || uname -s) $(sw_vers -productVersion 2>/dev/null || uname -r), $(uname -m) |"
    echo "| Drained | $target, then $second |"
    echo "| Jobs | dq-once and dq-again sleep $job_seconds s; the first drain's timeout is $drain_timeout s |"
    echo
    echo "| Step | Result | Detail |"
    echo "|---|---|---|"
    printf '%s\n' "${rows[@]}"
} > "$record"
cat "$record"
say "$verdict; record: $record; evidence: $evidence"
[[ $failures -eq 0 ]]
