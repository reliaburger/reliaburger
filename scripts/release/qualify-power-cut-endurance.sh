#!/usr/bin/env bash
# shellcheck disable=SC2016  # single-quoted guest commands expand in the guest
# Power-cut endurance (#2067): build a one-node quickstart cluster from a
# published release, or a staged candidate, run the soak's volume writer and
# Redis on it, then cut its power at random intervals, again and again, and
# after every cut check that it came back by itself with nothing
# acknowledged lost. Steps 1 and 2 of docs/plans/2026-11-18-plan-power-cut-endurance.md.
#
# With --nodes 3 the cluster has three nodes, and each cut hits all of them at
# once, all of them with the power back one node after another, or one node.
# power_cut/three_nodes.py makes those cuts and says what it checks besides.
# --nodes 3 hasn't run yet.
#
# Either way the run also writes history.jsonl, in the format of
# docs/design/torture-history.md (power_cut/history.py).
#
# After each cut the harness only powers the VM on (`limactl start`) and
# reads; it never repairs anything. The checks (numbered as in the plan):
#   I1  /data/seq holds 1..N; the writer started again after the cut and
#       each start since then resumed at or past the last ACK read before
#       the cut; a start between the cuts resumed at or past the previous
#       cut's ACK
#   I2  the Redis counter never goes backwards; the client started again
#       after the cut and each start since then found it at or past the last
#       INCR read before the cut; a start between the cuts found it at or
#       past the previous cut's INCR
#   I4  Bun started once since boot, never exited, logged no panic or store error
#   I6  Bun answered within 120 s of power-on; the cluster settled within 300 s
#   I7  every workload runs exactly once
#
# The cluster lives in an isolated RELIABURGER_HOME under /tmp; the real
# ~/.reliaburger and ~/.local/bin/relish are never used. It refuses to start,
# and stops between cuts (powering the cluster off cleanly), when
# power_cut/quiet.py says a release gate holds the host; --resume picks the
# run up again. Any other early exit (a harness error, a failed install, an
# interrupt) marks the run aborted and prints where the cluster and the
# evidence are. Between cuts it stops the cluster cleanly, and --resume
# carries on; mid-cut (a cut made but not recorded) it forces the VM off and
# the run can't resume.
#
# Usage:
#   scripts/release/qualify-power-cut-endurance.sh (--release X.Y.Z | --base-url URL --qualified-digest SHA) [options]
#
#   --release X.Y.Z         install this published release with the website's
#                           `curl | sh`
#   --base-url URL          or a staged candidate (the staging pre-release)
#   --qualified-digest SHA  require the candidate's candidate.json to have this SHA-256
#   --tier T                quick (1 h, a cut every 2-10 minutes) or custom
#                           (the default; set --duration)
#   --duration D            how long to keep cutting: 40m, 6h, 2d (default: the tier's)
#   --work MIN-MAX          seconds of work between cuts (default 120-600)
#   --off MIN-MAX           seconds the power stays off (default 5-60)
#   --nodes N               1 (the default) or 3
#   --evidence DIR          evidence directory (default: a new
#                           /var/tmp/reliaburger-power-cut.XXXXXX)
#   --seed N                seed for every random choice (default: a new one)
#   --port-offset N         add N (up to 500) to the cluster's API, ingress
#                           and registry ports, 31000, 31600 and 32200, so
#                           several runs can share a host (default 0)
#   --resume                carry on the run in --evidence: same cluster, seed
#                           and counts; refused once a cut has violated
#                           something, so the kept state stays as it was
#   --rejudge DIR           run today's checker over the cuts recorded in DIR,
#                           offline, print the verdicts and exit; writes nothing
#   --keep                  leave the cluster and the installation afterwards
#   --plan                  print the cut schedule these options give and exit
set -euo pipefail

usage() { sed -n '3,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; }
fail() { printf 'power-cut: %s\n' "$*" >&2; exit 1; }
say() { printf '%s %s\n' "$(date -u +%H:%M:%S)" "$*"; }

repository=$(cd "$(dirname "$0")/../.." && pwd)
here=$repository/scripts/release/power_cut
endurance() { python3 "$here/endurance.py" "$@"; }
quiet() { python3 "$here/quiet.py" check; }
# with_timeout SECONDS COMMAND...: run COMMAND, killing it and everything it
# started after SECONDS (status 124). Not `perl -e 'alarm; exec'`: limactl is
# a Go program, and Go catches SIGALRM and ignores it, so a `limactl shell`
# to a guest that went away under it would hang for good (the calibration's
# sysrq run did, 17 November 2026). The command gets its own process group,
# so the ssh it starts dies with it and can't hold a pipe open. A SIGTERM to
# it kills the group the same way (status 143). Nothing run through it reads
# standard input.
with_timeout() {
    perl -e '
        my $seconds = shift;
        my $pid = fork() // die "fork: $!\n";
        if ($pid == 0) { setpgrp(0, 0); exec(@ARGV) or die "exec: $!\n"; }
        $SIG{ALRM} = sub { kill("KILL", -$pid); waitpid($pid, 0); exit(124); };
        $SIG{TERM} = sub { kill("KILL", -$pid); waitpid($pid, 0); exit(143); };
        alarm($seconds);
        waitpid($pid, 0);
        exit($? & 127 ? 128 + ($? & 127) : $? >> 8);' "$@" < /dev/null
}
now() { date +%s; }
now_ms() { perl -MTime::HiRes=time -e 'printf "%d\n", time() * 1000'; }
seconds() {
    case $1 in
        *m) echo $(( ${1%m} * 60 )) ;;
        *h) echo $(( ${1%h} * 3600 )) ;;
        *d) echo $(( ${1%d} * 86400 )) ;;
        *[!0-9]*|'') fail "a duration is a number of minutes, hours or days, like 40m, 6h or 2d (not $1)" ;;
        *) echo "$1" ;;
    esac
}
range() {
    [[ $1 =~ ^([0-9]+)-([0-9]+)$ ]] && [ "${BASH_REMATCH[1]}" -le "${BASH_REMATCH[2]}" ] \
        || fail "a range is MIN-MAX seconds, like 120-600 (not $1)"
    echo "${BASH_REMATCH[1]} ${BASH_REMATCH[2]}"
}

