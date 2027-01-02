#!/usr/bin/env bash
# The Markdown record quotes values in backticks inside single-quoted formats,
# and guest commands are single-quoted on purpose, to expand in the guest.
# shellcheck disable=SC2016
#
# The failover-recovery profile (#2114, the 0.4.2 plan's gate row
# "`failover-recovery` profile"): a standby-protected app's failover, broken
# on purpose at each step, on a three-node quickstart cluster. Bun crashes at
# each failover phase on the leader's side and on the standby's, a leader
# change mid-failover, the zombie home (alive and cut off, so its writer
# lease must stop it), the home coming back mid-failover, and spike F1's m3:
# a grant that lands after the failover, the instant the home is back in
# touch. failover_recovery.py lists the scenarios and says what each proves;
# it judges what this script records.
#
# It builds its own cluster in a RELIABURGER_HOME of its own, with Lima, on
# macOS (the quickstart's VZ VMs) or on Linux (QEMU, with /dev/kvm):
#   1. `relish setup --quickstart --nodes 3` (with --development-binaries, or
#      the candidate's with --base-url, or whatever setup arguments follow
#      `--`);
#   2. nodes 1 and 3 get their volumes on Btrfs (a 4 GiB loop file) and the
#      label failover-recovery=yes, one Bun restart each: a standby needs
#      Btrfs, and the quickstart's guests keep volumes on ext4;
#   3. it applies `failover-ledger`: a ledger line a second on a managed
#      volume (node_loss.py's ledger), on a labelled node, with a standby on
#      the other and `max_loss = "3m"`, the shortest an app may state, and
#      waits until the standby is current; two of the scenarios whose fault
#      makes a new leader during the wait run with "10m"
#      (failover_recovery.py's WIDE_MAX_LOSS says why), and a third,
#      leader-lost-waiting, shows what "3m" does then;
#   4. runs each scenario (--only picks some) from wherever the last one
#      left the app, so the home and the standby swap as it goes. Each waits
#      for a current standby, reads the ledger's last line and every node's
#      boot id, breaks the cluster its way, waits until the app serves again
#      and the old home is the standby again, reads every copy of the volume
#      on the old home (the ones it kept aside, `*.move-tombstone-*`, and its
#      live copy if it has one) and the serving copy's ledger, and writes one
#      JSON line to scenarios.jsonl;
#   5. judges every line with failover_recovery.py and writes the record: a
#      row per scenario, what it proves, what it saw, and the platform it ran
#      on (the gate records one per platform).
#
# Every fault is real: `kill -9` of Bun's main process (KillMode=process
# keeps its workloads, and systemd restarts it, as after a crash), `limactl
# stop --force` for a power cut, an nftables table on the home that drops
# everything to and from its two peers for a partition, SIGSTOP for a hung
# Bun, and a netem delay on the home's renewals for the late grant. The
# chaos suite (`relish test --chaos`) can't do any of these: it works
# through Bun's API under the server's policy, and its node-kill leaves Bun
# running.
#
# With `--rounds N` it runs the chosen scenarios N times on one cluster, each
# round in another order and each scenario after a random pause of up to a
# minute, so that faults land at every age of the standby's copy (#3416, the
# 1.0 torture report's promise 4). `--seed` repeats the order and the pauses.
# Stop such a run with SIGTERM to this script: it finishes the scenario it's
# in (up to about 15 minutes), writes the record and deletes the cluster. It
# also stops after three failures in a row, which are more likely one broken
# cluster than three findings. As without rounds, a run with any failure keeps
# its three VMs running for a look, and says how to delete them.
#
# Every run writes EVIDENCE/history.jsonl, in the torture history's format
# (docs/design/torture-history.md). It has no say in the result.
#
# Usage:
#   qualify-failover-recovery.sh --record FILE [--base-url URL [--qualified-digest SHA]]
#                                [--relish PATH] [--development-binaries DIR]
#                                [--evidence DIR] [--only NAME[:COUNT][,NAME[:COUNT]...]]
#                                [--rounds N] [--seed S] [--keep]
#                                [-- SETUP-ARGUMENT...]
#
#   --base-url URL              a candidate: fetch candidate.json (checked against
#                               --qualified-digest) and its relish for this host,
#                               and have setup install the nodes from it
#   --relish PATH               the relish to run (default: relish on PATH)
#   --development-binaries DIR  Linux bun and relish for the nodes, as
#                               `relish setup --development-binaries` takes them
#   --record FILE               the Markdown record (never overwritten)
#   --evidence DIR              transcripts (default: a new directory under TMPDIR)
#   --only NAMES                run only these scenarios, in the catalogue's order;
#                               NAME:COUNT runs one COUNT times
#   --rounds N                  the chosen scenarios N times, shuffled (default 1, in order)
#   --seed S                    a whole number for the shuffle and the pauses (default random)
#   --keep                      keep the cluster at the end
#
# Every scenario checks that the app's ledger continues the one it had before
# the fault, so an app that came back on a new, empty volume fails.
# leader-lost-waiting runs three times, or once in each of several rounds:
# what it caught was a race (#3454).
#
# About 75 minutes for all fourteen, sixteen runs. Exits 0 when every scenario passed, 1 when
# one failed and 2 on a usage error.
set -euo pipefail

usage() {
    echo "usage: $0 --record FILE [--base-url URL [--qualified-digest SHA]] [--relish PATH] [--development-binaries DIR] [--evidence DIR] [--only NAME[:COUNT][,NAME[:COUNT]...]] [--rounds N] [--seed S] [--keep] [-- SETUP-ARGUMENT...]" >&2
    exit 2
}
refuse() {
    echo "refusing: $*" >&2
    exit 2
}