release=
base_url=
qualified_digest=
tier=custom
duration=
work=120-600
off=5-60
evidence=
seed=
resume=false
keep=false
plan=false
port_offset=0
rejudge=
nodes=1
while [ "$#" -gt 0 ]; do
    case $1 in
        --release) release=${2:-}; shift 2 ;;
        --base-url) base_url=${2:-}; shift 2 ;;
        --qualified-digest) qualified_digest=${2:-}; shift 2 ;;
        --tier) tier=${2:-}; shift 2 ;;
        --duration) duration=${2:-}; shift 2 ;;
        --work) work=${2:-}; shift 2 ;;
        --off) off=${2:-}; shift 2 ;;
        --evidence) evidence=${2:-}; shift 2 ;;
        --seed) seed=${2:-}; shift 2 ;;
        --nodes) nodes=${2:-}; shift 2 ;;
        --resume) resume=true; shift ;;
        --keep) keep=true; shift ;;
        --plan) plan=true; shift ;;
        --port-offset) port_offset=${2:-}; shift 2 ;;
        --rejudge) rejudge=${2:-}; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; fail "unknown argument: $1" ;;
    esac
done
if [ -n "$rejudge" ]; then
    [ -f "$rejudge/cuts.jsonl" ] || fail "no cuts.jsonl in $rejudge"
    exec python3 "$here/endurance.py" rejudge --evidence "$rejudge"
fi
case $tier in
    quick) duration=${duration:-60m} ;;
    custom) [ -n "$duration" ] || [ "$resume" = true ] || fail 'a custom tier needs --duration' ;;
    *) fail "unknown tier $tier (quick or custom; the day and week tiers come with step 2)" ;;
esac
read -r work_min work_max < <(range "$work")
read -r off_min off_max < <(range "$off")
[ -z "$seed" ] || [[ $seed =~ ^[0-9]+$ ]] || fail '--seed takes a whole number'
[[ $port_offset =~ ^[0-9]+$ ]] && [ "$port_offset" -le 500 ] || fail '--port-offset takes a whole number up to 500'

case $nodes in 1 | 3) ;; *) fail '--nodes takes 1 or 3' ;; esac

if [ "$plan" = true ]; then
    if [ "$nodes" = 3 ]; then
        exec python3 "$here/three_nodes.py" plan --seed "${seed:-0}" --work "$work_min" "$work_max" --off "$off_min" "$off_max"
    fi
    endurance plan --seed "${seed:-0}" --duration "$(seconds "$duration")" --min "$work_min" --max "$work_max"
    exit 0
fi

if [ "$resume" = true ]; then
    [ -f "$evidence/run.json" ] || fail "--resume needs --evidence with a run.json"
    # Carrying on would power the kept VM on and overwrite what the
    # violation left (run 10 did, after cut 13).
    if ! violated=$(endurance violations --evidence "$evidence"); then
        fail "not resuming: $(echo "$violated" | paste -sd ';' - | sed 's/;/; /g'); the cluster and evidence" \
            "stay as the violation left them. Diagnose it (--rejudge $evidence re-checks the recorded cuts) and start a new run"
    fi
else
    [ -n "$release" ] || [ -n "$base_url" ] || { usage >&2; fail 'give --release or --base-url'; }
    [ -z "$release" ] || [ -z "$base_url" ] || fail 'give --release or --base-url, not both'
    [ -z "$release" ] || [[ $release =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail '--release takes a version like 0.2.8'
    if [ -n "$base_url" ]; then
        [[ $base_url == https://?* ]] || fail 'the base URL must be HTTPS'
        [[ $qualified_digest =~ ^[0-9a-f]{64}$ ]] || fail 'a staged candidate needs --qualified-digest'
    fi
    if [ -n "$evidence" ]; then
        [ ! -e "$evidence/run.json" ] || fail "$evidence already holds a run; use --resume or another directory"
    else
        evidence=$(mktemp -d /var/tmp/reliaburger-power-cut.XXXXXX)
    fi
fi
mkdir -p "$evidence/cuts" "$evidence/logs"
reason=$(quiet) || fail "not starting: $reason"
# A key from run.json, or nothing when it isn't there (a stored 0 prints 0,
# a boolean true or false).
run_get() {
    python3 -c '
import json, sys
value = json.load(open(sys.argv[1])).get(sys.argv[2])
print("" if value is None else json.dumps(value) if isinstance(value, bool) else value)' "$evidence/run.json" "$1"
}
run_set() {
    python3 - "$evidence/run.json" "$1" "$2" <<'PY'
import json, os, sys
path, key, value = sys.argv[1:]
data = json.load(open(path)) if os.path.exists(path) else {}
try:
    data[key] = json.loads(value)
except json.JSONDecodeError:
    data[key] = value
with open(path + ".tmp", "w") as file:
    json.dump(data, file, indent=2)
    file.write("\n")
os.replace(path + ".tmp", path)
PY
}

# --- the cluster -----------------------------------------------------------------

# The ports are fixed at install, and the cluster keeps them, so --resume
# needs no --port-offset. endurance.py's PORT_BASES says why they sit in
# 31000-32767: clear of the test suites' ports and every ephemeral range.
read -r api_port ingress_port registry_port < <(endurance ports --offset "$port_offset") \
    || fail "no ports for --port-offset $port_offset"

install_cluster() {
    home=$(mktemp -d /tmp/rbpc.XXXXXX)
    run_set home "$home"
    export RELIABURGER_HOME=$home RELIABURGER_NO_MODIFY_PATH=1
    local setup=(--laptop --nodes "$nodes" --api-port "$api_port" --ingress-port "$ingress_port" --registry-port "$registry_port")
    say "installing into $home"
    if [ -n "$base_url" ]; then
        curl -fsSL --proto '=https' "$base_url/candidate.json" -o "$evidence/candidate.json"
        local digest
        digest=$(shasum -a 256 "$evidence/candidate.json" | awk '{print $1}')
        [ "$digest" = "$qualified_digest" ] || fail "candidate.json has SHA-256 $digest, not $qualified_digest"
        curl -fsSL https://reliaburger.com/install.sh \
            | RELIABURGER_RELEASE_BASE_URL=$base_url sh -s -- "${setup[@]}" > "$evidence/logs/install.log" 2>&1 \
            || fail "the install failed; see $evidence/logs/install.log"
    else
        curl -fsSL https://reliaburger.com/install.sh \
            | RELIABURGER_VERSION=v$release sh -s -- "${setup[@]}" > "$evidence/logs/install.log" 2>&1 \
            || fail "the install failed; see $evidence/logs/install.log"
    fi
}

discover() {
    local adopted
    adopted=$(run_get home)
    case $adopted in
        /tmp/rbpc.*) home=$adopted ;;
        *) fail "refusing to use RELIABURGER_HOME=$adopted: this harness only adopts a home it made" ;;
    esac
    [ -f "$home/clusters/laptop/state.json" ] || fail "no quickstart cluster in $home"
    export RELIABURGER_HOME=$home RELIABURGER_NO_MODIFY_PATH=1 LIMA_HOME=$home/lima
    relish=$home/bin/relish
    limactl=$(find "$home/tools" -path '*/bin/limactl' -type f 2> /dev/null | head -n 1)
    [ -x "$relish" ] && [ -n "$limactl" ] || fail "no relish or limactl in $home"
    local name
    vm=(none)
    down=(0)
    while read -r name; do
        [ "$name" != reliaburger-test ] || fail 'refusing to cut the development VM'
        vm+=("$name")
        down+=(0)
    done < <(python3 -c 'import json,sys; [print(node["name"]) for node in json.load(open(sys.argv[1]))["nodes"]]' "$home/clusters/laptop/state.json")
    [ "${#vm[@]}" -eq $(( nodes + 1 )) ] || fail "$(( ${#vm[@]} - 1 )) nodes in $home, not $nodes"
}

rel() { with_timeout 330 "$relish" "$@"; }
# exec_read FILE APP COMMAND...: what COMMAND printed in APP, in FILE. `relish
# exec` says on standard error where it runs (#2682), which isn't the app's
# data, so that stays out of FILE; when the command fails, FILE ends with why.
exec_read() {
    local file=$1
    shift
    rel exec "$@" > "$file" 2> "$file.stderr" || cat "$file.stderr" >> "$file"
    rm -f "$file.stderr"
}
# gsh SCRIPT [NODE]: run SCRIPT on a node, the first unless told otherwise.
gsh() { with_timeout 120 "$limactl" shell --workdir / "${vm[${2:-1}]}" sudo bash -c "$1"; }
# Cut every node's power, as a last resort.
force_off() {
    local name
    for name in "${vm[@]:1}"; do with_timeout 120 "$limactl" stop --force "$name" || true; done
}
# record_history fault ... | record_history write: see power_cut/history.py. A history that
# can't be written must not end a run, and must not go unnoticed either.
record_history() {
    local command=$1
    shift
    python3 "$here/history.py" "$command" --evidence "$evidence" "$@" 2>> "$evidence/logs/history.err" \
        || say "the torture history has a problem; see $evidence/logs/history.err" >&2
}
# stop_cluster SECONDS LOG: an orderly stop, noted in the history. Its end is noted on resume.
stop_cluster() {
    local id result=0
    id=stop_cluster-$(now_ms)
    record_history fault --id "$id" --step start --kind stop_cluster
    with_timeout "$1" "$relish" local stop --yes > "$2" 2>&1 || result=$?
    if [ "$result" -eq 0 ]; then record_history fault --id "$id" --step active; else record_history fault --id "$id" --step active --failed; fi
    run_set stopped_by "$id"
    return "$result"
}

workloads=$here/workloads.toml

# Turn off the guest's automatic updates. A cut mid-dpkg can leave the guest
# broken, which isn't Reliaburger's to answer for, and in run 8
# unattended-upgrades upgraded libc and needrestart restarted Bun between
# two cuts. Masked, so nothing starts them again; needrestart only lists what
# it would restart, should anything run apt. Idempotent, so a resume runs it
# again on a cluster made before it existed.
hold_guest_updates() {
    local node
    for node in $(seq 1 "$nodes"); do hold_node_updates "$node" || return 1; done
}
hold_node_updates() {
    gsh 'for unit in apt-daily.timer apt-daily-upgrade.timer unattended-upgrades.service; do
             systemctl cat "$unit" > /dev/null 2>&1 || continue
             systemctl disable --now "$unit" && systemctl mask "$unit" || exit 1
         done
         systemctl stop apt-daily.service apt-daily-upgrade.service 2> /dev/null || true
         if [ -d /etc/needrestart ]; then
             mkdir -p /etc/needrestart/conf.d
             echo "\$nrconf{restart} = \"l\";" > /etc/needrestart/conf.d/90-reliaburger-power-cut.conf
         fi' "$1" >> "$evidence/logs/guest-updates.log" 2>&1
}

want='soak-writer=1,soak-redis=1,soak-redis-client=1'

apply_workloads() {
    if [ "$nodes" = 3 ]; then
        cat "$here/workloads.toml" "$here/workloads-three.toml" > "$evidence/workloads.toml"
        workloads=$evidence/workloads.toml
        python3 "$here/three_nodes.py" label --evidence "$evidence" || abort_run "couldn't label the nodes"
    fi
    rel apply -f "$workloads" > "$evidence/logs/apply.log" 2>&1 || fail "applying $workloads failed"
    take_baseline
    [ "$nodes" != 3 ] || python3 "$here/three_nodes.py" prepare --evidence "$evidence" \
        || abort_run "couldn't make the first change"
}

# Stop the run for something that isn't the cluster's to answer for: a cut
# the harness can't judge. The EXIT trap (cleanup) powers the VM off.
abort_run() {
    run_set aborted "$*"
    fail "$*"
}

# Wait for every workload to run and acknowledge something, then record how
# many starts each has made so far, so the next cut can tell its own. Before
# the first cut, and again after a resume (whose `relish local start` started
# them again).
take_baseline() {
    local deadline=$(( $(now) + 600 )) starts
    until rel --output json apps --instances > "$evidence/logs/instances.json" 2> /dev/null \
        && endurance instances "$evidence/logs/instances.json" --want "$want" > /dev/null; do
        [ "$(now)" -lt "$deadline" ] || abort_run 'the workloads were not all running after 600 s'
        sleep 10
    done
    deadline=$(( $(now) + 120 ))
    until read_acked writer > /dev/null && read_acked redis > /dev/null; do
        [ "$(now)" -lt "$deadline" ] || abort_run "no usable ACK and INCR after 120 s: $(acked_problems)"
        sleep 5
    done
    read_resumes writer "$evidence/logs/resumes-writer.txt"
    read_resumes redis "$evidence/logs/resumes-redis.txt"
    starts=$(starts_in "$evidence/logs/resumes-writer.txt")
    [ -n "$starts" ] || abort_run "couldn't read where the writer resumed (/data/resumes)"
    run_set writer_starts "$starts"
    starts=$(starts_in "$evidence/logs/resumes-redis.txt")
    [ -n "$starts" ] || abort_run "couldn't read where the Redis client resumed (soak:starts)"
    run_set redis_starts "$starts"
}

# Where the writer resumed (/data/resumes) or the Redis client found the
# counter (soak:starts) at each start, oldest first: read_resumes writer|redis FILE.
read_resumes() {
    if [ "$1" = writer ]; then
        exec_read "$2" soak-writer cat /data/resumes
    else
        exec_read "$2" soak-redis redis-cli LRANGE soak:starts 0 -1
    fi
}
# How many starts FILE records; nothing when it can't be read or records none.
starts_in() {
    endurance resumed "$1" --acked 0 \
        | python3 -c 'import json,sys; r = json.load(sys.stdin); print(r["starts"] if r["pass"] else "")' || true
}

# The highest ACK (writer) or INCR (redis) in the app's recent log. Fails,
# saying why on standard error, when the log can't be read, holds none, or is
# below the last value read (run.json's writer_acked or redis_acked).
acked_now() {
    local app=soak-writer previous
    [ "$1" = writer ] || app=soak-redis-client
    previous=$(run_get "$1_acked")
    rel logs "$app" --tail 50 > "$evidence/logs/acked-$1.txt" 2>&1 \
        || { echo "power-cut: couldn't read $app's log" >&2; return 1; }
    endurance acked "$1" "$evidence/logs/acked-$1.txt" ${previous:+--previous "$previous"}
}

# acked_now, three tries 5 s apart; prints the value and keeps it in run.json.
# On failure the last try's reason is in logs/acked-KIND.problem and on
# standard error.
read_acked() {
    local value attempt problem=$evidence/logs/acked-$1.problem
    for attempt in 1 2 3; do
        if value=$(acked_now "$1" 2> "$problem"); then
            rm -f "$problem"
            run_set "$1_acked" "$value"
            echo "$value"
            return 0
        fi
        [ "$attempt" -eq 3 ] || sleep 5
    done
    cat "$problem" >&2
    return 1
}

# Why the last read_acked calls failed: "writer: ...; redis: ...".
acked_problems() {
    local kind reasons=()
    for kind in writer redis; do
        [ ! -s "$evidence/logs/acked-$kind.problem" ] \
            || reasons+=("$kind: $(sed 's/^power-cut: //' "$evidence/logs/acked-$kind.problem" | paste -sd ' ' -)")
    done
    local IFS=';'
    echo "${reasons[*]:-no reason recorded}"
}

# --- power (sustained/power.sh) ---------------------------------------------------

# shellcheck source=sustained/power.sh
. "$repository/scripts/release/sustained/power.sh"
power_log_dir=$evidence/logs
power_before_off() { :; }
settle_streak=2
settle_interval=5
settle_probe() {
    settle_began=$(now_ms)
    rel --output json apps --instances > "$cut_dir/instances.json" 2> /dev/null \
        && endurance instances "$cut_dir/instances.json" --want "$want" > /dev/null
}
settle_between() { :; }
settle_succeeded() {
    settled_seconds=$(( $(now) - powered_on_at ))
    settled_ms=$(now_ms)
    cp "$cut_dir/instances.json" "$cut_dir/settled.json"
}
settle_timed_out() { settled_seconds=; }

# --- one cut ---------------------------------------------------------------------

# I6's bound on Bun answering after power-on (API_BOUND_SECONDS in endurance.py).
api_bound=120

# How long one `limactl start` may take, and the size above which a log
# keeps only its head and tail.
start_timeout=300
log_cap=$(( 50 * 1024 * 1024 ))

# Lima 2.2.1's host agent sometimes comes up with its vsock SSH forwarder's
# accept loop spinning ("accept: bad file descriptor", later "socket
# operation on non-socket"): SSH is refused, the port forwards never go in,
# and `limactl start` runs into its timeout while the guest and Bun are fine.
# Run 7 cut 108 lost it that way, about 1 boot in 1,500, and wrote 9 GB of
# logs in 5 minutes.
forwarder_spin='vsock forwarder accept error'

# start_vm LOG: one `limactl start`, appending to LOG and watching it. 0 when
# the VM started; 2 when the forwarder spun (seen in LOG, checked every 5 s,
# so within about 10 s) or the start timed out without READY; 1 for any
# other failure.
start_vm() {
    local log=$1 pid status=0 from
    # Only this start's output: a retry appends to the same log. The stderr
    # redirect goes first: bash opens the input in order, and the first
    # start's log doesn't exist yet (#2542).
    from=$(( $(wc -c 2> /dev/null < "$log" || echo 0) + 1 ))
    spun() { tail -c "+$from" "$log" 2> /dev/null | grep -q "$forwarder_spin"; }
    with_timeout "$start_timeout" "$limactl" start --tty=false "${vm[1]}" >> "$log" 2>&1 &
    pid=$!
    while kill -0 "$pid" 2> /dev/null; do
        if spun; then
            kill -TERM "$pid" 2> /dev/null || true
            wait "$pid" 2> /dev/null || true
            return 2
        fi
        sleep 5
    done
    wait "$pid" || status=$?
    [ "$status" -ne 0 ] || return 0
    [ "$status" -ne 124 ] || return 2
    ! spun || return 2
    return 1
}

# cap_log FILE BYTES: when FILE is over BYTES, keep its head and tail and say
# how much went from the middle. Rewritten in place, so a host agent still
# appending to it keeps writing to the same file.
cap_log() {
    local file=$1 max=$2 size keep
    [ -f "$file" ] || return 0
    size=$(wc -c < "$file" | tr -d ' ')
    [ "$size" -gt "$max" ] || return 0
    keep=$(( max / 2 - 100 ))
    {
        head -c "$keep" "$file"
        printf '\n... power-cut: cut %s bytes from the middle of this log ...\n' "$(( size - 2 * keep ))"
        tail -c "$keep" "$file"
    } > "$file.capped" && cat "$file.capped" > "$file"
    rm -f "$file.capped"
}

# The power-on log and Lima's host agent log, capped.
cap_power_logs() {
    cap_log "$1" "$log_cap"
    [ -z "${LIMA_HOME:-}" ] || cap_log "$LIMA_HOME/${vm[1]}/ha.stderr.log" "$log_cap"
}

# Power the VM back on with `limactl start` alone, then wait until Bun's API
# answers a read, at most api_bound seconds after power-on. Not `relish local
# start`: it also starts Bun's service, and it fails when Bun isn't ready
# within its own 45 s, which a retry would turn into a second, unrecorded cut
# mid-recovery. Two failures get one forced stop and one more start, each an
# environment event:
#   - Lima's known VZ refusal straight after a forced stop ("storage device
#     attachment is invalid"), when the VM never booted (start_retries);
#   - the spinning vsock forwarder, or a start that timed out (forwarder_retries).
#     The guest had booted then, so that stop is a second power cut,
#     recorded as an extra power-off; the invariants after it cover both.
# I6 times the start that booted: the second start resets powered_on_at, so
# the forced stop and the first start's wait don't count against Bun (#2542).
# Any other failure is left to I6 and I4 to judge.
power_back() {
    local log result=0
    log=$power_log_dir/power-on-1-$(now).log
    start_retries=0
    forwarder_retries=0
    first_on_ms=$(now_ms)
    on_asked_ms=$first_on_ms
    start_vm "$log" || result=$?
    if [ "$result" -eq 1 ] && grep -q 'storage device attachment is invalid' "$log"; then
        start_retries=1
    elif [ "$result" -eq 2 ]; then
        forwarder_retries=1
    fi
    if [ "$result" -ne 0 ] && [ $(( start_retries + forwarder_retries )) -gt 0 ]; then
        again_asked_ms=$(now_ms)
        with_timeout 120 "$limactl" stop --force "${vm[1]}" >> "$log" 2>&1 || true
        again_off_ms=$(now_ms)
        cap_power_logs "$log"
        result=0
        powered_on_at=$(now)
        on_asked_ms=$(now_ms)
        if [ "$start_retries" -eq 1 ]; then
            # The VM never booted the first time, so its power wasn't cut again.
            first_on_ms=$on_asked_ms again_asked_ms='' again_off_ms=''
        fi
        start_vm "$log" || result=$?
    fi
    cap_power_logs "$log"
    [ "$result" -eq 0 ] || return 1
    on_ms=$(now_ms)
    down[1]=0
    until with_timeout 15 "$relish" --output json apps --instances > /dev/null 2>&1; do
        [ "$(now)" -lt $(( powered_on_at + api_bound )) ] || return 1
        sleep 2
    done
}

# How long verify waits for each workload's start to reach its resume
# record. "Settled" means every instance runs, but the Redis client still
# has to reach Redis before it can push its start onto soak:starts; reading
# the list straight away found no new start (run 12 cut 4, run 10 cuts 13
# and 33).
start_wait=60

# await_start writer|redis FILE BEFORE: read the resume record into FILE
# until it holds more than BEFORE starts, for at most start_wait seconds.
await_start() {
    local deadline=$(( $(now) + start_wait )) count
    while true; do
        read_resumes "$1" "$2"
        count=$(starts_in "$2")
        [ -z "$3" ] || { [ -n "$count" ] && [ "$count" -gt "$3" ]; } && return 0
        [ "$(now)" -lt "$deadline" ] || return 1
        sleep 3
    done
}

# verify WRITER_ACKED REDIS_ACKED [WRITER_BEFORE REDIS_BEFORE WRITER_PREVIOUS REDIS_PREVIOUS]:
# the checks after a cut. The BEFOREs are the starts each record held just
# before the power-off, and the PREVIOUSes the ACK and INCR read before the
# previous cut: a start between the cuts is held to those.
verify() {
    local writer_acked=$1 redis_acked=$2 writer_before=${3:-} redis_before=${4:-} previous starts
    local writer_previous=${5:-} redis_previous=${6:-}
    exec_read "$cut_dir/seq.txt" soak-writer awk '$0 != NR && bad == "" { bad = NR ": " $0 } { if (count[$0]++ == 1) { dups++; if (first_dup == "") first_dup = $0 } if ($0 + 0 > max) max = $0 + 0 } END { if (bad != "") print "BAD " bad; missing = 0; for (i = 1; i <= max; i++) if (!(i in count)) { if (!missing) first_missing = i; missing++ } if (dups) print "DUP " dups " first " first_dup; if (missing) print "MISSING " missing " first " first_missing; print "MAX " max + 0; print "LAST " NR }' /data/seq
    starts=$(run_get writer_starts)
    await_start writer "$cut_dir/resumes-writer.txt" "${writer_before:-$starts}" || true
    endurance seq "$cut_dir/seq.txt" --acked "$writer_acked" --resumes "$cut_dir/resumes-writer.txt" \
        ${starts:+--starts "$starts"} ${writer_before:+--before-cut "$writer_before"} \
        ${writer_previous:+--previous-acked "$writer_previous"} > "$cut_dir/I1.json" || true
    starts=$(starts_in "$cut_dir/resumes-writer.txt")
    [ -z "$starts" ] || run_set writer_starts "$starts"
    exec_read "$cut_dir/counter.txt" soak-redis redis-cli GET soak:counter
    previous=$(run_get counter)
    starts=$(run_get redis_starts)
    await_start redis "$cut_dir/resumes-redis.txt" "${redis_before:-$starts}" || true
    endurance counter "$cut_dir/counter.txt" --acked "$redis_acked" ${previous:+--previous "$previous"} \
        --resumes "$cut_dir/resumes-redis.txt" ${starts:+--starts "$starts"} \
        ${redis_before:+--before-cut "$redis_before"} ${redis_previous:+--previous-acked "$redis_previous"} \
        > "$cut_dir/I2.json" || true
    starts=$(starts_in "$cut_dir/resumes-redis.txt")
    [ -z "$starts" ] || run_set redis_starts "$starts"
    python3 -c 'import json,sys; r=json.load(open(sys.argv[1])); print(r.get("counter", ""))' "$cut_dir/I2.json" > "$cut_dir/counter-value"
    [ -z "$(cat "$cut_dir/counter-value")" ] || run_set counter "$(cat "$cut_dir/counter-value")"
    gsh 'journalctl -b -u reliaburger.service --no-pager -o short-iso' > "$cut_dir/journal.txt" 2>&1 || true
    endurance journal "$cut_dir/journal.txt" > "$cut_dir/I4.json" || true
    rel --output json apps --instances > "$cut_dir/instances.json" 2> /dev/null || true
    endurance instances "$cut_dir/instances.json" --want "$want" > "$cut_dir/I7.json" || true
}

# three_cut N: power_cut/three_nodes.py makes the cut and records it.
three_cut() {
    local cut=$1 result=0
    # In the background, so that a SIGTERM to this script isn't held up until
    # the cut is over: cleanup stops it.
    python3 "$here/three_nodes.py" cut --evidence "$evidence" --cut "$cut" < /dev/null >> "$evidence/logs/three-nodes.log" 2>&1 &
    three_pid=$!
    wait "$three_pid" || result=$?
    three_pid=
    [ "$result" -ne 3 ] || abort_run "cut $cut wasn't made; see $evidence/logs/three-nodes.log"
    [ "$(cuts_done)" -eq "$cut" ] || abort_run "cut $cut ended with status $result and no line in cuts.jsonl; see $evidence/logs/three-nodes.log"
    say "cut $cut: $(tail -n 1 "$evidence/logs/three-nodes.log")"
    return "$result"
}

one_cut() {
    local cut=$1 hold off writer_acked redis_acked cut_at api_seconds result=0
    local writer_previous redis_previous writer_before redis_before environment=
    local peek_ms writer_peek redis_peek read_began read_ended off_asked off_done verify_began times
    # power_back and settle fill these in.
    first_on_ms='' again_asked_ms='' again_off_ms='' on_asked_ms='' on_ms='' settle_began='' settled_ms=''
    cut_dir=$evidence/cuts/$(printf '%05d' "$cut")
    mkdir -p "$cut_dir"
    hold=$(endurance hold --seed "$seed" --cut "$cut" --what work --min "$work_min" --max "$work_max")
    off=$(endurance hold --seed "$seed" --cut "$cut" --what off --min "$off_min" --max "$off_max")
    say "cut $cut: working for $hold s"
    sleep "$hold"
    # With no last ACK and INCR, I1 and I2 would hold whatever the cut did,
    # while the cut still counted towards the bound: don't make it.
    writer_previous=$(run_get writer_acked)
    redis_previous=$(run_get redis_acked)
    # A first look at both numbers: when they have moved by the real reading,
    # they were written after this, and the line says how long before the cut.
    peek_ms=$(now_ms)
    writer_peek=$(acked_now writer 2> /dev/null) || writer_peek=
    redis_peek=$(acked_now redis 2> /dev/null) || redis_peek=
    sleep 2
    read_began=$(now_ms)
    writer_acked=$(read_acked writer) && redis_acked=$(read_acked redis) \
        || abort_run "cut $cut wasn't made: no last ACK or INCR to hold it to ($(acked_problems))"
    read_ended=$(now_ms)
    # Each record's starts just before the power-off, read after the ACKs: a
    # start after this point is the cut's and must resume past them. When a
    # record can't be read, every start since the previous check is held to
    # this cut's ACK, as before.
    read_resumes writer "$cut_dir/resumes-writer-before.txt"
    read_resumes redis "$cut_dir/resumes-redis-before.txt"
    writer_before=$(starts_in "$cut_dir/resumes-writer-before.txt")
    redis_before=$(starts_in "$cut_dir/resumes-redis-before.txt")
    cut_at=$(now)
    run_set cuts_started "$cut"
    off_asked=$(now_ms)
    power_off 1
    off_done=$(now_ms)
    say "cut $cut: power off (acked: writer $writer_acked, redis $redis_acked); back in $off s"
    sleep "$off"
    powered_on_at=$(now)
    settled_seconds=
    forwarder_retries=0
    if power_back; then
        api_seconds=$(( $(now) - powered_on_at ))
        settle "cut-$cut" 300 || true
    else
        api_seconds=
        # Lima's host agent says why a forward failed: in run 6 a test binary
        # held the API port, so Bun "never came back".
        cp "$LIMA_HOME/${vm[1]}/ha.stderr.log" "$cut_dir/ha.stderr.log" 2> /dev/null || true
        ! grep -qi 'address already in use' "$cut_dir/ha.stderr.log" 2> /dev/null || environment='host port taken'
    fi
    verify_began=$(now_ms)
    verify "$writer_acked" "$redis_acked" "$writer_before" "$redis_before" "$writer_previous" "$redis_previous"
    times=$(printf '%s ' "peek_ms=$peek_ms" "writer_peek=$writer_peek" "redis_peek=$redis_peek" "read_began=$read_began" "read_ended=$read_ended" "asked_ms=$off_asked" "off_ms=$off_done" \
        "first_on_ms=$first_on_ms" "again_asked_ms=$again_asked_ms" "again_off_ms=$again_off_ms" \
        "on_asked_ms=$on_asked_ms" "on_ms=$on_ms" "settle_began=$settle_began" "settled_ms=$settled_ms" \
        "verify_began=$verify_began" "verify_ended=$(now_ms)")
    local detail
    detail=$(python3 -c '
import json, sys
def number(text):
    return int(text) if text.strip() else None
detail = {"topology": "1", "kind": "site", "cut_at": int(sys.argv[1]), "work_seconds": int(sys.argv[2]),
    "off_seconds": int(sys.argv[3]), "acked": {"writer": int(sys.argv[4]), "redis": int(sys.argv[5])},
    "recovery": {"api_seconds": number(sys.argv[6]), "settled_seconds": number(sys.argv[7]),
                 "start_retries": int(sys.argv[8]), "forwarder_retries": int(sys.argv[15])},
    "cycle_seconds": int(sys.argv[9]),
    "starts_before_cut": {"writer": number(sys.argv[10]), "redis": number(sys.argv[11])},
    "previous_acked": {"writer": number(sys.argv[12]), "redis": number(sys.argv[13])}}
# When each thing was asked for and done, for the history (history.py).
times = {name: int(ms) for name, ms in (word.split("=") for word in sys.argv[16].split()) if ms}
reading = {"began_ms": times["read_began"], "read_ms": times["read_ended"]}
detail["readings"] = {}
for kind, value in detail["acked"].items():
    moved = kind + "_peek" in times and value > times[kind + "_peek"]
    detail["readings"][kind] = dict(reading, value=value, after_ms=times["peek_ms"] if moved else None, still=not moved)
# How long before the cut the last known write was, at most; null when the
# app was writing nothing. An older one than a few seconds was probably on
# the disk whether it had been flushed or not.
detail["seconds_since"] = {kind: round((times["asked_ms"] - reading["after_ms"]) / 1000, 1) if reading["after_ms"] else None
                           for kind, reading in detail["readings"].items()}
detail["power"] = [dict({name: times[name] for name in ("asked_ms", "off_ms", "first_on_ms", "again_asked_ms",
                         "again_off_ms", "on_asked_ms", "on_ms") if name in times},
                        node=sys.argv[17], started="on_ms" in times)]
detail["homes"] = {kind: sys.argv[17] for kind in ("writer", "redis", "redis_client")}
detail["settled"] = {"began_ms": times["settle_began"], "ended_ms": times["settled_ms"]} if "settled_ms" in times else None
detail["verified"] = {"began_ms": times["verify_began"], "ended_ms": times["verify_ended"]}
environment = [sys.argv[14]] if sys.argv[14] else []
if int(sys.argv[15]):
    environment.append("lima vsock forwarder spun")
    detail["extra_power_offs"] = int(sys.argv[15])
if environment:
    detail["environment"] = environment
print(json.dumps(detail))' \
        "$cut_at" "$hold" "$off" "$writer_acked" "$redis_acked" "${api_seconds:-}" "${settled_seconds:-}" \
        "$start_retries" "$(( $(now) - cut_at + hold ))" "${writer_before:-}" "${redis_before:-}" \
        "${writer_previous:-}" "${redis_previous:-}" "$environment" "${forwarder_retries:-0}" \
        "$times" "${vm[1]}")
    endurance record --evidence "$evidence" --cut "$cut" --detail "$detail" > "$cut_dir/verdict.json" || result=$?
    say "cut $cut: Bun back in ${api_seconds:-never} s, settled in ${settled_seconds:-never} s; $(cat "$cut_dir/verdict.json")"
    return "$result"
}

# --- the run ---------------------------------------------------------------------

# A finished run tears the cluster down (unless --keep). A violation and a
# pause keep it as it is (stopping=keep-off). Any other exit once there is a
# cluster marks the run aborted and says where things are. Between cuts
# (every cut made has its line) it stops the cluster cleanly, so --resume can
# carry on: a forced stop there would be a cut nobody recorded. Mid-cut, or
# when the clean stop fails, it forces the VM off and the run can't resume.
cleanup() {
    local status=$?
    if [ -n "${three_pid:-}" ]; then
        kill "$three_pid" 2> /dev/null || true
        wait "$three_pid" 2> /dev/null || true
    fi
    [ "${stopping:-}" = keep-off ] && return "$status"
    if [ "${finished:-false}" = true ]; then
        if [ "$keep" = false ] && [ -n "${relish:-}" ]; then
            "$relish" local destroy --yes > "$evidence/logs/teardown.log" 2>&1 \
                && "$relish" uninstall --yes >> "$evidence/logs/teardown.log" 2>&1 \
                && rm -rf "$home" || say "teardown failed; see $evidence/logs/teardown.log"
        fi
        return "$status"
    fi
    [ -n "${home:-}" ] || return "$status"
    local between=false log=$evidence/logs/abort-stop.log
    [ ! -f "$evidence/run.json" ] || [ "$(run_get cuts_started)" != "$(cuts_done)" ] || between=true
    if [ "$between" = true ] && [ -n "${relish:-}" ]; then
        stop_cluster 300 "$log" || between=false
    elif [ "$between" = true ]; then
        between=false
    fi
    if [ "$between" = false ] && [ -n "${limactl:-}" ] && [ -n "${vm[1]:-}" ]; then
        force_off >> "$log" 2>&1
    fi
    if [ -f "$evidence/run.json" ]; then
        [ -n "$(run_get aborted)" ] || run_set aborted "the harness exited early with status $status"
        run_set aborted_between_cuts "$between"
        run_set ended "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        endurance summary --evidence "$evidence" > /dev/null 2>&1 || true
        record_history write
    fi
    if [ "$between" = true ]; then
        say "stopped between cuts (status $status) with the cluster stopped cleanly; cluster home: $home;" \
            "evidence: $evidence; carry on with --resume --evidence $evidence" >&2
    else
        say "stopped early (status $status) with the VM powered off; cluster home: $home; evidence: $evidence" >&2
    fi
    return "$status"
}
trap cleanup EXIT

# The lines in cuts.jsonl: the cuts recorded.
cuts_done() {
    if [ -f "$evidence/cuts.jsonl" ]; then grep -c . "$evidence/cuts.jsonl" || true; else echo 0; fi
}

if [ "$resume" = true ]; then
    if [ -n "$(run_get aborted)" ]; then
        [ "$(run_get aborted_between_cuts)" = true ] \
            || fail "this run was aborted mid-cut ($(run_get aborted)); start a new one"
    fi
    cuts_started=$(run_get cuts_started)
    [ "${cuts_started:-0}" = "$(cuts_done)" ] \
        || fail "cut $cuts_started was made but never recorded ($(cuts_done) in cuts.jsonl); start a new run"
    if [ -n "$(run_get aborted)" ]; then
        say "carrying on after an abort between cuts: $(run_get aborted)"
        run_set aborted ''
        run_set aborted_between_cuts false
    fi
    seed=$(run_get seed)
    duration_seconds=$(run_get duration_seconds)
    work_min=$(run_get work_min); work_max=$(run_get work_max)
    off_min=$(run_get off_min); off_max=$(run_get off_max)
    nodes=$(run_get nodes)
    nodes=${nodes:-1}
    discover
    paused_since=$(run_get paused_at)
    if [ -n "$paused_since" ]; then
        run_set paused_seconds $(( $(run_get paused_seconds || echo 0) + $(now) - paused_since ))
        run_set paused_at ''
    fi
    say "resuming in $evidence"
    stopped_by=$(run_get stopped_by)
    [ -z "$stopped_by" ] || record_history fault --id "$stopped_by" --step clear
    with_timeout 600 "$relish" local start > "$evidence/logs/resume-start.log" 2>&1 \
        || abort_run "relish local start failed on resume"
    [ -z "$stopped_by" ] || record_history fault --id "$stopped_by" --step end
    run_set stopped_by ''
    hold_guest_updates || abort_run "couldn't turn off the guest's automatic updates; see $evidence/logs/guest-updates.log"
    take_baseline
    [ "$nodes" != 3 ] || python3 "$here/three_nodes.py" prepare --evidence "$evidence" \
        || abort_run "couldn't make a change on resume"
    [ -n "$(run_get cutting_since_ms)" ] || run_set cutting_since_ms "$(now_ms)"
else
    seed=${seed:-$(python3 -c 'import random; print(random.randrange(2**31))')}
    duration_seconds=$(seconds "$duration")
    run_set seed "$seed"
    run_set tier "$tier"
    run_set duration_seconds "$duration_seconds"
    run_set work_min "$work_min"; run_set work_max "$work_max"
    run_set off_min "$off_min"; run_set off_max "$off_max"
    run_set release "${release:-$base_url}"
    run_set started "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    run_set paused_seconds 0
    run_set cuts_started 0
    run_set port_offset "$port_offset"
    run_set nodes "$nodes"
    run_set host "$(sw_vers -productName 2> /dev/null || uname -s) $(sw_vers -productVersion 2> /dev/null || uname -r), $(sysctl -n machdep.cpu.brand_string 2> /dev/null || uname -m)"
    install_cluster
    discover
    run_set node_names "$(python3 -c 'import json,sys; print(json.dumps(sys.argv[1:]))' "${vm[@]:1}")"
    run_set hypervisor "lima $("$limactl" --version | awk '{print $NF}') $("$limactl" list --format '{{.VMType}}' "${vm[1]}")"
    run_set relish "$("$relish" --version)"
    run_set bun "$(gsh '/usr/local/bin/bun --version 2>/dev/null || bun --version 2>/dev/null' | tail -n 1)"
    hold_guest_updates || abort_run "couldn't turn off the guest's automatic updates; see $evidence/logs/guest-updates.log"
    say "applying the workloads"
    apply_workloads
    run_set cutting_since_ms "$(now_ms)"
fi
say "evidence: $evidence; seed $seed; $(( duration_seconds / 60 )) minutes of cuts"

elapsed() { python3 -c '
import json, sys
total = 0
try:
    for line in open(sys.argv[1]):
        if line.strip():
            total += json.loads(line).get("cycle_seconds", 0)
except FileNotFoundError:
    pass
print(total)' "$evidence/cuts.jsonl"; }

while [ "$(elapsed)" -lt "$duration_seconds" ]; do
    if ! reason=$(quiet); then
        say "pausing: $reason; resume with --resume --evidence $evidence"
        stop_cluster 300 "$evidence/logs/pause-stop.log" || true
        run_set paused_at "$(now)"
        record_history write
        stopping=keep-off
        exit 75
    fi
    cut=$(( $(cuts_done) + 1 ))
    made=true
    if [ "$nodes" = 3 ]; then three_cut "$cut" || made=false; else one_cut "$cut" || made=false; fi
    if [ "$made" = false ]; then
        say "cut $cut violated an invariant; cutting the power and keeping everything for diagnosis"
        force_off > /dev/null 2>&1
        stopping=keep-off
        run_set ended "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        endurance summary --evidence "$evidence" || true
        record_history write
        fail "violation at cut $cut; evidence in $evidence, cluster in $home (powered off)"
    fi
    record_history write
done
run_set ended "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
finished=true
result=0
endurance summary --evidence "$evidence" || result=$?
record_history write
say "summary: $evidence/summary.json"
exit "$result"