here=$(cd "$(dirname "$0")" && pwd)
helper() { python3 "$here/failover_recovery.py" "$@"; }
relish=relish
base_url=
qualified_digest=
record=
evidence=
binaries=
only=
rounds=1
seed=$RANDOM
keep=no
setup_args=()
while [[ $# -gt 0 ]]; do
    case $1 in
        --relish) [[ $# -ge 2 ]] || usage; relish=$2; shift 2 ;;
        --base-url) [[ $# -ge 2 ]] || usage; base_url=${2%/}; shift 2 ;;
        --qualified-digest) [[ $# -ge 2 ]] || usage; qualified_digest=$2; shift 2 ;;
        --record) [[ $# -ge 2 ]] || usage; record=$2; shift 2 ;;
        --evidence) [[ $# -ge 2 ]] || usage; evidence=$2; shift 2 ;;
        --development-binaries) [[ $# -ge 2 ]] || usage; binaries=$2; shift 2 ;;
        --only) [[ $# -ge 2 ]] || usage; only=$2; shift 2 ;;
        --rounds) [[ $# -ge 2 ]] || usage; rounds=$2; shift 2 ;;
        --seed) [[ $# -ge 2 ]] || usage; seed=$2; shift 2 ;;
        --keep) keep=yes; shift ;;
        --) shift; setup_args=("$@"); break ;;
        -h | --help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
        *) usage ;;
    esac
done
[[ -n $record ]] || usage
[[ $rounds =~ ^[1-9][0-9]?$ ]] || refuse "--rounds takes a number from 1 to 99"
[[ $seed =~ ^[0-9]+$ ]] || refuse "--seed takes a whole number"
# The scenarios to run, in the catalogue's order, each as often as ONLY says
# (once without a count), or as the catalogue says when ONLY is empty.
choose_scenarios() { # ONLY
    local catalogue entry name count times wanted=()
    catalogue=$(helper scenarios)
    scenarios=()
    IFS=, read -r -a wanted <<<"$1"
    for entry in ${wanted[@]+"${wanted[@]}"}; do
        grep -qx -- "${entry%%:*}" <<<"$catalogue" ||
            refuse "unknown scenario ${entry%%:*}; the profile has: ${catalogue//$'\n'/ }"
        [[ $entry != *:* || ${entry#*:} =~ ^[1-9][0-9]?$ ]] || refuse "$entry: the count is a number from 1 to 99"
    done
    while read -r name; do
        times=0
        if [[ -z $1 ]]; then
            # In rounds, the rounds are the repeats.
            if [[ ${rounds:-1} -gt 1 ]]; then times=1; else times=$(helper times "$name"); fi
        fi
        for entry in ${wanted[@]+"${wanted[@]}"}; do
            [[ ${entry%%:*} == "$name" ]] || continue
            times=1
            [[ $entry != *:* ]] || times=${entry#*:}
        done
        for ((count = 0; count < times; count++)); do scenarios+=("$name"); done
    done <<<"$catalogue"
}
scenarios=()
choose_scenarios "$only"
# ROUNDS times the chosen scenarios, each round in an order of its own.
if [[ $rounds -gt 1 ]]; then
    shuffled=$(helper rounds "$rounds" "$seed" "${scenarios[@]}")
    scenarios=()
    while read -r name; do scenarios+=("$name"); done <<<"$shuffled"
fi
[[ ! -e $record ]] || refuse "$record already exists; records are never overwritten"
[[ -d $(dirname "$record") ]] || refuse "no directory $(dirname "$record") for the record"
case $(uname -s) in
    Darwin) platform="macOS $(sw_vers -productVersion) on $(uname -m), quickstart VMs under Lima (VZ)" ;;
    Linux)
        [[ -r /dev/kvm && -w /dev/kvm ]] || refuse "the quickstart on Linux needs /dev/kvm"
        platform="Linux $(uname -r) on $(uname -m), quickstart VMs under Lima (QEMU)"
        ;;
    *) refuse "the profile runs quickstart VMs under Lima, on macOS or Linux" ;;
esac
[[ -z $base_url || $base_url == https://* ]] || refuse "the base URL must be HTTPS"
[[ -z $base_url || -z $binaries ]] || refuse "--base-url or --development-binaries, not both"
[[ -z $qualified_digest || $qualified_digest =~ ^[0-9a-f]{64}$ ]] ||
    refuse "--qualified-digest must be a SHA-256 in lowercase hex"
[[ -z $binaries || (-x $binaries/bun && -x $binaries/relish) ]] || refuse "--development-binaries needs bun and relish in $binaries"
python3 "$here/require_python.py"

[[ -n $evidence ]] || evidence=$(mktemp -d "${TMPDIR:-/tmp}/reliaburger-failover-recovery.XXXXXX")
mkdir -p "$evidence"
evidence=$(cd "$evidence" && pwd)
# The cluster's home holds the master key and the administrator token: never
# under the evidence directory. Short, because Lima's sockets live under it
# and macOS caps a socket's path at 104 bytes; on Linux in /var/tmp, since
# /tmp is often a small tmpfs and the VMs' disks live here too.
if [[ $(uname -s) == Darwin ]]; then
    private=$(mktemp -d /tmp/rbfr.XXXXXX)
else
    private=$(mktemp -d /var/tmp/rbfr.XXXXXX)
fi
chmod 700 "$private"
home=$private/home
candidate_digest=
if [[ -n $base_url ]]; then
    curl -fsSL --retry 3 -o "$evidence/candidate.json" "$base_url/candidate.json" ||
        refuse "no candidate.json at $base_url"
    candidate_digest=$(shasum -a 256 "$evidence/candidate.json" | awk '{print $1}')
    [[ -z $qualified_digest || $candidate_digest == "$qualified_digest" ]] ||
        refuse "candidate.json has SHA-256 $candidate_digest, not the qualified $qualified_digest"
    case $(uname -s)/$(uname -m) in
        Darwin/arm64) asset='relish-macos-aarch64' ;;
        Linux/aarch64) asset='relish-linux-aarch64' ;;
        Linux/x86_64) asset='relish-linux-x86_64' ;;
        *) refuse "no candidate relish for $(uname -s)/$(uname -m)" ;;
    esac
    curl -fsSL --retry 3 -o "$private/relish" "$base_url/$asset" || refuse "no $asset at $base_url"
    chmod 755 "$private/relish"
    python3 "$here/process_runtime.py" verify "$evidence/candidate.json" "$asset" "$private/relish" ||
        refuse "the downloaded $asset isn't the candidate's"
    relish=$private/relish
    setup_args=(--release-mirror "$base_url" ${setup_args[@]+"${setup_args[@]}"})
fi
relish=$(command -v "$relish") || refuse "no relish to run"
started=$(date -u +%Y-%m-%dT%H:%M:%SZ)
app=$(python3 -c 'import sys; sys.path.insert(0, sys.argv[1]); import failover_recovery; print(failover_recovery.APP)' "$here")
label=failover-recovery
# The torture history (#3416): notes only, with no say in the result.
history_tool=$here/torture_history.py
history_log=$evidence/history.jsonl
# shellcheck source=scripts/release/sustained/history.sh
. "$here/sustained/history.sh"
# shellcheck source=scripts/release/failover_history.sh
. "$here/failover_history.sh"
mount_point=/var/lib/reliaburger-btrfs
volumes=$mount_point/volumes

say() { printf '%s %s\n' "$(date -u +%H:%M:%S)" "$*"; }
now() { date +%s; }
rows=()
failures=0
row() { # NAME PASS|FAIL|INFO DETAIL
    local detail=${3//|//}
    rows+=("| $1 | $2 | ${detail//$'\n'/ } |")
    say "$2: $1: $3"
    if [[ $2 == FAIL ]]; then failures=$((failures + 1)); fi
}
with_timeout() {
    perl -e '
        my $seconds = shift;
        my $pid = fork() // die "fork: $!\n";
        if ($pid == 0) { setpgrp(0, 0); exec(@ARGV) or die "exec: $!\n"; }
        sub stop { kill("KILL", -$pid); waitpid($pid, 0); exit($_[0]); }
        $SIG{ALRM} = sub { stop(124) };
        $SIG{TERM} = sub { stop(143) };
        alarm($seconds);
        waitpid($pid, 0);
        exit($? >> 8);' "$@"
}
wait_until() { # SECONDS COMMAND...
    local deadline=$(($(now) + $1))
    shift
    until "$@" >/dev/null 2>&1; do
        [[ $(now) -lt $deadline ]] || return 1
        sleep 2
    done
}

# --- the cluster's tools -------------------------------------------------------
export RELIABURGER_HOME=$home RELIABURGER_NO_MODIFY_PATH=1
limactl=
vm=(none)      # Lima names, 1-based; the node names too
address=(none) # addresses on the shared network
down=(0 0 0 0) # 1 while a node is powered off
api_port=
ca=
gsh() { local index=$1; shift; with_timeout 180 "$limactl" shell --workdir / "${vm[index]}" sudo bash -c "$*"; }
gsh_in() { local index=$1; shift; with_timeout 300 "$limactl" shell --workdir / "${vm[index]}" sudo bash -s -- "$@"; }
gput() { # INDEX SOURCE DESTINATION MODE
    "$limactl" copy "$2" "${vm[$1]}:/tmp/rb-file" >/dev/null &&
        gsh "$1" "install -D -m $4 -o root -g root /tmp/rb-file $3 && rm -f /tmp/rb-file"
}
index_of() { # NODE-NAME: its index
    local index
    for index in 1 2 3; do [[ ${vm[index]} != "$1" ]] || { echo "$index"; return 0; }; done
    return 1
}
healthy() { # INDEX: its API answers
    curl -fsS --max-time 3 --cacert "$ca" --connect-to "${vm[$1]}:9117:127.0.0.1:$((api_port + $1 - 1))" \
        "https://${vm[$1]}:9117/v1/health" >/dev/null 2>&1
}
api_node() { # a node whose API answers, for relish
    local index
    for index in 1 2 3; do
        [[ ${down[index]} == 0 && ${avoid:-0} != "$index" ]] || continue
        if healthy "$index"; then echo "$index"; return 0; fi
    done
    for index in 1 2 3; do [[ ${down[index]} == 1 ]] || { echo "$index"; return 0; }; done
    echo 1
}
rel() {
    local index
    index=$(api_node)
    RELIABURGER_TOKEN=$(cat "$private/token") with_timeout 330 "$relish" \
        --endpoint "https://127.0.0.1:$((api_port + index - 1))" --ca-cert "$ca" "$@"
}
api_get() { # INDEX PATH
    curl -fsS --max-time 20 --cacert "$ca" -H @"$private/auth-header" \
        --connect-to "${vm[$1]}:9117:127.0.0.1:$((api_port + $1 - 1))" "https://${vm[$1]}:9117$2"
}
leader() { # the leader's name, or nothing
    rel --output json nodes >"$evidence/.nodes.json" 2>/dev/null && helper leader "$evidence/.nodes.json"
}
serving() { # [EXCLUDE-NAME...]: the nodes the cluster says serve the app
    rel --output json apps --instances >"$evidence/.instances.json" 2>/dev/null || return 1
    helper serving "$evidence/.instances.json" "$@"
}
standby_json() { # the app's standby evidence, one JSON line (null when none answers)
    local index
    for index in 1 2 3; do
        [[ ${down[index]} == 0 && ${avoid:-0} != "$index" ]] || continue
        if api_get "$index" /v1/diagnostics/apps >"$evidence/.diagnostics.json" 2>/dev/null; then
            helper standby "$evidence/.diagnostics.json"
            return 0
        fi
    done
    echo null
}
standby_field() { # FIELD: the standby evidence's FIELD
    python3 -c 'import json, sys; s = json.loads(sys.argv[1]) or {}; print(s.get(sys.argv[2]) or "")' "$(standby_json)" "$1"
}
failover_since() { # SINCE_MS: the app's first failover record since, as JSON (null when none)
    if rel --output json move status >"$evidence/.moves.json" 2>/dev/null; then
        helper failover "$evidence/.moves.json" "$1"
    else
        echo null
    fi
}
failovers_since() { # SINCE_MS: how many
    rel --output json move status >"$evidence/.moves.json" 2>/dev/null || { echo 0; return 0; }
    helper failovers "$evidence/.moves.json" "$1"
}
council_of() { # INDEX: that node's own view of the council, in .council-INDEX.json
    curl -fsS --max-time 2 --cacert "$ca" -H @"$private/auth-header" \
        --connect-to "${vm[$1]}:9117:127.0.0.1:$((api_port + $1 - 1))" \
        "https://${vm[$1]}:9117/v1/cluster/council" >"$evidence/.council-$1.json" 2>/dev/null
}
term_now() { # the newest term any reachable node knows
    local index term newest=0
    for index in 1 2 3; do
        [[ ${down[index]} == 0 ]] && council_of "$index" || continue
        term=$(helper term "$evidence/.council-$index.json")
        [[ $term -le $newest ]] || newest=$term
    done
    echo "$newest"
}
# Time the takeover after the leader NODE was lost at AT, in the background,
# so what the scenario does next isn't held up: one line in .takeovers once a
# node leads a later term than TERM. AT is before the loss, so the time is
# never shorter than the real one.
leader_lost() { # NODE AT TERM
    (
        deadline=$(($(now) + 90))
        after=null
        while [[ $(now) -lt $deadline ]]; do
            for index in 1 2 3; do
                [[ ${down[index]} == 0 ]] || continue
                if council_of "$index" && helper leads-after "$evidence/.council-$index.json" "$3"; then
                    after=$(python3 -c 'import sys, time; print(round(time.time() - float(sys.argv[1]), 1))' "$2")
                    break 2
                fi
            done
            sleep 0.3
        done
        printf '{"node": "%s", "at": %s, "after": %s}\n' "$1" "${2%.*}" "$after" >>"$evidence/.takeovers"
    ) &
    s_watchers+=("$!")
}
# `wait PID`, but to the end: a signal that this script traps cuts a wait short.
wait_out() {
    local result
    while true; do
        result=0
        wait "$1" || result=$?
        [[ $result -gt 128 ]] && kill -0 "$1" 2>/dev/null || return "$result"
    done
}
exact_now() { python3 -c 'import time; print(round(time.time(), 1))'; }
json_field() { python3 -c 'import json, sys; d = json.loads(sys.argv[1]) or {}; print(d.get(sys.argv[2]) or "")' "$@"; }
boot_of() { gsh "$1" 'cat /proc/sys/kernel/random/boot_id' 2>/dev/null; }
# Each of these notes its fault in the history, and answers as the command did.
bun_kill() {
    local result=0 noted
    noted=$(history_fault_start control_kill "$1")
    gsh "$1" 'kill -9 "$(systemctl show -p MainPID --value reliaburger.service)"' || result=$?
    history_fault_active "$noted" "$result"
    return "$result"
}
bun_signal() { # INDEX STOP|CONT
    local result=0
    if [[ $2 == STOP ]]; then fh_begin control_pause "$1"; else fh_clear control_pause "$1"; fi
    gsh "$1" "kill -$2 \"\$(systemctl show -p MainPID --value reliaburger.service)\"" || result=$?
    if [[ $2 == STOP ]]; then fh_active control_pause "$1" "$result"; else fh_end control_pause "$1" "$result"; fi
    return "$result"
}
power_off() {
    down[$1]=1
    fh_begin power_off "$1"
    with_timeout 120 "$limactl" stop --force "${vm[$1]}" >>"$evidence/power.log" 2>&1 || true
    fh_active power_off "$1" 0
}
power_on() {
    local result=0
    fh_clear power_off "$1"
    with_timeout 600 "$relish" local start "$1" >>"$evidence/power.log" 2>&1 || result=$?
    down[$1]=0
    fh_end power_off "$1" "$result"
    return "$result"
}
partition_table=failover_recovery_cut
partition() { # INDEX on|off: drop everything between node INDEX and its two peers
    local result=0
    if [[ $2 == on ]]; then fh_begin network_split "$1" "cuts=$(fh_cuts "$1")"; else fh_clear network_split "$1"; fi
    cut_off "$@" || result=$?
    if [[ $2 == on ]]; then fh_active network_split "$1" "$result"; else fh_end network_split "$1" "$result"; fi
    return "$result"
}
cut_off() { # the same, without the notes
    local index=$1 peer rules=
    if [[ $2 == on ]]; then
        for peer in 1 2 3; do
            [[ $peer != "$index" ]] || continue
            rules+="nft add rule inet $partition_table in ip saddr ${address[peer]} drop && "
            rules+="nft add rule inet $partition_table out ip daddr ${address[peer]} drop && "
        done
        gsh "$index" "nft add table inet $partition_table && nft add chain inet $partition_table in '{ type filter hook input priority -10; }' && nft add chain inet $partition_table out '{ type filter hook output priority -10; }' && ${rules}true"
    else
        gsh "$index" "nft delete table inet $partition_table 2>/dev/null; ! nft list table inet $partition_table >/dev/null 2>&1"
    fi
}
# The ledger's summary of every copy of the app's volume on a node: `@@ PATH`
# then node_loss.py's LEDGER_SUMMARY, the newest line's time and the node's
# clock (`TAIL T NOW`). The awk program travels inside the script: `limactl
# shell` joins its arguments into one command line.
copies_on() { # INDEX
    {
        printf 'root=%q\n' "$volumes/default/$app"
        printf "program=\$(cat <<'LEDGER_AWK'\n%s\nLEDGER_AWK\n)\n" "$(python3 "$here/node_loss.py" summary-awk)"
        cat <<'GUEST'
[ -d "$root" ] || exit 0
find "$root" -maxdepth 3 -name ledger 2> /dev/null | sort | while read -r file; do
    echo "@@ $file"
    awk "$program" "$file"
    echo "TAIL $(awk 'NF == 4 && length($4) == 10 { t = $4 } END { print t + 0 }' "$file") $(date +%s)"
done
GUEST
    } | gsh_in "$1"
}
# The copies on INDEX as JSON ({path: summary}), and the live one (no
# `.move-` in its path) as a summary on its own.
copies_json() { copies_on "$1" 2>/dev/null | helper copies; }
live_summary() { # INDEX
    copies_on "$1" 2>/dev/null | python3 -c '
import sys
path, keep = None, []
for line in sys.stdin:
    if line.startswith("@@ "):
        path = line[3:].strip()
        continue
    if path and ".move-" not in path and not line.startswith("TAIL"):
        keep.append(line)
sys.stdout.write("".join(keep))'
}
# The labelled nodes whose live copy took a write in the last few seconds,
# by their own clocks: what really serves, whatever the reports say.
writing_nodes() {
    local index found=()
    for index in 1 3; do
        [[ ${down[index]} == 0 ]] || continue
        if copies_on "$index" 2>/dev/null | python3 -c '
import sys
path = None
for line in sys.stdin:
    if line.startswith("@@ "):
        path = line[3:].strip()
    elif line.startswith("TAIL ") and path and ".move-" not in path:
        _, tail, clock = line.split()
        if int(tail) and int(clock) - int(tail) <= 5:
            raise SystemExit(0)
raise SystemExit(1)'; then
            found+=("${vm[index]}")
        fi
    done
    echo "${found[*]-}"
}
ledger_tail() { # INDEX: `SEQ T` of the live copy's last whole line
    gsh "$1" "awk 'NF == 4 && length(\$4) == 10 { seq = \$1; t = \$4 } END { print seq, t }' $volumes/default/$app/*/ledger 2>/dev/null | tail -n 1"
}

# Every VM in the run's own LIMA_HOME is the run's, set up or not.
cleanup() {
    local name names=()
    [[ -n $limactl ]] || limactl=$(ls "$home"/tools/lima-*/bin/limactl 2>/dev/null | head -1)
    if [[ -n $limactl && -d $home/lima ]]; then
        while read -r name; do
            [[ -z $name ]] || names+=("$name")
        done < <(LIMA_HOME=$home/lima "$limactl" list --format '{{.Name}}' 2>/dev/null)
    fi
    # No partition, delay or frozen Bun outlives the run, kept or not.
    for name in ${names[@]+"${names[@]}"}; do
        LIMA_HOME=$home/lima "$limactl" shell --workdir / "$name" sudo bash -c "nft delete table inet $partition_table 2>/dev/null; for dev in \$(ls /sys/class/net); do tc qdisc del dev \$dev root 2>/dev/null; done; kill -CONT \"\$(systemctl show -p MainPID --value reliaburger.service)\" 2>/dev/null" >/dev/null 2>&1 || true
    done
    if [[ $keep == yes || $failures -gt 0 ]]; then
        echo "kept for a look: RELIABURGER_HOME=$home LIMA_HOME=$home/lima; delete with:" >&2
        echo "  LIMA_HOME=$home/lima $limactl delete --force ${names[*]-}; rm -rf $private" >&2
        return
    fi
    for name in ${names[@]+"${names[@]}"}; do
        LIMA_HOME=$home/lima "$limactl" delete --force "$name" >/dev/null 2>&1 || true
    done
    rm -rf "$private"
}
trap cleanup EXIT

finish() {
    local verdict=PASS
    fh_close
    [[ $failures -eq 0 ]] || verdict=FAIL
    {
        echo "# Failover-recovery profile ($verdict)"
        echo
        printf 'Started %s, finished %s. Verdict: **%s** (%d failed).\n\n' "$started" \
            "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$verdict" "$failures"
        printf -- '- Platform: %s\n' "$platform"
        printf -- '- relish: `%s` (%s)\n' "$relish" "$("$relish" --version 2>/dev/null | head -1)"
        [[ -z $base_url ]] || printf -- '- Candidate: `%s/candidate.json`, SHA-256 `%s`\n' "$base_url" "$candidate_digest"
        printf -- '- Node binaries: %s\n' "${binaries:-the release that relish installs}"
        printf -- '- Setup arguments: `%s`\n' "${setup_args[*]:-none}"
        printf -- '- Scenarios: %s\n' "${scenarios[*]}"
        if [[ $rounds -gt 1 ]]; then
            printf -- '- Rounds: %s, seed %s\n' "$rounds" "$seed"
            printf -- '- %s\n' "$(helper totals "$evidence/scenarios.jsonl" 2>/dev/null || echo 'No scenario ended.')"
        fi
        printf -- '- Evidence: `%s` (`scenarios.jsonl` holds what each scenario saw)\n\n' "$evidence"
        echo "| Check | Result | Detail |"
        echo "|---|---|---|"
        printf '%s\n' ${rows[@]+"${rows[@]}"}
        echo
        echo "## What each scenario proves"
        echo
        printf '%s\n' "${scenarios[@]}" | awk '!seen[$0]++' | while read -r name; do
            printf -- '- **%s**: %s\n' "$name" "$(helper proves "$name")"
        done
    } >"$record"
    say "record: $record"
    [[ $failures -eq 0 ]] || exit 1
    exit 0
}
die() {
    row "$1" FAIL "$2"
    finish
}

# --- 1. the cluster ------------------------------------------------------------
say "building the cluster"
api_port=$(python3 -I -c '
import random, socket
def free(port):
    with socket.socket() as probe:
        try:
            probe.bind(("127.0.0.1", port))
        except OSError:
            return False
    return True
while True:
    base = random.randrange(21000, 29000)
    if all(free(port) and free(port + 10000) for port in range(base, base + 3)):
        print(base)
        break')
ports=$(python3 -I -c '
import random, socket
def free(port):
    with socket.socket() as probe:
        try:
            probe.bind(("127.0.0.1", port))
        except OSError:
            return False
    return True
chosen = []
while len(chosen) < 2:
    port = random.randrange(12000, 21000)
    if port not in chosen and free(port):
        chosen.append(port)
print(*chosen)')
read -r ingress_port registry_port <<<"$ports"
began=$(now)
setup=(setup --quickstart --nodes 3 --api-port "$api_port" --ingress-port "$ingress_port" --registry-port "$registry_port")
[[ -z $binaries ]] || setup+=(--development-binaries "$binaries")
if ! with_timeout 1800 "$relish" "${setup[@]}" ${setup_args[@]+"${setup_args[@]}"} >"$evidence/setup.txt" 2>&1; then
    die "cluster" "relish setup --quickstart failed: $(tail -3 "$evidence/setup.txt" | tr '\n' ' ')"
fi
state=$home/clusters/laptop/state.json
limactl=$(ls "$home"/tools/lima-*/bin/limactl 2>/dev/null | head -1)
[[ -x $limactl ]] || die "cluster" "no limactl under $home/tools"
export LIMA_HOME=$home/lima
while read -r index name ip; do
    vm[index]=$name
    address[index]=$ip
done < <(python3 -c '
import json, sys
for index, node in enumerate(json.load(open(sys.argv[1]))["nodes"], 1):
    print(index, node["name"], node.get("address") or "-")' "$state")
[[ ${#vm[@]} -eq 4 ]] || die "cluster" "expected three nodes in $state"
ca=$home/clusters/laptop/security/identity/root-ca.crt
(umask 077
python3 -c 'import json, sys; print(json.load(open(sys.argv[1]))["token"])' "$home/context.json" >"$private/token"
printf 'Authorization: Bearer %s\n' "$(cat "$private/token")" >"$private/auth-header")
fh_open
row "cluster" PASS "${vm[1]}, ${vm[2]}, ${vm[3]} at ${address[1]}, ${address[2]}, ${address[3]}, in $(($(now) - began)) s"

# Nodes 1 and 3: volumes on Btrfs and the label, one Bun restart each (node
# 2 keeps ext4 and no label: it's the bystander, and often the leader).
configure() { # INDEX
    local index=$1
    gsh_in "$index" <<GUEST >>"$evidence/btrfs-$index.txt" 2>&1 || return 1
set -eu
image=/var/lib/reliaburger-btrfs.img
# After the root is writable, or a reboot brings the loop device up
# read-only; an older entry for the mount is replaced (node-loss.sh does the
# same for the soak).
fstab=/etc/fstab; entry="\$image $mount_point btrfs loop,x-systemd.after=systemd-remount-fs.service,x-systemd.before=reliaburger.service,x-systemd.required-by=reliaburger.service 0 0"; kept=\$(grep -v " $mount_point btrfs " "\$fstab" || true); printf '%s\n%s\n' "\$kept" "\$entry" > "\$fstab.new" && mv "\$fstab.new" "\$fstab" # fstab-entry
systemctl daemon-reload
if [ "\$(stat -f -c %T $mount_point 2>/dev/null)" != btrfs ]; then
    [ -f "\$image" ] || { truncate -s 4G "\$image"; mkfs.btrfs -q "\$image"; }
    mkdir -p $mount_point
    mount $mount_point
fi
mkdir -p $volumes
stat -f -c %T $volumes
GUEST
    gsh "$index" 'cat /etc/reliaburger/node.toml' >"$private/node-$index.toml"
    python3 "$here/sustained_check.py" toml-set "$private/node-$index.toml" \
        "storage.volumes=\"$volumes\"" "node.labels.$label=\"yes\"" >/dev/null
    cp "$private/node-$index.toml" "$evidence/node-$index.toml"
    gput "$index" "$private/node-$index.toml" /etc/reliaburger/node.toml 0600 &&
        gsh "$index" 'systemctl restart reliaburger.service' && sleep 5 && wait_until 180 healthy "$index"
}
for index in 3 1; do
    configure "$index" || die "Btrfs volumes" "${vm[index]} didn't come back with its volumes on Btrfs"
done
row "Btrfs volumes" PASS "${vm[1]} and ${vm[3]} keep volumes on Btrfs at $volumes, labelled $label=yes"

# --- 2. the app ----------------------------------------------------------------
# node_loss.py's ledger, on a managed volume, with a standby: the soak's
# soak-standby under the profile's own name and label.
bash -c '. "$1/sustained/node-loss.sh"; node_loss_standby_manifest' _ "$here" |
    sed -e "s/soak-standby=yes/$label=yes/" -e "s/soak-standby/$app/g" >"$evidence/app.toml"
grep -q "^\[app.$app.standby\]" "$evidence/app.toml" || die "app" "the manifest has no [standby]"
applied=$(fh_deploy "$(python3 -c 'import sys; sys.path.insert(0, sys.argv[1]); import failover_recovery; print(failover_recovery.MAX_LOSS)' "$here")" ready)
rel apply --wait --timeout 300s -f "$evidence/app.toml" >"$evidence/apply.txt" 2>&1 ||
    die "app" "relish apply failed: $(tail -3 "$evidence/apply.txt" | tr '\n' ' ')"
history_answer "$applied" 0
standby_current() { [[ $(standby_field state) == current ]]; }
wait_until 600 standby_current || die "app" "the standby never held a current copy: $(standby_json)"
row "app" PASS "$app serves on $(serving | tr ' ' ',') with a current standby on $(standby_field node)"

# Give the app the window its scenario needs. Changing max_loss restarts
# nothing: only how often it's copied, and what the leader accepts.
app_window=$(python3 -c 'import sys; sys.path.insert(0, sys.argv[1]); import failover_recovery; print(failover_recovery.MAX_LOSS)' "$here")
window_is() { [[ $(standby_field max_loss_secs) == $((${1%m} * 60)) ]]; }
set_window() { # LOSS, in minutes, as "3m"
    [[ $1 != "$app_window" ]] || return 0
    sed -e "s/^max_loss = .*/max_loss = \"$1\"/" "$evidence/app.toml" >"$evidence/app-$1.toml"
    local applied result=0
    applied=$(fh_deploy "$1" accepted)
    rel apply -f "$evidence/app-$1.toml" >>"$evidence/apply.txt" 2>&1 || result=$?
    history_answer "$applied" "$result"
    [[ $result -eq 0 ]] || return 1
    wait_until 60 window_is "$1" || return 1
    app_window=$1
    say "  max_loss is now $1"
}

# --- 3. the scenarios ----------------------------------------------------------
# What a scenario fills in; begin_scenario resets it, record_scenario writes it.
begin_scenario() {
    local index
    s_name=$1
    # The name of this run's files: the scenario's, with a number from the
    # second run of it on.
    s_run=$1
    [[ ${2:-1} -eq 1 ]] || s_run=$1-$2
    s_error=
    s_t=$(now)
    s_since_ms=$(( (s_t - 5) * 1000 ))
    s_fault_kind=
    s_fault_node=
    s_fault_at=null
    s_phase=null
    s_in_flight=null
    s_resumed_at=null
    s_cut_at=null
    s_serving_after=null
    s_rejoined_after=null
    s_move=null
    s_boots='{}'
    s_pre='{}'
    s_ledger_before=
    s_withheld=null
    s_watchers=()
    : >"$evidence/.takeovers"
    s_home='' s_standby='' s_bystander='' s_leader=''
    avoid=0
    say "scenario $s_run"
    if ! set_window "$(helper window "$s_name")"; then
        s_error="couldn't give $app the window $(helper window "$s_name"): $(tail -n 1 "$evidence/apply.txt")"
        return 1
    fi
    if ! wait_until 600 standby_current; then
        s_error="no current standby to start from: $(standby_json)"
        return 1
    fi
    # What really writes, not what the reports say.
    s_home=$(writing_nodes)
    [[ $s_home != *" "* ]] || { s_error="two nodes write the ledger before the fault: $s_home"; return 1; }
    s_standby=$(standby_field node)
    if [[ -z $s_home || -z $s_standby || $s_home == "$s_standby" ]]; then
        s_error="the app serves on '$s_home' with its standby on '$s_standby'"
        return 1
    fi
    for index in 1 2 3; do
        [[ ${vm[index]} == "$s_home" || ${vm[index]} == "$s_standby" ]] || s_bystander=${vm[index]}
    done
    s_leader=$(leader || true)
    for index in 1 2 3; do
        s_boots=$(python3 -c 'import json, sys; b = json.loads(sys.argv[1]); b[sys.argv[2]] = sys.argv[3]; print(json.dumps(b))' \
            "$s_boots" "${vm[index]}" "$(boot_of "$index")")
    done
    read_pre
    fh_standby
    fh_clocks
    say "  home $s_home, standby $s_standby, bystander $s_bystander, leader ${s_leader:-unknown}"
}
read_pre() { # the home's ledger before the fault: its summary, and its last line
    local tail home_index
    home_index=$(index_of "$s_home")
    s_ledger_before=$(live_summary "$home_index" || true)
    tail=$(ledger_tail "$home_index" || true)
    s_pre=$(python3 -c 'import json, sys; p = sys.argv[1].split(); print(json.dumps({"seq": int(p[0]), "t": int(p[1])} if len(p) == 2 else {}))' "$tail")
}
fault() { # KIND NODE-NAME: note the fault, now
    s_fault_kind=$1
    s_fault_node=$2
    s_fault_at=$(now)
    say "  fault: $1 on $2"
}
# Wait until the app serves on a node other than EXCLUDE (default: the
# home), up to SECONDS; sets s_serving_after from s_cut_at.
wait_serving_elsewhere() { # SECONDS [EXCLUDE]
    local deadline=$(($(now) + $1)) exclude=${2:-$s_home} found
    while [[ $(now) -lt $deadline ]]; do
        found=$(serving "$exclude" 2>/dev/null || true)
        if [[ -n $found ]]; then
            s_serving_after=$(($(now) - s_cut_at))
            return 0
        fi
        sleep 3
    done
    return 1
}
# Poll the failover record as fast as relish answers, until one exists, up
# to SECONDS; prints it.
wait_failover_record() { # SECONDS
    local deadline=$(($(now) + $1)) move
    while [[ $(now) -lt $deadline ]]; do
        move=$(failover_since "$s_since_ms")
        if [[ $move != null ]]; then
            echo "$move"
            return 0
        fi
    done
    return 1
}
# Until the old home is the standby with a current copy, up to SECONDS from
# FROM (when it was back); sets s_rejoined_after.
wait_rejoined() { # SECONDS FROM
    local deadline=$(($(now) + $1)) evidence_json
    while [[ $(now) -lt $deadline ]]; do
        evidence_json=$(standby_json)
        if python3 -c 'import json, sys; s = json.loads(sys.argv[1]) or {}; raise SystemExit(0 if s.get("node") == sys.argv[2] and s.get("state") == "current" else 1)' \
            "$evidence_json" "$s_home"; then
            s_rejoined_after=$(($(now) - $2))
            return 0
        fi
        sleep 5
    done
    return 1
}
# The rest of every failover scenario once the app serves elsewhere: bring
# the old home back if it's off (or let RESTORE do it), wait for the rejoin.
finish_failover() { # [RESTORE-COMMAND...]
    local home_index back_from
    home_index=$(index_of "$s_home")
    s_move=$(failover_since "$s_since_ms")
    if [[ $# -gt 0 ]]; then
        "$@" || true
    elif [[ ${down[home_index]} == 1 ]]; then
        power_on "$home_index" || s_error="relish local start $home_index failed"
    fi
    back_from=$(now)
    s_boots=$(python3 -c 'import json, sys; b = json.loads(sys.argv[1]); b[sys.argv[2] + "+"] = sys.argv[3]; print(json.dumps(b))' \
        "$s_boots" "$s_home" "$(boot_of "$home_index")")
    wait_rejoined 480 "$back_from" || say "  $s_home isn't the standby 480 s after it came back"
}
# What each node's Bun said about failovers, the council and its recovery, and
# the scheduler's and gossip's own lines, during the scenario, so that a slow
# takeover (#3440) or a wrong placement (#3454) can be explained afterwards. Bun
# logs no line for an election, so each node's own view of the council at the
# end (its role, the term and the leader) goes with them; "takeovers" in
# scenarios.jsonl times the change.
save_failover_log() {
    local index lines log="$evidence/$s_run-failover.log"
    : >"$log"
    for index in 1 2 3; do
        if [[ ${down[index]} == 1 ]]; then
            echo "${vm[index]}: off, its log wasn't read" >>"$log"
        elif lines=$(gsh "$index" "journalctl -u reliaburger.service --no-pager -q -o short-iso-precise \
            --since @$((s_t - 5)) | grep -E '\]: (failover|council|council reconciler|recovery|raft|cluster|scheduler|orchestrator|mustard): ' \
            || true" 2>/dev/null); then
            [[ -z $lines ]] || sed "s/^/${vm[index]}: /" <<<"$lines" >>"$log"
        else
            echo "${vm[index]}: its log couldn't be read" >>"$log"
        fi
        if [[ ${down[index]} == 0 ]] && council_of "$index"; then
            printf '%s: council now: %s\n' "${vm[index]}" "$(tr -d '\n' <"$evidence/.council-$index.json")" >>"$log"
        fi
    done
}
record_scenario() {
    local home_index standby_index ledger_text copies standby_copies serving_end failovers new_home
    home_index=$(index_of "$s_home" 2>/dev/null || echo 0)
    standby_index=$(index_of "$s_standby" 2>/dev/null || echo 0)
    avoid=0
    local watcher
    for watcher in ${s_watchers[@]+"${s_watchers[@]}"}; do wait_out "$watcher" || true; done
    # Let the app settle on one node before reading what serves.
    sleep 10
    local settled_ms
    settled_ms=$(fh_now)
    serving_end=$(writing_nodes)
    new_home=${serving_end%% *}
    ledger_text=
    [[ -z $new_home ]] || ledger_text=$(live_summary "$(index_of "$new_home")")
    copies='{}'
    [[ $home_index == 0 || ${down[home_index]} == 1 ]] || copies=$(copies_json "$home_index")
    [[ -n $copies ]] || copies='{}'
    # The other labelled node's copies too: every ledger a writer could have
    # touched, for the check that no two writers' runs overlap.
    standby_copies='{}'
    [[ $standby_index == 0 || ${down[standby_index]} == 1 ]] || standby_copies=$(copies_json "$standby_index")
    [[ -n $standby_copies ]] || standby_copies='{}'
    save_failover_log
    failovers=$(failovers_since "$s_since_ms")
    [[ $s_move != null ]] || s_move=$(failover_since "$s_since_ms")
    S_NAME=$s_name S_T=$s_t S_HOME=$s_home S_STANDBY=$s_standby S_BYSTANDER=$s_bystander S_LEADER=$s_leader \
        S_CUT_AT=$s_cut_at S_PRE=$s_pre S_LEDGER_BEFORE=$s_ledger_before S_KIND=$s_fault_kind S_NODE=$s_fault_node S_AT=$s_fault_at S_PHASE=$s_phase \
        S_IN_FLIGHT=$s_in_flight S_RESUMED_AT=$s_resumed_at S_SERVING_AFTER=$s_serving_after \
        S_REJOINED_AFTER=$s_rejoined_after S_SERVING_END=$serving_end S_BOOTS=$s_boots S_MOVE=$s_move \
        S_FAILOVERS=$failovers S_LEDGER=$ledger_text S_COPIES=$copies S_STANDBY_COPIES=$standby_copies S_ERROR=$s_error \
        S_TAKEOVERS=$(cat "$evidence/.takeovers") S_WITHHELD=$s_withheld \
        python3 - "$evidence/scenarios.jsonl" <<'PY'
import json, os, sys
e = os.environ
def j(name, default=None):
    try:
        return json.loads(e.get(name, ""))
    except ValueError:
        return default
record = dict(scenario=e["S_NAME"], t=int(e["S_T"]), home=e["S_HOME"], standby=e["S_STANDBY"],
              bystander=e["S_BYSTANDER"], leader=e["S_LEADER"], cut_at=j("S_CUT_AT"), pre=j("S_PRE", {}),
              fault=dict(kind=e["S_KIND"], node=e["S_NODE"], at=j("S_AT"), phase=j("S_PHASE"),
                         in_flight=j("S_IN_FLIGHT"), resumed_at=j("S_RESUMED_AT")),
              serving_after=j("S_SERVING_AFTER"), rejoined_after=j("S_REJOINED_AFTER"),
              serving_end=e["S_SERVING_END"].split(), boots=j("S_BOOTS", {}), move=j("S_MOVE"),
              failovers=int(e["S_FAILOVERS"] or 0), ledger=e["S_LEDGER"], copies=j("S_COPIES", {}),
              ledger_before=e["S_LEDGER_BEFORE"],
              standby_copies=j("S_STANDBY_COPIES", {}), withheld=j("S_WITHHELD"),
              takeovers=[json.loads(line) for line in e["S_TAKEOVERS"].splitlines()])
if e["S_ERROR"]:
    record["error"] = e["S_ERROR"]
with open(sys.argv[1], "a") as handle:
    handle.write(json.dumps(record, sort_keys=True) + "\n")
PY
    fh_scenario "$settled_ms"
    fh_standby
    fh_clocks
    local verdict
    verdict=$(tail -n 1 "$evidence/scenarios.jsonl" >"$evidence/.last.jsonl"; helper judge "$evidence/.last.jsonl" || true)
    python3 -c '
import json, sys
v = json.loads(sys.argv[1])
print(v["verdict"]); print(v["detail"] or v["notes"] or "every check held")' "$verdict" >"$evidence/.verdict"
    row "$s_run" "$(sed -n 1p "$evidence/.verdict")" "$(summarise_scenario) $(sed -n 2p "$evidence/.verdict")"
}
summarise_scenario() {
    local phase=
    [[ $s_phase == null ]] || phase=" (phase ${s_phase//\"/})"
    printf '%s on %s%s; served again after %s s, old home the standby again after %s s.' \
        "${s_fault_kind:-no fault}" "${s_fault_node:-nothing}" "$phase" "${s_serving_after//null/-}" "${s_rejoined_after//null/-}"
}

# Each scenario, named as failover_recovery.py names it (test_failover_recovery.py
# checks the two lists match).
lose_home() { # power the home off and note the cut
    local index term at led
    index=$(index_of "$s_home")
    term=$(term_now)
    led=$(leader || true)
    at=$(exact_now)
    fault power-off "$s_home"
    power_off "$index"
    s_cut_at=$(now)
    [[ $led != "$s_home" ]] || leader_lost "$s_home" "$at" "$term"
}
crash_leader() { # NAME: kill -9 the leader's Bun and time the next takeover
    local term at
    term=$(term_now)
    at=$(exact_now)
    fault bun-kill "$1"
    bun_kill "$(index_of "$1")" || s_error="couldn't kill the leader's Bun"
    leader_lost "$1" "$at" "$term"
}
another_leads() { # NAME: someone else leads now
    local current
    current=$(leader || true)
    [[ -n $current && $current != "$1" ]]
}
# Stop whoever else leads until the home does: an election among three is
# luck, and no command hands the lead over. Each one stays down until another
# node leads, because a leader whose Bun is only killed is back within seconds
# and goes on leading in the same term.
make_home_lead() {
    local current index try
    for try in $(seq 1 15); do
        wait_until 60 leader || return 1
        current=$(leader || true)
        if [[ $current == "$s_home" ]]; then
            say "  $s_home leads after $((try - 1)) elections"
            return 0
        fi
        [[ -n $current ]] || continue
        index=$(index_of "$current")
        fh_begin control_stop "$index"
        gsh "$index" 'systemctl stop reliaburger.service' || return 1
        fh_active control_stop "$index" 0
        down[index]=1
        wait_until 120 another_leads "$current" || true
        fh_clear control_stop "$index"
        gsh "$index" 'systemctl start reliaburger.service' || return 1
        fh_end control_stop "$index" 0
        down[index]=0
        # All three back before the next election, or there's no quorum.
        sleep 15
    done
    return 1
}
# Left by the last copy long enough that the sum can't fit once the wait is
# added, and not about to be replaced.
copy_has_aged() {
    local age
    age=$(standby_field copy_age_secs)
    [[ -n $age && $age -ge 30 && $age -le 75 ]]
}
# What `relish wtf` tells an operator while the home is off, every 10 s, one
# JSON line each in $s_run-wtf.jsonl ("after": seconds since the power went).
# Its first advice must be the failover, or to wait for the leader's.
watch_wtf() {
    local report
    while true; do
        report=$(rel --output json wtf 2>/dev/null || true)
        python3 -c '
import json, sys
after, text = int(sys.argv[1]), sys.stdin.read()
try:
    report = json.loads(text)
except ValueError:
    report = None
print(json.dumps({"after": after, "wtf": report}, sort_keys=True))' \
            "$(($(now) - s_cut_at))" <<<"$report" >>"$evidence/$s_run-wtf.jsonl"
        sleep 10
    done
}
# wait_serving_elsewhere with watch_wtf beside it, stopped before the home is
# powered on again.
wait_serving_elsewhere_watching() { # SECONDS
    local watcher status=0
    watch_wtf &
    watcher=$!
    wait_serving_elsewhere "$1" || status=$?
    kill "$watcher" 2>/dev/null || true
    wait "$watcher" 2>/dev/null || true
    return "$status"
}
scenario_power_off() {
    lose_home
    wait_serving_elsewhere_watching 360 || { s_error="$app wasn't serving elsewhere 360 s after the power-off"; }
    finish_failover
}
scenario_home_leads() {
    make_home_lead || { s_error="$s_home never led"; return; }
    # The Buns crashed on the way are back, and the standby copies again.
    sleep 30
    wait_until 300 standby_current || { s_error="no current standby once $s_home led: $(standby_json)"; return; }
    s_leader=$(leader || true)
    read_pre
    lose_home
    wait_serving_elsewhere_watching 360 || s_error="$app wasn't serving elsewhere 360 s after the power-off"
    finish_failover
}
scenario_standby_crash_waiting() {
    lose_home
    sleep 60
    fault bun-kill "$s_standby"
    bun_kill "$(index_of "$s_standby")" || s_error="couldn't kill the standby's Bun"
    wait_serving_elsewhere 360 || s_error="$app wasn't serving elsewhere 360 s after the power-off"
    finish_failover
}
scenario_standby_crash_activating() {
    local move
    lose_home
    move=$(wait_failover_record 300) || { s_error="no failover record 300 s after the power-off"; finish_failover; return; }
    fault bun-kill "$s_standby"
    bun_kill "$(index_of "$s_standby")" || s_error="couldn't kill the standby's Bun"
    s_phase=$(python3 -c 'import json, sys; print(json.dumps(json.loads(sys.argv[1]).get("phase")))' "$move")
    wait_serving_elsewhere 360 || s_error="$app wasn't serving elsewhere 360 s after the power-off"
    finish_failover
}
scenario_leader_crash_waiting() {
    local current
    lose_home
    sleep 100
    current=$(leader || true)
    [[ -n $current ]] || { s_error="no leader 100 s after the power-off"; finish_failover; return; }
    crash_leader "$current"
    wait_serving_elsewhere 480 || s_error="$app wasn't serving elsewhere 480 s after the power-off"
    finish_failover
}
scenario_leader_lost_waiting() {
    local current home_index deadline
    home_index=$(index_of "$s_home")
    wait_until 180 copy_has_aged || { s_error="the copy never aged as it should: $(standby_json)"; return; }
    lose_home
    sleep 100
    current=$(leader || true)
    [[ -n $current ]] || { s_error="no leader 100 s after the power-off"; power_on "$home_index" || true; return; }
    crash_leader "$current"
    # Past when the new leader would have failed over: its takeover, the two
    # minutes it waits, and the lease and its margin again to spare.
    deadline=$(($(now) + 220))
    while [[ $(now) -lt $deadline && $(failover_since "$s_since_ms") == null ]]; do sleep 5; done
    rel --output json wtf >"$evidence/$s_run-wtf.json" 2>/dev/null || true
    rel inspect "$app" >"$evidence/$s_run-inspect.txt" 2>/dev/null || true
    s_withheld=$(python3 -c '
import json, sys
print(json.dumps(dict(watched_until=int(sys.argv[1]), wtf=json.loads(sys.argv[2]),
                      inspect="".join(line for line in open(sys.argv[3]) if "Failover:" in line))))' \
        "$(now)" "$(helper withheld "$evidence/$s_run-wtf.json")" "$evidence/$s_run-inspect.txt")
    power_on "$home_index" || s_error="relish local start $home_index failed"
    wait_serving_elsewhere 300 none || s_error="$app wasn't serving 300 s after its home came back"
    s_boots=$(python3 -c 'import json, sys; b = json.loads(sys.argv[1]); b[sys.argv[2] + "+"] = sys.argv[3]; print(json.dumps(b))' \
        "$s_boots" "$s_home" "$(boot_of "$home_index")")
}
scenario_leader_crash_committing() {
    local move current
    lose_home
    current=$(leader || true)
    move=$(wait_failover_record 300) || { s_error="no failover record 300 s after the power-off"; finish_failover; return; }
    # The leader that wrote it; if it changed since, whoever leads now.
    current=$(leader || echo "$current")
    crash_leader "$current"
    s_phase=$(python3 -c 'import json, sys; print(json.dumps(json.loads(sys.argv[1]).get("phase")))' "$move")
    wait_serving_elsewhere 360 || s_error="$app wasn't serving elsewhere 360 s after the power-off"
    finish_failover
}
scenario_new_home_crash_serving() {
    lose_home
    wait_serving_elsewhere 360 || { s_error="$app wasn't serving elsewhere 360 s after the power-off"; finish_failover; return; }
    # Serving and healthy: the record completes once the app is healthy there.
    record_completed() { [[ $(json_field "$(failover_since "$s_since_ms")" phase) == completed ]]; }
    wait_until 120 record_completed || true
    s_phase=$(python3 -c 'import json, sys; print(json.dumps((json.loads(sys.argv[1]) or {}).get("phase")))' "$(failover_since "$s_since_ms")")
    fault bun-kill "$s_standby"
    bun_kill "$(index_of "$s_standby")" || s_error="couldn't kill the new home's Bun"
    sleep 5
    wait_until 120 healthy "$(index_of "$s_standby")" || s_error="the new home's Bun didn't come back"
    finish_failover
}
scenario_old_home_crash_rejoining() {
    local home_index
    home_index=$(index_of "$s_home")
    lose_home
    wait_serving_elsewhere 360 || { s_error="$app wasn't serving elsewhere 360 s after the power-off"; finish_failover; return; }
    # Back on, and its Bun killed the moment it has set its old copy aside
    # (it heard of the failover), before the standby's first copy lands: the
    # standby record names it, seeding, until then. `relish local start`
    # waits for the API, and by then a Linux host's VM has often finished
    # the copy too, so the VM starts with `limactl start` and the guest is
    # watched for the copy kept aside.
    old_home_back_and_crash() {
        local booting deadline move_id
        move_id=$(json_field "$s_move" id)
        fh_clear power_off "$home_index"
        "$limactl" start "${vm[home_index]}" >>"$evidence/power.log" 2>&1 &
        booting=$!
        deadline=$(($(now) + 300))
        until gsh "$home_index" "ls -d $volumes/default/$app/*.move-tombstone-m$move_id-* >/dev/null 2>&1" 2>/dev/null; do
            if [[ $(now) -ge $deadline ]]; then
                wait_out "$booting" || true
                down[home_index]=0
                return 1
            fi
            sleep 0.5
        done
        s_phase=$(python3 -c 'import json, sys; s = json.loads(sys.argv[1]) or {}; print(json.dumps(s.get("state") if s.get("node") == sys.argv[2] else None))' \
            "$(standby_json)" "$s_home")
        fault bun-kill "$s_home"
        bun_kill "$home_index"
        wait_out "$booting" || true
        down[home_index]=0
        fh_end power_off "$home_index" 0
        wait_until 120 healthy "$home_index"
    }
    finish_failover old_home_back_and_crash
}
scenario_home_returns_waiting() {
    local home_index
    home_index=$(index_of "$s_home")
    lose_home
    sleep 30
    fault power-on "$s_home"
    power_on "$home_index" || s_error="relish local start $home_index failed"
    # Nothing fails over: the app serves on the home again.
    wait_serving_elsewhere 300 none || s_error="$app wasn't serving 300 s after its home came back"
    s_boots=$(python3 -c 'import json, sys; b = json.loads(sys.argv[1]); b[sys.argv[2] + "+"] = sys.argv[3]; print(json.dumps(b))' \
        "$s_boots" "$s_home" "$(boot_of "$home_index")")
    # Past the point the leader would have failed over, with room to spare.
    sleep $((s_cut_at + 200 - $(now) > 0 ? s_cut_at + 200 - $(now) : 0))
}
scenario_home_returns_committing() {
    local move home_index powering
    home_index=$(index_of "$s_home")
    lose_home
    move=$(wait_failover_record 300) || { s_error="no failover record 300 s after the power-off"; finish_failover; return; }
    fault power-on "$s_home"
    s_phase=$(python3 -c 'import json, sys; print(json.dumps(json.loads(sys.argv[1]).get("phase")))' "$move")
    # Power on now, and meanwhile watch the app come up on the standby.
    fh_clear power_off "$home_index"
    with_timeout 600 "$relish" local start "$home_index" >>"$evidence/power.log" 2>&1 &
    powering=$!
    wait_serving_elsewhere 360 || s_error="$app wasn't serving elsewhere 360 s after the power-off"
    if wait_out "$powering"; then fh_end power_off "$home_index" 0; else s_error="relish local start $home_index failed"; fi
    down[home_index]=0
    finish_failover true
}
scenario_zombie_partitioned() {
    local home_index
    home_index=$(index_of "$s_home")
    fault partition "$s_home"
    # Its own API still answers the Mac, from a node that can't reach the
    # others: ask the others.
    avoid=$home_index
    partition "$home_index" on || s_error="couldn't cut $s_home off"
    s_cut_at=$(now)
    wait_serving_elsewhere 360 || s_error="$app wasn't serving elsewhere 360 s after the cut"
    # What the zombie wrote, while it's still cut off: its live copy.
    copies_json "$home_index" >"$evidence/$s_run-zombie-copies.json" 2>/dev/null || true
    finish_failover partition "$home_index" off
}
scenario_zombie_hung_bun() {
    local home_index
    home_index=$(index_of "$s_home")
    fault partition "$s_home"
    # Its own API still answers the Mac, from a node that can't reach the
    # others: ask the others.
    avoid=$home_index
    partition "$home_index" on || s_error="couldn't cut $s_home off"
    bun_signal "$home_index" STOP || s_error="couldn't freeze $s_home's Bun"
    s_cut_at=$(now)
    wait_serving_elsewhere 360 || s_error="$app wasn't serving elsewhere 360 s after the cut"
    copies_json "$home_index" >"$evidence/$s_run-zombie-copies.json" 2>/dev/null || true
    heal_hung() { bun_signal "$home_index" CONT && partition "$home_index" off; }
    finish_failover heal_hung
}
# Freeze the home's Bun with a renewal in flight: its traffic to the
# leader's API is held back 1.5 s by netem, so an exchange takes that long,
# and Bun is frozen at once; if `ss` then shows Bun's socket to the leader
# with data sent after the last it received, a request (a renewal, or
# another call: `ss` can't tell) awaits its answer. Up to 40 tries.
freeze_in_flight() { # HOME-INDEX LEADER-ADDRESS
    gsh_in "$1" "$2" <<'GUEST'
set -u
leader=$1
pid=$(systemctl show -p MainPID --value reliaburger.service)
modprobe sch_netem 2> /dev/null || true
dev=$(ip -o route get "$leader" | awk '{for (i = 1; i < NF; i++) if ($i == "dev") print $(i + 1)}')
tc qdisc del dev "$dev" root 2> /dev/null
tc qdisc add dev "$dev" root handle 1: prio || { echo "no-netem"; kill -STOP "$pid"; exit 0; }
tc qdisc add dev "$dev" parent 1:3 handle 30: netem delay 1500ms || { echo "no-netem"; kill -STOP "$pid"; exit 0; }
tc filter add dev "$dev" protocol ip parent 1:0 prio 3 u32 match ip dst "$leader/32" match ip dport 9117 0xffff flowid 1:3
for try in $(seq 1 40); do
    sleep "0.$((RANDOM % 9 + 1))"
    kill -STOP "$pid"
    if ss -tniH state established dst "$leader" dport = :9117 2> /dev/null | awk '
        /lastsnd:/ {
            s = $0; sub(/.*lastsnd:/, "", s); sub(/[^0-9].*/, "", s)
            r = $0; sub(/.*lastrcv:/, "", r); sub(/[^0-9].*/, "", r)
            if (index($0, "lastrcv:") && s + 0 < r + 0 && s + 0 < 1400) found = 1
        }
        END { exit !found }'; then
        echo "in-flight $try"
        exit 0
    fi
    kill -CONT "$pid"
done
kill -STOP "$pid"
echo "not-in-flight"
GUEST
}
scenario_late_grant() {
    local home_index leader_name leader_index outcome move
    home_index=$(index_of "$s_home")
    leader_name=$(leader || true)
    [[ -n $leader_name && $leader_name != "$s_home" ]] || { s_error="the home leads, or no leader: a late grant needs a leader elsewhere"; return; }
    leader_index=$(index_of "$leader_name")
    fault freeze "$s_home"
    avoid=$home_index
    fh_begin control_pause "$home_index" "detail=its requests to the leader take 1.5 s longer until it's thawed, and it may have been frozen for a moment up to 40 times first"
    outcome=$(freeze_in_flight "$home_index" "${address[leader_index]}" 2>"$evidence/$s_run-freeze.err" || true)
    echo "$outcome" >"$evidence/$s_run-freeze.txt"
    fh_active control_pause "$home_index" "$([[ -n $outcome ]] && echo 0 || echo 1)"
    s_cut_at=$(now)
    s_fault_at=$s_cut_at
    case $outcome in
        in-flight*) s_in_flight=true ;;
        *) s_in_flight=false ;;
    esac
    move=$(wait_failover_record 360) || s_error="no failover record 360 s after Bun froze"
    copies_json "$home_index" >"$evidence/$s_run-zombie-copies.json" 2>/dev/null || true
    # Back in touch the instant the failover is committed, before it can
    # have heard the new placement: the answer waiting in its socket lands
    # first.
    gsh "$home_index" 'dev=$(ip -o route get '"${address[leader_index]}"' | awk '"'"'{for (i = 1; i < NF; i++) if ($i == "dev") print $(i + 1)}'"'"'); tc qdisc del dev "$dev" root 2>/dev/null; true' || true
    bun_signal "$home_index" CONT || s_error="couldn't thaw $s_home's Bun"
    s_resumed_at=$(now)
    wait_serving_elsewhere 360 || s_error="$app wasn't serving elsewhere 360 s after Bun froze"
    finish_failover true
}

# In rounds, a signal stops the run after the scenario under way.
stopping=no
if [[ $rounds -gt 1 ]]; then
    trap 'stopping=yes; say "stopping after this scenario"' TERM INT HUP
fi
ran=()
in_a_row=0
for name in "${scenarios[@]}"; do
    [[ $stopping == no ]] || break
    if [[ $in_a_row -ge 3 ]]; then
        row "stopped early" FAIL "three scenarios in a row failed"
        break
    fi
    nth=1
    for earlier in ${ran[@]+"${ran[@]}"}; do [[ $earlier != "$name" ]] || nth=$((nth + 1)); done
    ran+=("$name")
    [[ $rounds -eq 1 ]] || sleep "$(helper pause "$seed" "${#ran[@]}")"
    failed_before=$failures
    if begin_scenario "$name" "$nth"; then
        "scenario_${name//-/_}" || true
    fi
    record_scenario
    if [[ $failures -gt $failed_before ]]; then in_a_row=$((in_a_row + 1)); else in_a_row=0; fi
done
[[ $stopping == no ]] || row "stopped" INFO "asked to stop after ${#ran[@]} of ${#scenarios[@]} scenarios"

# The cluster after everything: one leader, the app on one node, no wtf
# finding about it that's an error.
rel --output json nodes >"$evidence/nodes-end.json" 2>&1 || true
rel wtf >"$evidence/wtf-end.txt" 2>&1 || true
row "the cluster at the end" INFO "leader $(leader || echo none); $app writing on $(writing_nodes | tr ' ' ','); standby $(standby_json)"
finish
