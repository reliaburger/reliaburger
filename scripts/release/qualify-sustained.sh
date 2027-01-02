#!/usr/bin/env bash
# shellcheck disable=SC2016  # single-quoted guest commands expand in the guest
# V02 sustained soak: build a three-node quickstart cluster from a staged
# candidate, load it with data-bearing workloads, then inject faults on a fixed
# schedule for hours while checking data, certificate, recovery and leak
# invariants. Writes a Markdown record for docs/qualification/.
#
# The plan, invariants and thresholds: docs/plans/2026-09-25-v02-sustained.md.
# The cluster lives in an isolated RELIABURGER_HOME made by
# qualify-staged-install.sh --keep; the real ~/.reliaburger and
# ~/.local/bin/relish are never used, and the run fails if they change.
#
# Usage:
#   scripts/release/qualify-sustained.sh --base-url URL --qualified-digest SHA [options]
#
#   --base-url URL          staged candidate directory (the staging pre-release)
#   --qualified-digest SHA  require candidate.json to have this SHA-256
#   --soak-bun PATH         signed soak build named bun-vVERSION (for example
#                           bun-v0.1.1-soak.1) with PATH.sig (release signature)
#                           beside it; the harness adds the operator signature
#                           to a copy (OpenSSL 3 needed); each walk upgrades to
#                           it and rolls back to the version the candidate's
#                           nodes report; without it the upgrade slots are
#                           skipped, and a final tier refuses to start
#   --tier T                fast (compressed schedule, 60m: the iteration loop
#                           after each round of fixes), final (full schedule,
#                           8h), day (24h with no faults, walks or specials:
#                           the #1032 day run, through
#                           qualify-jobs-sustained.sh --tier day; it needs
#                           --job-load day and --qualified-digest and refuses
#                           --soak-bun and --node-faults) or custom (the
#                           default: a diagnostic run that
#                           says nothing about either gate); the release
#                           gate's final soak is the job final,
#                           qualify-jobs-sustained.sh --tier final. A final
#                           needs --soak-bun, --qualified-digest and its own
#                           bootstrap (no --home), and its record fails unless
#                           every walk, fault kind and special its schedule
#                           owes completed (the execution inventory, #1061).
#                           After its 8h of faults a final runs a 2h quiet
#                           tail, and fails unless every leak checker was
#                           armed long enough on every node (#1062)
#   --duration D            soak length: 40m, 8h, 2d (default: the tier's, or 24h)
#   --schedule S            full (hourly cycle) or compressed (10-minute cycle);
#                           default: the tier's, or full
#                           An explicit --duration or --schedule overrides the
#                           tier; a final tier shorter than 8h or not on the
#                           full schedule never counts as acceptance
#   --evidence DIR          evidence directory (default: a new
#                           /var/tmp/reliaburger-v02.XXXXXX)
#   --record FILE           where to write the record (default: in the evidence
#                           directory); refuses to overwrite
#   --home DIR              adopt an isolated home an earlier --keep left
#                           instead of bootstrapping one (never destroyed)
#   --resume                continue the run in --evidence after an interruption;
#                           the gap is recorded as a pause of the soak clock
#   --keep                  leave the cluster and the installation afterwards
#   --job-load L            calibration (the release soak's conservative job
#                           mix, the default), target (#668: shared and host
#                           runs become million-task arrays, and the run fails
#                           unless jobs average --target-rate) or day (#1032:
#                           host runs become the biggest arrays the API takes,
#                           and the run fails unless host jobs average
#                           --target-rate, default 23149)
#   --target-rate R         accepted successes a second for --job-load target
#                           (default 1390: the 1,158 of 100 million a day, plus
#                           20% headroom)
#   --node-faults           add one node-level fault to every cycle, in
#                           rotation: inter-node delay, a full disk, slow
#                           fsync (#686); jobs must overlap each kind
#   --seed N                seed for every fault and node choice (which node,
#                           how long, after how many seconds); the record names
#                           the seed, and the same seed repeats a run's choices
#                           in order (default: a new random seed, #1062)
#   --plan                  print the fault schedule these options give and
#                           exit, touching nothing
#   --skip-features N[,N]   leave these soak features out of the run (default:
#                           $SOAK_SKIP_FEATURES): none of their hooks,
#                           workloads or checks run. The record lists each as
#                           MISSING (skipped), so a final tier with a skipped
#                           feature fails
#   --with-features N[,N]   also run these features, which no run has by
#                           default: `changes` (#3415), the torture run's
#                           constant changes and network splits. A release
#                           gate leaves it out
#
# Soak features add their own workloads, hooks and checks without changing
# this script: sustained/features/NAME.toml and NAME.sh, and
# soak_features/NAME.py (sustained/feature-layer.sh says how). Every tier but
# the day runs them, and --plan names them and their cycle slots.
#
# scripts/release/qualify-jobs-sustained.sh runs the job qualification tiers
# (D18-C) through this script.
set -euo pipefail

usage() { sed -n '3,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; }
fail() { printf 'sustained: %s\n' "$*" >&2; exit 1; }
python3 "$(dirname "$0")/require_python.py" || exit 1
say() { printf '%s %s\n' "$(date -u +%H:%M:%S)" "$*"; }

# A long run must not sleep with the lid open or on idle.
if [ "$(uname -s)" = Darwin ] && [ -z "${RELIABURGER_SOAK_CAFFEINATED:-}" ] && command -v caffeinate >/dev/null; then
    RELIABURGER_SOAK_CAFFEINATED=1 exec caffeinate -dimsu "$0" "$@"
fi

repository=$(cd "$(dirname "$0")/../.." && pwd)
checker=$repository/scripts/release/sustained_check.py
slo_tool=$repository/scripts/release/soak_slo.py
job_controller=$repository/scripts/release/job_soak.py
job_inventory=$repository/scripts/release/job_soak_inventory.py
export_retention=$repository/scripts/release/soak_export_retention.py
guest_memory=$repository/scripts/release/sustained/guest-memory.sh
# power_off, power_on and settle, shared with qualify-power-cut-endurance.sh.
# shellcheck source=sustained/power.sh
. "$repository/scripts/release/sustained/power.sh"
# The torture history's live log (#3413), for a checker that knows nothing of
# this harness: docs/design/torture-history.md.
history_tool=$repository/scripts/release/torture_history.py
history_converter=$repository/scripts/release/torture_history_convert.py
history_log=
# shellcheck source=sustained/history.sh
. "$repository/scripts/release/sustained/history.sh"
bun_memory_awk=$repository/scripts/release/sustained/bun-memory.awk
# Smoker's node and disk faults, and faults on the job campaign's runs (the
# soak coverage plan's chunk E).
smoker_tool=$repository/scripts/release/smoker_soak.py
# shellcheck source=sustained/smoker-faults.sh
. "$repository/scripts/release/sustained/smoker-faults.sh"
# The soak features (the soak coverage plan's chunk 0): their workloads and
# hooks, and the checker's side of them.
features_dir=$repository/scripts/release/sustained/features
feature_checks_dir=$repository/scripts/release/soak_features
# shellcheck source=sustained/feature-layer.sh
. "$repository/scripts/release/sustained/feature-layer.sh"
history_client=$repository/scripts/release/council_history.py
linearizability=$repository/scripts/release/linearizability.py
rebalance_tool=$repository/scripts/release/soak_rebalance.py
history_clients=4
jobs_pid=
history_pid=
workloads_template=$repository/scripts/release/sustained/soak-workloads.toml
# The day tier's log-store A/B and malloc points (#1417).
day_workloads=$repository/scripts/release/sustained/soak-workloads-day.toml
malloc_script=$repository/scripts/release/sustained/malloc-point.sh
podinfo=$repository/examples/kubernetes/podinfo.yaml
base_url=
qualified_digest=
soak_bun=
tier=
duration_text=
schedule=
evidence=
record=
home=
resume=false
keep=false
job_load=
target_rate=
node_faults=
seed=
plan=false
skip_features=${SOAK_SKIP_FEATURES:-}
with_features=
while [ "$#" -gt 0 ]; do
    case $1 in
        --base-url) base_url=${2:-}; shift 2 ;;
        --qualified-digest) qualified_digest=${2:-}; shift 2 ;;
        --soak-bun) soak_bun=${2:-}; shift 2 ;;
        --tier) tier=${2:-}; shift 2 ;;
        --duration) duration_text=${2:-}; shift 2 ;;
        --schedule) schedule=${2:-}; shift 2 ;;
        --evidence) evidence=${2:-}; shift 2 ;;
        --record) record=${2:-}; shift 2 ;;
        --home) home=${2:-}; shift 2 ;;
        --resume) resume=true; shift ;;
        --keep) keep=true; shift ;;
        --job-load) job_load=${2:-}; shift 2 ;;
        --target-rate) target_rate=${2:-}; shift 2 ;;
        --node-faults) node_faults=true; shift ;;
        --seed) seed=${2:-}; shift 2 ;;
        --plan) plan=true; shift ;;
        --skip-features) skip_features=${2:-}; shift 2 ;;
        --with-features) with_features=${2:-}; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; fail "unknown argument: $1" ;;
    esac
done

# A resumed run keeps the tier, schedule and length it started with.
if [ "$resume" = true ] && [ -f "${evidence:-.}/metadata.json" ]; then
    started_with() { python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get(sys.argv[2], ""))' "$evidence/metadata.json" "$1"; }
    [ -n "$tier" ] || tier=$(started_with tier)
    [ -n "$schedule" ] || schedule=$(started_with schedule)
    [ -n "$duration_text" ] || { duration_text=$(started_with duration_target); duration_text=${duration_text:+$(( duration_text / 60 ))m}; }
    # The job load and node faults are part of the campaign's identity.
    [ -n "$job_load" ] || job_load=$(started_with job_load)
    [ -n "$target_rate" ] || target_rate=$(started_with target_rate)
    [ -n "$node_faults" ] || { [ "$(started_with node_faults)" != True ] || node_faults=true; }
    # So are the features it skipped.
    started_skip=$(features_skipped_before)
    asked_skip=$(printf '%s' "$skip_features" | tr , '\n' | sed '/^$/d' | LC_ALL=C sort -u | paste -sd , -)
    [ -z "$asked_skip" ] || [ "$asked_skip" = "$started_skip" ] \
        || fail "--skip-features $skip_features: the run started skipping '${started_skip}'"
    skip_features=$started_skip
    started_with_features=$(features_asked_before)
    [ -z "$with_features" ] || [ "$with_features" = "$started_with_features" ] \
        || fail "--with-features $with_features: the run started with '${started_with_features}'"
    with_features=$started_with_features
fi
: "${job_load:=calibration}" "${node_faults:=false}"
case $job_load in
    calibration) [ -z "$target_rate" ] || fail '--target-rate needs --job-load target' ;;
    target) : "${target_rate:=1390}"
            [[ $target_rate =~ ^[0-9]+$ ]] && [ "$target_rate" -ge 1158 ] \
                || fail '--target-rate must be a whole number of at least 1158 (100 million accepted jobs a day)' ;;
    day) : "${target_rate:=23149}"
         [[ $target_rate =~ ^[0-9]+$ ]] && [ "$target_rate" -ge 11575 ] \
             || fail '--target-rate must be a whole number of at least 11575 (a billion host-job tasks a day)' ;;
    *) fail '--job-load must be calibration, target or day' ;;
esac
# The two tiers (plan D3): fast for the fix-and-rerun loop, final for acceptance.
case $tier in
    fast) : "${schedule:=compressed}" "${duration_text:=60m}" ;;
    final) : "${schedule:=full}" "${duration_text:=8h}" ;;
    day) : "${schedule:=none}" "${duration_text:=24h}" ;;
    ''|custom) tier=custom; : "${schedule:=full}" "${duration_text:=24h}" ;;
    *) fail '--tier must be fast, final, day or custom' ;;
esac
# The day run (#1032) is host jobs at the day rate and nothing else: no
# faults, walks or specials, so the soak build has nothing to do.
if [ "$tier" = day ]; then
    [ -z "$with_features" ] || fail 'a day tier runs no features'
    [ "$job_load" = day ] || fail 'a day tier needs --job-load day'
    [ "$node_faults" = false ] || fail 'a day tier injects no node faults'
    [ -z "$soak_bun" ] || fail 'a day tier has no upgrade walks to run --soak-bun in'
    [ "$schedule" = none ] || fail 'a day tier runs no fault schedule'
    if [ "$plan" = false ] && [ "$resume" = false ]; then
        [ -n "$qualified_digest" ] || fail 'a day tier needs --qualified-digest: the record names the candidate it checked'
        [ -z "$home" ] || fail 'a day tier bootstraps its own cluster from the candidate; --home adopts one whose candidate this run cannot verify'
    fi
elif [ "$job_load" = day ] || [ "$schedule" = none ]; then
    fail '--job-load day and --schedule none belong to the day tier'
fi
# The day tier asks Bun's malloc what it holds at hours 6, 12, 18 and 24
# (#1417); no gated tier attaches a debugger to Bun.
malloc_points=false
# Whether the record already says the harness trims after slow-fsync holds.
malloc_after_recorded=false
[ "$tier" != day ] || malloc_points=true
[ -z "$seed" ] || [[ $seed =~ ^[0-9]+$ ]] || fail '--seed must be a whole number'
# A final tier owes every upgrade walk and a candidate it verified itself
# (#1061), so one that could only finish incomplete never starts.
if [ "$tier" = final ] && [ "$plan" = false ]; then
    [ -n "$soak_bun" ] || fail 'a final tier needs --soak-bun: its upgrade walks are part of the gate'
    if [ "$resume" = false ]; then
        [ -n "$qualified_digest" ] || fail 'a final tier needs --qualified-digest: the record names the candidate it checked'
        [ -z "$home" ] || fail 'a final tier bootstraps its own cluster from the candidate; --home adopts one whose candidate this run cannot verify'
    fi
fi
# Upgrade walks run with a soak build. A final tier's plan shows them too,
# since a final can't start without one.
walks=false
if [ -n "$soak_bun" ] || { [ "$plan" = true ] && [ "$tier" = final ]; }; then walks=true; fi
# The day tier is the throughput record's, with nothing beside the jobs.
soak_features=()
skipped_features=()
if [ "$tier" != day ]; then
    feature_list=$(feature_names "$features_dir" "$feature_checks_dir") || fail 'a soak feature file has a name no feature can have'
    for feature in $feature_list; do soak_features+=("$feature"); done
    feature_ask "$with_features" || fail "--with-features $with_features: name only features that run by request (${FEATURES_BY_REQUEST[*]})"
    feature_skip "$skip_features" || fail "--skip-features $skip_features: name only this run's features (${soak_features[*]-none})"
fi
feature_load

case $duration_text in
    *[0-9]m) duration=$(( ${duration_text%m} * 60 )) ;;
    *[0-9]h) duration=$(( ${duration_text%h} * 3600 )) ;;
    *[0-9]d) duration=$(( ${duration_text%d} * 86400 )) ;;
    *) fail '--duration must look like 40m, 24h or 2d' ;;
esac
# Every port the harness reaches (API, ingress, registry) goes through Lima's
# port forwarder. The soak exercises the default gRPC forwarder quickstart
# users run, so a caller's LIMA_SSH_PORT_FORWARDER (the 0.2.0 workaround for
# the guest-agent leak fixed by Lima 2.2, #982, #983) must not switch it.
# limactl reads it when relish starts a VM, so unsetting it here covers the
# bootstrap and every power-on.
unset LIMA_SSH_PORT_FORWARDER
# Schedule parameters: cycle length, power-off hold, TLS rotation period, how
# often the catalogue pulse, offline export and registry push run, and how many
# chaos kinds each chaos slot runs. Three a slot lets an 8-hour full run (four
# chaos slots with upgrade walks) reach all nine kinds, which its execution
# inventory requires (#1061); sustained_check.py keeps a copy of this
# schedule (required_execution), and a test compares the two. The run always
# completes min_cycles cycles, even when faults overrun their slots: every
# hour of a full run (so every special its length schedules), and cycles 0-3
# of a compressed one, which carry every special, every slot fault and eight
# of the nine chaos kinds (the hour-long fast tier reaches all nine).
case $schedule in
    full) cycle=3600; hold_min=60; hold_max=180; rotation=900; kill_offset=20
          quorum_hold=300; pulse_every=1; export_every=6; push_every=1; chaos_per_slot=3
          min_cycles=$(( duration / cycle )) ;;
    compressed) cycle=600; hold_min=20; hold_max=40; rotation=300; kill_offset=10
          quorum_hold=60; pulse_every=0; export_every=2; push_every=1; chaos_per_slot=2
          min_cycles=4 ;;
    # The day tier's: no cycles. The cycle length only paces the heavy checks.
    none) cycle=3600; hold_min=60; hold_max=180; rotation=900; kill_offset=20
          quorum_hold=300; pulse_every=0; export_every=6; push_every=1; chaos_per_slot=3
          min_cycles=0 ;;
    *) fail '--schedule must be full or compressed' ;;
esac
slot=$(( cycle / 6 ))
# The job controller holds a bounded number of runs (#989): refuse a soak
# whose job load wouldn't fit, now rather than hours in.
# A final ends with a quiet tail after its faults (#1062, maintainer decision
# 20 October 2026): no faults, walks or specials, so every node's Bun lives
# long enough to arm leak-rss (an hour) and leak-fd and give them an hour of
# comparison samples. The final's record fails unless both were armed long
# enough on every node. The 15 minutes past two hours cover the heavy
# sampling grid; sustained_check.py has the same length and says why
# (QUIET_TAIL_SECONDS). The jobs keep running through it.
quiet_tail=0
[ "$tier" != final ] || quiet_tail=8100
job_runs=$(python3 "$job_controller" budget --duration "$(( duration + quiet_tail ))") || fail 'the job campaign would outgrow its retained-run limit'
light_every=30
heavy_every=300
# The latency SLOs' quiet rolling update (#1400): twice a cycle, so a fast
# tier gets about a dozen, a final about twenty and a day about fifty.
slo_every=$(( cycle / 2 ))
slo_rollout_budget=180
# The day tier deploys once, so its deploy hooks and `after` jobs ran only in
# the campaign's first seconds, where the task-array store's 20 newest runs a
# namespace could prune them before the controller's first scan (#1935). It
# applies the job fixtures again every hour instead; the tiers with a fault
# schedule do it with every rolling deploy.
hook_every=0
[ "$tier" != day ] || hook_every=3600
leaf_lifetime=3600

if [ "$resume" = true ]; then
    [ -f "${evidence:-.}/metadata.json" ] || fail '--resume needs --evidence with an earlier run'
elif [ "$plan" = false ]; then
    [ -n "$base_url" ] || [ -n "$home" ] || { usage >&2; fail '--base-url (or --home) is required'; }
fi
if [ -n "$base_url" ]; then
    case $base_url in
        https://*[?#@\\[:space:]]*|https:///*) fail 'the base URL must be HTTPS without credentials, query or fragment' ;;
        https://?*) base_url=${base_url%/} ;;
        *) fail 'the base URL must be HTTPS' ;;
    esac
fi
if [ -n "$qualified_digest" ] && ! [[ $qualified_digest =~ ^[0-9a-f]{64}$ ]]; then
    fail '--qualified-digest must be a SHA-256 in lowercase hex'
fi
if [ -n "$soak_bun" ]; then
    if [ ! -f "$soak_bun" ] || [ ! -f "$soak_bun.sig" ]; then fail "--soak-bun needs $soak_bun and $soak_bun.sig"; fi
    soak_bun=$(cd "$(dirname "$soak_bun")" && pwd)/${soak_bun##*/}
    case ${soak_bun##*/} in bun-v*) ;; *) fail 'the soak build must be named bun-vVERSION (the version comes from the name)' ;; esac
fi
for tool in curl openssl python3 perl; do
    command -v "$tool" >/dev/null || fail "$tool is required"
done

sha256() {
    if command -v sha256sum >/dev/null; then sha256sum "$1" | awk '{print $1}'; else shasum -a 256 "$1" | awk '{print $1}'; fi
}

real_home_state() {
    ls -1A "$HOME/.reliaburger" 2>/dev/null || true
    readlink "$HOME/.local/bin/relish" 2>/dev/null || true
}
real_before=$(real_home_state)

if [ "$plan" = true ]; then
    # Only a scratch directory for run_cycle's own bookkeeping files.
    evidence=$(mktemp -d "${TMPDIR:-/tmp}/reliaburger-plan.XXXXXX")
elif [ -z "$evidence" ]; then
    evidence=$(mktemp -d /var/tmp/reliaburger-v02.XXXXXX)
elif [ "$resume" = false ]; then
    mkdir -p "$evidence"
    [ -z "$(ls -A "$evidence")" ] || fail "$evidence is not empty (use --resume to continue a run)"
fi
evidence=$(cd "$evidence" && pwd)
[ -n "$record" ] || record=$evidence/record.md
[ ! -e "$record" ] || fail "$record already exists"
mkdir -p "$evidence/snapshots" "$evidence/failures" "$evidence/tls" "$evidence/config"
power_log_dir=$evidence/snapshots
chmod 700 "$evidence"
[ "$plan" = true ] || say "evidence: $evidence"

check() { python3 "$checker" "$@"; }
slo() { python3 "$slo_tool" "$@"; }
now_ms() { perl -MTime::HiRes=time -e 'printf "%d\n", time() * 1000'; }
event() { check event "$evidence" "$@" || true; }
meta() { python3 - "$evidence/metadata.json" "$@" <<'PY'
import json, sys
path, key, value = sys.argv[1], sys.argv[2], sys.argv[3]
try:
    data = json.load(open(path))
except FileNotFoundError:
    data = {}
if key.endswith("+"):
    data.setdefault(key[:-1], []).append(value)
elif value.startswith("json:"):
    data[key] = json.loads(value[5:])
else:
    data[key] = value
import os
with open(path+".new","w") as file:
    json.dump(data,file,indent=1,sort_keys=True)
    file.flush(); os.fsync(file.fileno())
os.replace(path+".new",path)
PY
}
meta_get() { python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get(sys.argv[2], ""))' "$evidence/metadata.json" "$1" 2>/dev/null || true; }

# with_timeout SECONDS COMMAND...: run COMMAND, killing it and everything it
# started after SECONDS (status 124); macOS has no timeout(1). Not
# `perl -e 'alarm; exec'`: limactl is a Go program, and Go catches SIGALRM and
# ignores it, so a `limactl shell` to a guest that went away under it hung for
# good (the power-cut calibration's sysrq run, 17 November 2026). The command
# gets its own process group, so the ssh it starts dies with it and can't
# hold a pipe open, and the harness being stopped takes the group with it.
# A piped standard input still reaches it (gsh_in sends the guest its script
# that way); a terminal doesn't, since a background group reading one stops.
with_timeout() {
    perl -e '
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
        exit($? & 127 ? 128 + ($? & 127) : $? >> 8);' "$@"
}

# --- the operator signature -----------------------------------------------------

# Network upgrades, and a cluster's `upgrade start --binary` is one (the nodes
# fetch it from the registry), need a second signature from the operator's key
# in [upgrades] external_signing_key. The soak plays the operator: a throwaway
# Ed25519 key, kept in the evidence so --resume reuses it, and a copy of the
# soak build's envelope with that key's signature added. The release signature
# is copied as it is; the release key is never needed. openssl rather than
# `relish dev countersign-binary`, so it works whatever relish the candidate has.
operator_public=
soak_sig=
countersign_soak_bun() {
    local key=$evidence/config/operator.key signature
    if [ ! -f "$key" ]; then
        [ "$resume" = false ] || fail '--soak-bun on --resume needs a run that started with --soak-bun'
        (umask 077 && openssl genpkey -algorithm ed25519 -outform DER -out "$key" 2>/dev/null) \
            || fail 'openssl cannot make an Ed25519 key (OpenSSL 3 is needed, not LibreSSL)'
    fi
    operator_public="ed25519:$(openssl pkey -inform DER -in "$key" -pubout -outform DER | tail -c 32 | base64 | tr -d '\n')"
    signature=$(openssl pkeyutl -sign -inkey "$key" -keyform DER -rawin -in "$soak_bun" | base64 | tr -d '\n') \
        || fail 'openssl cannot sign with Ed25519 (OpenSSL 3 is needed, not LibreSSL)'
    mkdir -p "$evidence/upgrade"
    soak_sig=$evidence/upgrade/${soak_bun##*/}.sig
    python3 - "$soak_bun.sig" "$soak_sig" "$(sha256 "$soak_bun")" "$signature" <<'PY' || fail "$soak_bun.sig does not belong to $soak_bun"
import json, sys
source, target, digest, signature = sys.argv[1:]
envelope = json.load(open(source))
if envelope.get("sha256", "").lower() != digest or not envelope.get("embedded"):
    sys.exit(1)
envelope["external"] = signature
json.dump(envelope, open(target, "w"), indent=2)
PY
}
[ -z "$soak_bun" ] || countersign_soak_bun

# --- the cluster --------------------------------------------------------------

api_port=29117
ingress_port=28080
registry_port=25050
bootstrapped=false
vm=()
address=()
down=(0 0 0 0)

bootstrap() {
    say 'bootstrapping the cluster with qualify-staged-install.sh --keep'
    local staged=("$repository/scripts/release/qualify-staged-install.sh" --base-url "$base_url" --keep
                  --record "$evidence/bootstrap-record.md")
    [ -z "$qualified_digest" ] || staged+=(--qualified-digest "$qualified_digest")
    staged+=(-- --api-port "$api_port" --ingress-port "$ingress_port" --registry-port "$registry_port")
    local result=0
    "${staged[@]}" > "$evidence/bootstrap.log" 2>&1 || result=$?
    home=$(sed -n 's/^RELIABURGER_HOME: //p' "$evidence/bootstrap.log" | head -n 1)
    [ -z "$home" ] || bootstrapped=true
    # Keep the candidate record's bytes the staged install checked against
    # --qualified-digest: the record's verdict hashes them again (#1061).
    local staged_evidence
    staged_evidence=$(sed -n 's/^Evidence (logs, timings, candidate record): `\(.*\)`$/\1/p' "$evidence/bootstrap-record.md" 2>/dev/null | head -n 1)
    [ -z "$staged_evidence" ] || [ ! -f "$staged_evidence/candidate.json" ] \
        || cp "$staged_evidence/candidate.json" "$evidence/candidate.json"
    [ "$result" -ne 0 ] || return 0
    # A failed tour step after a finished install still leaves a cluster to
    # soak; the staged-install qualification owns that step, so note it.
    local stage
    stage=$(sed -n 's/^- Failed during: //p' "$evidence/bootstrap-record.md" 2>/dev/null)
    case $stage in
        status|path|metrics)
            meta notes+ "The bootstrap's staged-install tour failed at \`relish $stage\` (see bootstrap-record.md); the install had finished, so the soak went ahead"
            say "bootstrap tour failed at $stage; the cluster is installed, continuing" ;;
        *) fail "bootstrap failed during ${stage:-an unknown stage} (exit $result); see $evidence/bootstrap.log" ;;
    esac
}

discover() {
    case $home in
        ''|"$HOME/.reliaburger"|"$HOME/.reliaburger/"*) fail "refusing to use RELIABURGER_HOME=$home" ;;
    esac
    [ -f "$home/clusters/laptop/state.json" ] || fail "no quickstart cluster in $home"
    export RELIABURGER_HOME=$home RELIABURGER_NO_MODIFY_PATH=1
    export LIMA_HOME=$home/lima
    relish=$home/bin/relish
    limactl=$home/tools/lima-2.2.1/bin/limactl
    if [ ! -x "$relish" ] || [ ! -x "$limactl" ]; then fail "no relish or limactl in $home"; fi
    local state=$home/clusters/laptop/state.json index name ip
    read -r api_port ingress_port registry_port < <(python3 -c '
import json, sys
spec = json.load(open(sys.argv[1]))["spec"]
print(spec["api_port"], spec["ingress_port"], spec["registry_port"])' "$state")
    vm=(none)
    address=(none)
    while read -r index name ip; do
        vm[index]=$name
        address[index]=$ip
    done < <(python3 -c '
import json, sys
for index, node in enumerate(json.load(open(sys.argv[1]))["nodes"], 1):
    print(index, node["name"], node.get("address") or "-")' "$state")
    [ "${#vm[@]}" -eq 4 ] || fail 'the soak needs a three-node quickstart cluster'
    ca=$home/clusters/laptop/security/identity/root-ca.crt
    python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["token"])' "$home/context.json" > "$evidence/.token"
    chmod 600 "$evidence/.token"
    printf 'Authorization: Bearer %s\n' "$(cat "$evidence/.token")" > "$evidence/.auth-header"
    chmod 600 "$evidence/.auth-header"
    say "cluster: ${vm[1]} ${vm[2]} ${vm[3]} (API ${api_port}-$(( api_port + 2 )), ingress $ingress_port)"
}

node_names() { printf '%s\n' "${vm[1]}" "${vm[2]}" "${vm[3]}"; }
node_index() { local i; for i in 1 2 3; do [ "${vm[i]}" != "$1" ] || { echo "$i"; return 0; }; done; return 1; }

# Run a command in a guest as root; `gsh_in` reads a script from stdin.
gsh() { local node=$1; shift; with_timeout 120 "$limactl" shell --workdir / "${vm[node]}" sudo bash -c "$*"; }
gsh_in() { local node=$1; shift; with_timeout 180 "$limactl" shell --workdir / "${vm[node]}" sudo bash -s -- "$@"; }

# Relish through one node's forwarded API. `rel` picks a node that is up.
# The first node that is up, not the fault's target and answering /v1/health
# (a crash-looping bun is up as far as the harness knows).
api_node() {
    local i
    for i in 1 2 3; do
        if [ "${down[i]}" = 1 ] || [ "${avoid:-0}" = "$i" ]; then continue; fi
        if curl -fsS --max-time 3 --cacert "$ca" --connect-to "${vm[i]}:9117:127.0.0.1:$(( api_port + i - 1 ))" \
            "https://${vm[i]}:9117/v1/health" > /dev/null 2>&1; then
            echo "$i"
            return
        fi
    done
    for i in 1 2 3; do [ "${down[i]}" = 1 ] || { echo "$i"; return; }; done
    echo 1
}
# Relish gets 330 s (exec's own limit is 300 s); `relish test` runs set
# rel_budget for the call.
rel_budget=330
rel_on() {
    local node=$1 asked='' result=0
    shift
    # The torture history notes what changes the cluster. slo_rollout notes
    # its own, outside the time it measures.
    [ -n "${history_off:-}" ] || asked=$(history_ask "$node" "$@")
    RELIABURGER_TOKEN=$(cat "$evidence/.token") with_timeout "$rel_budget" "$relish" \
        --endpoint "https://127.0.0.1:$(( api_port + node - 1 ))" --ca-cert "$ca" "$@" || result=$?
    history_answer "$asked" "$result"
    return "$result"
}
rel() { rel_on "$(api_node)" "$@"; }
api_get() {
    local node=$1 path=$2
    curl -fsS --max-time 20 --cacert "$ca" -H @"$evidence/.auth-header" \
        --connect-to "${vm[node]}:9117:127.0.0.1:$(( api_port + node - 1 ))" "https://${vm[node]}:9117$path"
}
# Run SCRIPT under /bin/sh in NAMESPACE/APP's instance on NODE, through
# NODE's own /v1/exec, which runs only that node's instances and answers 404
# when it has none. `relish exec` sent to NODE falls back to another node's
# instance instead, so evidence named for NODE could hold another node's
# answer (#2682). Prints the command's output (stdout, then stderr) and
# fails when the request or the command does.
node_exec() {
    local node=$1 app=$2 namespace=$3 script=$4
    python3 -c 'import json, sys; print(json.dumps({"command": ["/bin/sh", "-c", sys.argv[1]]}))' "$script" \
        | curl -fsS --max-time 60 --cacert "$ca" -H @"$evidence/.auth-header" \
            -H 'Content-Type: application/json' --data-binary @- \
            --connect-to "${vm[node]}:9117:127.0.0.1:$(( api_port + node - 1 ))" \
            "https://${vm[node]}:9117/v1/exec/$app/$namespace" \
        | python3 -c '
import json, sys
answer = json.load(sys.stdin)
sys.stdout.write(answer.get("output") or "")
raise SystemExit(0 if answer.get("exit_code") == 0 else 1)'
}
kill_bun() {
    local node=$1
    job_mark_fault "$node" "${current_slot:-agent-kill}" wait
    check expect "$evidence" restart "${vm[node]}"
    local fault result=0
    fault=$(history_fault_start control_kill "$node")
    gsh "$node" 'kill -9 "$(systemctl show -p MainPID --value reliaburger.service)"' || result=$?
    history_fault_active "$fault" "$result"
    return "$result"
}

# --- the soak CA and operator ingress certificates ------------------------------

tls=$evidence/tls
ingress_rotations=0

soak_ca_init() {
    [ -f "$tls/ca.crt" ] && return 0
    mkdir -p "$tls/issued"
    : > "$tls/index.txt"
    echo 1000 > "$tls/serial"
    cat > "$tls/ca.cnf" <<EOF
[ca]
default_ca = soak
[soak]
database = $tls/index.txt
new_certs_dir = $tls/issued
serial = $tls/serial
certificate = $tls/ca.crt
private_key = $tls/ca.key
default_md = sha256
policy = anything
unique_subject = no
x509_extensions = leaf
[anything]
commonName = supplied
[leaf]
basicConstraints = critical, CA:FALSE
keyUsage = critical, digitalSignature
extendedKeyUsage = serverAuth
subjectAltName = DNS:podinfo.localhost, DNS:localhost
[req]
distinguished_name = name
[name]
[ca_ext]
basicConstraints = critical, CA:TRUE
keyUsage = critical, keyCertSign, cRLSign
EOF
    openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$tls/ca.key" 2>/dev/null
    openssl req -x509 -new -key "$tls/ca.key" -subj '/CN=Reliaburger V02 soak CA' -days 7 \
        -config "$tls/ca.cnf" -extensions ca_ext -out "$tls/ca.crt"
}

# Issue a leaf valid from START to END (epoch seconds) with a new key into DIR.
issue_leaf() {
    local directory=$1 start=$2 end=$3
    mkdir -p "$directory"
    openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$directory/key.pem" 2>/dev/null
    openssl req -new -key "$directory/key.pem" -subj '/CN=podinfo.localhost' -config "$tls/ca.cnf" -out "$directory/csr.pem"
    openssl ca -batch -notext -config "$tls/ca.cnf" -in "$directory/csr.pem" -out "$directory/cert.pem" \
        -startdate "$(check utc-stamp "$start")" -enddate "$(check utc-stamp "$end")" 2>/dev/null
    openssl x509 -noout -serial -in "$directory/cert.pem" | sed 's/^serial=//'
}

# Install a certificate and key as a node's operator ingress pair.
push_pair() {
    local node=$1 cert=$2 key=$3
    { cat "$key"; printf '@@\n'; cat "$cert"; } | gsh "$node" '
        set -e
        umask 077
        mkdir -p /etc/reliaburger/soak-tls
        awk -v key=/etc/reliaburger/soak-tls/ingress.key.new -v cert=/etc/reliaburger/soak-tls/ingress.crt.new \
            '"'"'/^@@$/ {part = 1; next} {print > (part ? cert : key)}'"'"'
        mv /etc/reliaburger/soak-tls/ingress.key.new /etc/reliaburger/soak-tls/ingress.key
        mv /etc/reliaburger/soak-tls/ingress.crt.new /etc/reliaburger/soak-tls/ingress.crt'
}

# Push the current pair to a node that may have missed rotations, and tell
# the checker that's what it must serve. A rotation while every node is down
# still moves `current` on (#1108).
push_current_pair() {
    local node=$1
    push_pair "$node" "$tls/current/cert.pem" "$tls/current/key.pem" || true
    check ingress-expect "$evidence" "${vm[node]}" "$(cat "$tls/current/serial")"
}

served_ingress_serial() {
    gsh "$1" 'echo | timeout 5 openssl s_client -connect 127.0.0.1:443 -servername podinfo.localhost 2>/dev/null | openssl x509 -noout -serial' \
        2>/dev/null | sed -n 's/^serial=//p'
}

# Rotate every live node's operator ingress pair. Every fourth rotation first
# offers an invalid pair (torn or expired), which must be refused while the
# last good pair keeps serving.
rotate_ingress() {
    local now serial previous kind node started served elapsed directory
    now=$(date +%s)
    ingress_rotations=$(( ingress_rotations + 1 ))
    previous=$(cat "$tls/current/serial" 2>/dev/null || true)
    if [ $(( ingress_rotations % 4 )) -eq 0 ] && [ -n "$previous" ]; then
        if [ $(( ingress_rotations % 8 )) -eq 0 ]; then kind=expired; else kind=torn; fi
        directory=$tls/invalid-$ingress_rotations
        if [ "$kind" = expired ]; then
            issue_leaf "$directory" $(( now - 7200 )) $(( now - 3600 )) > /dev/null
            cp "$directory/key.pem" "$directory/offered-key.pem"
        else
            issue_leaf "$directory" $(( now - 60 )) $(( now + 2700 )) > /dev/null
            cp "$tls/current/key.pem" "$directory/offered-key.pem"
        fi
        for node in 1 2 3; do
            [ "${down[node]}" = 0 ] || continue
            push_pair "$node" "$directory/cert.pem" "$directory/offered-key.pem" || true
        done
        sleep 3
        for node in 1 2 3; do
            [ "${down[node]}" = 0 ] || continue
            served=$(served_ingress_serial "$node" || true)
            if [ "$served" = "$previous" ]; then
                event --phase "tls:invalid-$kind" --target "${vm[node]}" --verdict ok --detail "refused; still serving $served"
            else
                event --phase "tls:invalid-$kind" --target "${vm[node]}" --verdict fail --detail "served ${served:-nothing}, expected $previous"
                record_failure "ingress-invalid-pair" "${vm[node]} served ${served:-nothing} after a $kind pair; expected the last good $previous" '' "ingress-invalid-pair|${vm[node]}"
            fi
        done
    fi
    directory=$tls/leaf-$ingress_rotations
    serial=$(issue_leaf "$directory" $(( now - 60 )) $(( now + 2700 )))
    printf '%s\n' "$serial" > "$directory/serial"
    for node in 1 2 3; do
        [ "${down[node]}" = 0 ] || continue
        started=$(date +%s)
        push_pair "$node" "$directory/cert.pem" "$directory/key.pem" || { event --phase tls:reload --target "${vm[node]}" --verdict skipped --detail 'push failed'; continue; }
        check ingress-expect "$evidence" "${vm[node]}" "$serial"
        served=
        while :; do
            served=$(served_ingress_serial "$node" || true)
            elapsed=$(( $(date +%s) - started ))
            if [ "$served" = "$serial" ] || [ "$elapsed" -ge 15 ]; then break; fi
            sleep 1
        done
        if [ "$served" = "$serial" ] && [ "$elapsed" -le 5 ]; then
            check count "$evidence" ingress-reload
            event --phase tls:reload --target "${vm[node]}" --verdict ok --duration "$elapsed" --detail "serving $serial"
        else
            event --phase tls:reload --target "${vm[node]}" --verdict fail --duration "$elapsed" --detail "served ${served:-nothing}"
            record_failure "ingress-reload" "${vm[node]} served ${served:-nothing} ${elapsed} s after the $serial pair landed" '' "ingress-reload|${vm[node]}"
        fi
    done
    rm -rf "$tls/current"
    cp -R "$directory" "$tls/current"
    next_rotation=$(( $(date +%s) + rotation ))
}

# --- configuration --------------------------------------------------------------

leaf_supported=unknown

probe_leaf_lifetime() {
    local node=1 probe=$evidence/config/probe.toml output
    cp "$evidence/config/node-1.orig.toml" "$probe"
    # A half-set ingress pair fails validation right after parsing, so bun
    # exits before it starts anything: an unknown-field error means the key
    # is not supported, the ingress error means the file parsed.
    check toml-set "$probe" security.leaf_lifetime_override_secs=$leaf_lifetime 'ingress.tls_cert="/nonexistent/soak-probe.crt"'
    output=$(gsh_in "$node" < <(printf 'umask 077\ncat > /var/tmp/soak-probe.toml <<"TOML"\n%s\nTOML\ntimeout 20 /usr/local/bin/bun --cluster --runtime runc --config /var/tmp/soak-probe.toml --listen 127.0.0.1:1 2>&1 || true\nrm -f /var/tmp/soak-probe.toml\n' "$(cat "$probe")") || true)
    printf '%s\n' "$output" > "$evidence/config/leaf-probe.log"
    case $output in
        *leaf_lifetime_override_secs*) leaf_supported=no ;;
        *tls_cert/tls_key*) leaf_supported=yes ;;
        *) leaf_supported=unknown ;;
    esac
    say "leaf_lifetime_override_secs on this build: $leaf_supported"
}

wait_node_ready() {
    local node=$1 deadline=$(( $(date +%s) + ${2:-180} ))
    until api_get "$node" /v1/readiness 2>/dev/null | grep -q '"ready":true'; do
        [ "$(date +%s)" -lt "$deadline" ] || return 1
        sleep 3
    done
}

configure_nodes() {
    local node label settings
    soak_ca_init
    mkdir -p "$tls/current"
    printf '%s\n' "$(issue_leaf "$tls/current" $(( $(date +%s) - 60 )) $(( $(date +%s) + 2700 )))" > "$tls/current/serial"
    for node in 1 2 3; do
        gsh "$node" '[ -f /etc/reliaburger/node.toml.pre-soak ] || cp /etc/reliaburger/node.toml /etc/reliaburger/node.toml.pre-soak; cat /etc/reliaburger/node.toml.pre-soak' \
            > "$evidence/config/node-$node.orig.toml"
    done
    probe_leaf_lifetime
    meta deviations+ 'node.toml `[testing] allowed_operations` adds `provision_isolated_workloads` (quickstart allows only inject_workload_faults and alter_node_state), so the catalogue pulse can lease test namespaces'
    meta deviations+ "node.toml \`[testing] allowed_operations\` adds \`saturate_capacity\`, with \`max_node_pressure_cpu_percent = $smoker_pressure_cpu\` and \`max_node_pressure_memory_percent = $smoker_pressure_memory\`, so the Smoker slot can inject node-pressure (quickstart allows none)"
    meta deviations+ 'node.toml `[logs]`/`[metrics]` export to file:///var/lib/reliaburger/soak-export every 60 s with max_storage_mb = 8 (the harness deletes a metrics export 30 minutes after its source has gone), `[storage.snapshots]` every 900 s (compressed: 120 s), retain 4, uploaded to the same directory'
    meta deviations+ 'node.toml `[ingress] tls_cert/tls_key` point at an operator pair from a soak CA, 45-minute leaves rotated by the harness'
    meta deviations+ 'Bun runs with auto/mixed; host jobs opt in to a single pinned BusyBox copy under /var/lib/reliaburger/soak-jobs, mount_isolation=false. The independent verifier listens on each private VM address, TCP 8189, with a separate run token'
    meta deviations+ 'node.toml `[node.labels] soak-volume` = "writer" on node 2 and "redis" on node 3, to pin the volume apps'
    if [ -n "$operator_public" ]; then
        meta deviations+ "node.toml \`[upgrades] external_signing_key\` = a throwaway operator key the harness made for this run (\`$operator_public\`); the soak build's \`.sig\` gets that key's external signature beside the release one (D2)"
    fi
    if [ "$leaf_supported" = yes ]; then
        meta deviations+ "node.toml \`[security] leaf_lifetime_override_secs = $leaf_lifetime\` (D1)"
        meta leaf_lifetime_secs "json:$leaf_lifetime"
    else
        meta notes+ "This build does not accept \`[security] leaf_lifetime_override_secs\` ($leaf_supported); node leaves keep their one-year lifetime and node renewals are not measured"
    fi
    for node in 3 2 1; do
        label=
        [ "$node" -ne 2 ] || label=writer
        [ "$node" -ne 3 ] || label=redis
        cp "$evidence/config/node-$node.orig.toml" "$evidence/config/node-$node.soak.toml"
        settings=(
            'logs.export_path="file:///var/lib/reliaburger/soak-export/logs"'
            logs.export_interval_secs=60
            logs.max_storage_mb=8
            'metrics.export_path="file:///var/lib/reliaburger/soak-export/metrics"'
            metrics.max_storage_mb=8
            "storage.snapshots.interval_secs=$([ "$schedule" = full ] && echo 900 || echo 120)"
            storage.snapshots.retain=4
            'storage.snapshots.upload_url="file:///var/lib/reliaburger/soak-export/snapshots"'
            'testing.allowed_operations=["inject_workload_faults", "alter_node_state", "provision_isolated_workloads", "saturate_capacity"]'
            "testing.max_node_pressure_cpu_percent=$smoker_pressure_cpu"
            "testing.max_node_pressure_memory_percent=$smoker_pressure_memory"
            'ingress.tls_cert="/etc/reliaburger/soak-tls/ingress.crt"'
            'ingress.tls_key="/etc/reliaburger/soak-tls/ingress.key"'
            'process_workloads.allowed_binaries=["/var/lib/reliaburger/soak-jobs/busybox"]'
            process_workloads.mount_isolation=false
        )
        [ -z "$label" ] || settings+=("node.labels.soak-volume=\"$label\"")
        # The day tier pins the Redis client here, so its log tails only
        # ever ask node 1 (#1417).
        if [ "$node" -eq 1 ] && [ "$tier" = day ]; then settings+=('node.labels.soak-logs="client"'); fi
        [ "$leaf_supported" != yes ] || settings+=("security.leaf_lifetime_override_secs=$leaf_lifetime")
        [ -z "$operator_public" ] || settings+=("upgrades.external_signing_key=\"$operator_public\"")
        features_configure "$node"
        check toml-set "$evidence/config/node-$node.soak.toml" "${settings[@]}"
        push_pair "$node" "$tls/current/cert.pem" "$tls/current/key.pem"
        gsh_in "$node" < <(printf 'set -e\numask 077\nmkdir -p /var/lib/reliaburger/soak-export\ncat > /etc/reliaburger/node.toml.new <<"TOML"\n%s\nTOML\nmv /etc/reliaburger/node.toml.new /etc/reliaburger/node.toml\n' "$(cat "$evidence/config/node-$node.soak.toml")")
        gsh_in "$node" <<'GUEST'
set -e
python3 - <<'PYUNIT'
from pathlib import Path
import re
path=Path('/etc/systemd/system/reliaburger.service')
text=path.read_text()
lines=[line for line in text.splitlines() if line.startswith('ExecStart=')]
if len(lines)!=1: raise SystemExit('soak needs one explicit Bun ExecStart')
line=lines[0]
if re.search(r'--runtime(?:=|\s+)(?:auto|mixed)(?=\s|$)',line): pass
elif re.search(r'--runtime(?:=|\s+)runc(?=\s|$)',line):
    text=text.replace(line,re.sub(r'(--runtime(?:=|\s+))runc(?=\s|$)',r'\1mixed',line))
    path.write_text(text)
else: raise SystemExit('soak cannot safely select mixed runtime in Bun unit')
PYUNIT
systemctl daemon-reload
GUEST
        # SIGKILL, not a graceful restart: systemd restarts bun with the new
        # file. A graceful `systemctl restart` currently wedges a node whose
        # retirement it interrupts (see the plan's product findings).
        avoid=$node
        kill_bun "$node"
        wait_node_ready "$node" 180 || setup_fail "${vm[node]} not ready after applying the soak node.toml"
        wait_cluster 300 || setup_fail "cluster not healthy after reconfiguring ${vm[node]}"
        avoid=0
        event --phase configure --target "${vm[node]}" --verdict ok
    done
    check ingress-expect "$evidence" "${vm[1]}" "$(cat "$tls/current/serial")"
    check ingress-expect "$evidence" "${vm[2]}" "$(cat "$tls/current/serial")"
    check ingress-expect "$evidence" "${vm[3]}" "$(cat "$tls/current/serial")"
    next_rotation=$(( $(date +%s) + rotation ))
    wait_labels
}

# The pinned volume apps can't be placed until the cluster sees the labels.
# On the 0.1.0 candidate a restarted node sometimes never republishes its
# node.toml labels; that is a failure row, and one more restart is tried.
# Print the nodes (2, 3) whose soak-volume label the cluster doesn't show yet.
missing_labels() {
    rel --output json nodes > "$evidence/.nodes.json" 2>/dev/null || { if [ "$tier" = day ]; then echo 1 2 3; else echo 2 3; fi; return; }
    python3 - "$evidence/.nodes.json" "${vm[1]}" "${vm[2]}" "${vm[3]}" "$tier" <<'PY'
import json, sys
labels = {node["node_id"]: node.get("labels", {}) for node in json.load(open(sys.argv[1]))}
wanted = [("2", sys.argv[3], "soak-volume", "writer"), ("3", sys.argv[4], "soak-volume", "redis")]
if sys.argv[5] == "day":
    wanted.insert(0, ("1", sys.argv[2], "soak-logs", "client"))
print(" ".join(index for index, name, key, want in wanted if labels.get(name, {}).get(key) != want))
PY
}

wait_labels() {
    local attempt deadline node missing
    for attempt in 1 2; do
        deadline=$(( $(date +%s) + 120 ))
        while [ "$(date +%s)" -lt "$deadline" ]; do
            missing=$(missing_labels)
            [ -n "$missing" ] || return 0
            sleep 5
        done
        [ "$attempt" -eq 1 ] || setup_fail 'the soak-volume node labels never reached the cluster'
        record_failure node-labels "node.toml labels not visible in relish nodes 120 s after the restart: $(tr -d '\n ' < "$evidence/.nodes.json" | head -c 400)"
        for node in $missing; do
            avoid=$node
            kill_bun "$node"
            wait_node_ready "$node" 180 || setup_fail "${vm[node]} not ready after a restart for its labels"
            wait_cluster 300 || setup_fail "cluster not healthy after restarting ${vm[node]} for its labels"
        done
        avoid=0
    done
}

# One leader, three live voters.
# The day tier's claim rests on the scale-out record (2026-10-27), measured on
# three 4 vCPU / 6 GiB nodes. Quickstart makes 2 vCPU / 2 GiB ones, so the day
# resizes each VM, one at a time so the council keeps its quorum: a graceful
# stop, the new size, `relish local start`, then the node and cluster checks
# the power-off fault uses.
day_cpus=4
day_memory_gib=6
# The same record's host jobs ran Ubuntu's static BusyBox, which costs half as
# much per process as the image's; with the image's, the first day run on
# 27 October ran 15,100/s on this rig. So the day runs the record's binary,
# from Ubuntu's archive, with the package and the binary in it both pinned.
day_busybox_version=1:1.36.1-6ubuntu3.1
day_busybox_url=https://ports.ubuntu.com/ubuntu-ports/pool/main/b/busybox/busybox-static_1.36.1-6ubuntu3.1_arm64.deb
day_busybox_deb_sha256=d96535e0402c011e0ee43449799df2f4504d44b842e4f2b3a6cbc845508eaafc
day_busybox_sha256=52151e7f322f926b64049cdaa1410dc3ea6485525e0624b05813791c219ae933
fetch_day_busybox() {
    local deb=$evidence/jobs/busybox-static.deb
    [ -f "$deb" ] || curl -fsSL --max-time 120 -o "$deb" "$day_busybox_url" \
        || setup_fail "could not download $day_busybox_url"
    [ "$(sha256 "$deb")" = "$day_busybox_deb_sha256" ] || setup_fail "$deb does not match its pinned SHA-256"
    meta deviations+ "Host jobs run Ubuntu's busybox-static $day_busybox_version (\`${day_busybox_sha256:0:8}…\`), the scale-out record's binary, instead of the image's"
}
resize_nodes() {
    local node
    for node in 1 2 3; do
        avoid=$node
        down[node]=1
        with_timeout 300 "$limactl" stop "${vm[node]}" > "$evidence/snapshots/resize-$node.log" 2>&1 \
            || setup_fail "could not stop ${vm[node]} to resize it"
        with_timeout 60 "$limactl" edit --tty=false --cpus "$day_cpus" --memory "$day_memory_gib" "${vm[node]}" \
            >> "$evidence/snapshots/resize-$node.log" 2>&1 || setup_fail "could not resize ${vm[node]}"
        power_on "$node" || setup_fail "relish local start failed for ${vm[node]} after resizing it"
        wait_node_ready "$node" 300 || setup_fail "${vm[node]} not ready after resizing"
        wait_cluster 300 || setup_fail "cluster not healthy after resizing ${vm[node]}"
        avoid=0
        event --phase configure --target "${vm[node]}" --verdict ok \
            --detail "resized to $("$limactl" list --format '{{.CPUs}} vCPU {{.Memory}} bytes' "${vm[node]}")"
    done
    meta deviations+ "Each quickstart VM resized from 2 vCPU / 2 GiB to $day_cpus vCPU / $day_memory_gib GiB before configuring, the size the scale-out record measured (maintainer decision, 27 October 2026)"
}

# Ubuntu's daily unattended upgrade restarts services whose packages it
# upgrades: in the 0.2.8 memory run it restarted Bun on two nodes at hour
# 16.7 (#1417). The soak's guests take no upgrades while it runs.
stop_guest_upgrades() {
    local node
    for node in 1 2 3; do
        # Disabled, not only stopped: the day tier's resize restarts the VMs.
        # Only the timers stop here. Stopping unattended-upgrades waits for an
        # upgrade in progress (TimeoutStopSec up to 30 minutes on 24.04), far
        # past gsh's 120 s, so the services are only asked to stop and
        # verify_guest_upgrades_off waits for them. An upgrade is never killed.
        gsh "$node" 'systemctl disable --now apt-daily.timer apt-daily-upgrade.timer; systemctl disable unattended-upgrades.service; systemctl stop --no-block apt-daily.service apt-daily-upgrade.service unattended-upgrades.service' \
            > "$evidence/snapshots/upgrades-$node.log" 2>&1 || setup_fail "could not stop unattended upgrades on ${vm[node]}"
    done
    meta deviations+ "Ubuntu's apt-daily and apt-daily-upgrade timers stopped and disabled in each guest, so unattended upgrades can't restart Bun during the soak (#1417)"
}

# Just before the baseline, after anything that ran apt: every guest must
# show its upgrade timers and services off (inactive, failed or unknown;
# `activating` is a oneshot upgrade still running) and the timers not
# enabled. An upgrade in progress is waited for, up to upgrade_wait_secs;
# then the run fails closed rather than start with one running.
upgrade_wait_secs=1800
upgrade_poll_secs=15
# Wait until every guest shows every upgrade unit off; STAGE names the
# snapshots/upgrades-STAGE-N.txt files. Only the units' own lines are judged
# (stderr goes to a .err beside them), and a unit missing from the answer
# isn't off. Sets upgrade_waited to the seconds it took.
wait_for_guest_upgrades() {
    local stage=$1 node file unit state enabled busy seen started deadline waiting
    local upgrade_units='apt-daily.timer apt-daily-upgrade.timer apt-daily.service apt-daily-upgrade.service unattended-upgrades.service'
    started=$(date +%s)
    deadline=$(( started + upgrade_wait_secs ))
    while :; do
        waiting=
        for node in 1 2 3; do
            file=$evidence/snapshots/upgrades-$stage-$node.txt
            gsh "$node" "for unit in $upgrade_units; do echo \"\$unit \$(systemctl is-active \"\$unit\") \$(systemctl is-enabled \"\$unit\" 2>/dev/null)\"; done" \
                > "$file" 2> "$file.err" || setup_fail "could not read the upgrade units on ${vm[node]}"
            busy= seen=
            while read -r unit state enabled; do
                case " $upgrade_units " in *" $unit "*) seen+=" $unit" ;; *) continue ;; esac
                case $state in inactive|failed|unknown) ;; *) busy+="$unit $state ${enabled:-};" ;; esac
                case $unit in *.timer) [ "$enabled" != enabled ] || busy+="$unit $state $enabled;" ;; esac
            done < "$file"
            for unit in $upgrade_units; do
                case "$seen " in *" $unit "*) ;; *) busy+="$unit unreported;" ;; esac
            done
            [ -z "$busy" ] || waiting+="${vm[node]}: $busy "
        done
        [ -n "$waiting" ] || break
        [ "$(date +%s)" -lt "$deadline" ] \
            || setup_fail "unattended upgrades still active after $(( $(date +%s) - started )) s: $waiting"
        sleep "$upgrade_poll_secs"
    done
    upgrade_waited=$(( $(date +%s) - started ))
}

# The last check, just before the baseline, after anything that ran apt.
verify_guest_upgrades_off() {
    wait_for_guest_upgrades verified
    meta deviations+ "apt-daily, apt-daily-upgrade and unattended-upgrades verified inactive on every node before the baseline, after waiting $upgrade_waited s for any upgrade in progress (snapshots/upgrades-verified-N.txt)"
}

# The malloc points (#1417) call glibc functions inside Bun through gdb,
# which the guest image doesn't ship.
install_gdb() {
    local node version
    for node in 1 2 3; do
        gsh "$node" 'command -v gdb >/dev/null || { DEBIAN_FRONTEND=noninteractive apt-get update -qq >/dev/null && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends gdb >/dev/null; }' \
            > "$evidence/snapshots/gdb-$node.log" 2>&1 || setup_fail "could not install gdb on ${vm[node]}"
        version=$(gsh "$node" 'gdb --version | head -n 1') || setup_fail "gdb does not run on ${vm[node]}"
    done
    meta deviations+ "gdb installed in each guest ($version) for the malloc points: at hours 6, 12, 18 and 24 it attaches to Bun and calls \`malloc_stats()\` and \`malloc_trim(0)\` (#1417); a failure first seen inside an attach window, or up to 180 s after it, is put down to the attach (\`EXCUSE_AFTER\` in malloc_points.py)"
}

# One malloc point: every node that is up, one at a time, so only one Bun
# is stopped at once. Each report is kept in malloc/hour-H/.
malloc_point() {
    local hour=$1 node directory=$evidence/malloc/hour-$1
    mkdir -p "$directory"
    say "malloc point, hour $hour: malloc_stats and malloc_trim(0) in each node's Bun"
    for node in 1 2 3; do
        [ "${down[node]}" = 0 ] || continue
        { printf 'bun_memory_awk=%q\nmalloc_via=gdb\n' "$(cat "$bun_memory_awk")"; cat "$malloc_script"; } \
            | gsh_in "$node" > "$directory/${vm[node]}.txt" 2>&1 || true
        check malloc-point "$evidence" --node "${vm[node]}" --hour "$hour" --report "$directory/${vm[node]}.txt" \
            || event --phase harness-error --target malloc-point --detail "${vm[node]} hour $hour"
    done
}

# A malloc point on one node after a fault, every tier (#2946): Bun takes
# it itself on SIGUSR2, so no debugger and no pause. A slow-disk hold fills
# queues that Bun frees once the disk catches up, and glibc keeps those
# pages until Bun's ten-minute trim; without this, leak-rss judged the
# node on that high-water mark. The report is kept in malloc/after-FAULT/.
malloc_point_after() {
    local node=$1 fault=$2 directory=$evidence/malloc/after-$2
    mkdir -p "$directory"
    say "malloc point after $fault on ${vm[node]}: SIGUSR2 for malloc_stats and malloc_trim(0)"
    [ "$malloc_after_recorded" = true ] || {
        meta deviations+ "after each \`node-slow-fsync\` hold the harness sent the throttled node's Bun SIGUSR2, which prints \`malloc_stats()\` and calls \`malloc_trim(0)\`, before the settle's checks judged its RSS (#2946): \`leak-rss\` there reads Bun's memory after a trim, not glibc's high-water mark (malloc/after-*/, \`malloc.jsonl\`)"
        malloc_after_recorded=true
    }
    { printf 'bun_memory_awk=%q\nmalloc_via=signal\n' "$(cat "$bun_memory_awk")"; cat "$malloc_script"; } \
        | gsh_in "$node" > "$directory/${vm[node]}.txt" 2>&1 || true
    check malloc-point "$evidence" --node "${vm[node]}" --after "$fault" --report "$directory/${vm[node]}.txt" \
        || event --phase harness-error --target malloc-point --detail "${vm[node]} after $fault"
}

wait_cluster() {
    local deadline=$(( $(date +%s) + $1 )) file=$evidence/.nodes.json
    while [ "$(date +%s)" -lt "$deadline" ]; do
        if rel --output json nodes > "$file" 2>/dev/null \
            && [ "$(check nodes-json "$file" council | wc -l)" -eq 3 ] \
            && [ "$(check nodes-json "$file" alive | wc -l)" -eq 3 ] \
            && [ "$(check nodes-json "$file" leader | wc -l)" -eq 1 ]; then
            return 0
        fi
        sleep 5
    done
    return 1
}

generation=0
slo_generation=0
# Whether an apply may carry the job fixtures. Not once the campaign drains,
# nor in the minute before (an apply's schedules commit after its hooks): an
# apply re-registers each cron schedule the drain disabled and runs every
# run_before hook and plain job once more, so a deploy-kill after the drain
# ran job work the campaign never saw (#963). Leaving them out keeps the
# definitions as the drain left them: apply doesn't remove absent jobs.
jobs_applied() {
    [ -f "$evidence/jobs/installed" ] && [ ! -f "$evidence/jobs/stop" ] || return 1
    local stop_at
    stop_at=$(meta_get job_stop_at)
    [ -z "$stop_at" ] || [ $(( $(date +%s) + 60 )) -lt "$stop_at" ]
}

# The soak workloads at the current generations, without the job fixtures,
# and each feature's after them; a feature's SOAK_GENERATION rolls with the
# soak's.
soak_workloads() {
    local manifest
    for manifest in "$workloads_template" $(feature_manifests); do
        sed -e "s/SOAK_GENERATION = \"[0-9]*\"/SOAK_GENERATION = \"$generation\"/" \
            -e "s/SOAK_SLO_GENERATION = \"[0-9]*\"/SOAK_SLO_GENERATION = \"$slo_generation\"/" "$manifest"
    done
    # The day tier's log-store A/B (#1417): a slow, never-queried log source
    # on node 3, and the Redis client pinned to node 1.
    [ "$tier" != day ] || cat "$day_workloads"
}

# The policies go in their own manifest: the API refuses policies in a
# manifest that has jobs, and the job hooks must be applied with the apps
# they hook, so the jobs stay with the apps (#1311). A table is a policy's
# from its `[policy.` header to the next header that isn't one.
write_workloads() {
    soak_workloads | awk -v policies="$evidence/policies.toml" -v rest="$evidence/workloads.toml" \
        '/^\[/ { policy = ($0 ~ /^\[policy\./) } { print > (policy ? policies : rest) }'
    ! jobs_applied || cat "$repository/scripts/release/sustained/soak-jobs.toml" >> "$evidence/workloads.toml"
}

# The SLO rollout's manifest: the soak's apps and namespaces, without the
# policies or the jobs. The API refuses policies in a manifest with jobs, and
# a feature can bring a job (observe's soak-observe-fail), which the policy
# split above keeps with the apps. The policies are in force and unchanged,
# and a job applied again runs again (#963); apply removes nothing a manifest
# leaves out, so both stay as they are.
slo_workloads() {
    soak_workloads | awk '/^\[/ { skip = ($0 ~ /^\[\[?(policy|job)\./) } !skip'
}

# Apply the policies, then the workloads (and the job fixtures with them),
# with both outputs in LOG.
apply_soak_manifests() {
    local log=$1
    rel apply -f "$evidence/policies.toml" > "$log" 2>&1 || return 1
    rel apply -f "$evidence/workloads.toml" >> "$log" 2>&1
}

# The workloads at their current generations with the job fixtures, applied
# again (#1935): no app changes, so nothing rolls, but every run_before hook
# and plain job runs once more and the controller sees it finish. Not once
# the drain is asked for or due within a minute (jobs_applied, #963).
hook_applies=0
hook_apply() {
    jobs_applied || return 0
    hook_applies=$(( hook_applies + 1 ))
    write_workloads
    local log=$evidence/snapshots/hook-apply-$hook_applies.log
    if apply_soak_manifests "$log"; then
        event --phase jobs:hook-apply --verdict ok --detail "apply $hook_applies at generation $generation"
    else
        event --phase jobs:hook-apply --verdict fail --detail "apply $hook_applies failed; see ${log##*/}"
    fi
}

# Every instance in the cluster as a JSON list, one object per instance with
# its node, id, app_name and state. From 0.2.8 `relish status` prints the
# cluster summary instead, and the instance list moved to `relish apps
# --instances` (#1788); the checker's status.json snapshots keep this list.
instances_json() {
    rel --output json apps --instances
}

# The running instances the setup waits for, as APP=COUNT; the day tier adds
# its quiet logger, and each feature its own (feature_NAME_want).
soak_want=(soak-writer=1 soak-redis=1 soak-redis-client=1 soak-spammer=1 soak-identity=3 soak-slo=3 frontend=3 backend=1 redis=1 loadgen=1)

apply_workloads() {
    write_workloads
    rel apply -f "$podinfo" > "$evidence/config/apply-podinfo.log" 2>&1 || fail "applying $podinfo failed"
    apply_soak_manifests "$evidence/config/apply-workloads.log" || fail 'applying the soak workloads failed'
    # The workload file carries a deny, a warn and a default policy (#1311);
    # every later check makes sure they stay in force.
    rel --output json policy list > "$evidence/config/policies.json" 2>&1 || fail 'listing the soak policies failed'
    check policies "$evidence" "$evidence/config/policies.json" || fail 'the soak policies are not all in force'
    local deadline=$(( $(date +%s) + 600 )) file=$evidence/.status.json want=("${soak_want[@]}")
    [ "$tier" != day ] || want+=(soak-quiet=1)
    features_want
    until instances_json > "$file" 2>/dev/null && python3 - "$file" "${want[@]}" <<'PY'
import json, sys
want = {app: int(count) for app, count in (item.split("=", 1) for item in sys.argv[2:])}
running = {}
for instance in json.load(open(sys.argv[1])):
    if instance["state"] == "ready":
        running[instance["app_name"]] = running.get(instance["app_name"], 0) + 1
sys.exit(0 if all(running.get(app, 0) >= n for app, n in want.items()) else 1)
PY
    do
        [ "$(date +%s)" -lt "$deadline" ] || setup_fail 'soak workloads not running after 600 s'
        sleep 10
    done
    features_applied
    event --phase configure --target workloads --verdict ok --detail "generation $generation"
}

# The verifier is independent of Bun and starts before its listener baseline.
prepare_jobs() {
    mkdir -p "$evidence/jobs"
    chmod 700 "$evidence/jobs"
    [ -f "$evidence/jobs/.token" ] || (umask 077; openssl rand -hex 32 > "$evidence/jobs/.token")
    python3 - "$evidence/jobs/nodes.json" "${vm[1]}" "${address[1]}" "${vm[2]}" "${address[2]}" "${vm[3]}" "${address[3]}" <<'PYNODES'
import json,sys
json.dump([dict(name=n,address=a) for n,a in zip(sys.argv[2::2],sys.argv[3::2])],open(sys.argv[1],'w'))
PYNODES
    local node busybox_sha256= busybox_deb=
    if [ "$tier" = day ]; then
        fetch_day_busybox
        busybox_sha256=$day_busybox_sha256
        busybox_deb=$evidence/jobs/busybox-static.deb
    fi
    for node in 1 2 3; do
        with_timeout 30 "$limactl" copy "$job_controller" "$job_inventory" $busybox_deb "${vm[node]}:/var/tmp/" > /dev/null
        gsh_in "$node" "${address[node]}" < <(printf 'set -e
umask 077
root=/var/lib/reliaburger/soak-jobs
mkdir -p "$root"
chmod 700 "$root"
install -m 600 /var/tmp/job_soak.py /var/tmp/job_soak_inventory.py "$root/"
cat > "$root/.token" <<"TOKEN"
%s
TOKEN
busybox_sha256=%s
' "$(cat "$evidence/jobs/.token")" "$busybox_sha256"; cat <<'GUEST'
if [ -n "$busybox_sha256" ]; then
dpkg-deb --fsys-tarfile /var/tmp/busybox-static.deb | tar -xO ./usr/bin/busybox > "$root/busybox"
rm -f /var/tmp/busybox-static.deb
[ "$(sha256sum "$root/busybox" | cut -d" " -f1)" = "$busybox_sha256" ]
chmod 755 "$root/busybox"
else
# Identity replicas have already pulled the pinned image on all three nodes.
# Copy that exact image binary; never install an unrelated host BusyBox build.
python3 - <<'PYBOX'
from pathlib import Path
import shutil,hashlib
root=Path('/var/lib/reliaburger/images/rootfs/public.ecr.aws/docker/library/busybox/sha256%3A9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028')
files=sorted(root.glob('gen-*/bin/busybox'))
if not files or len({hashlib.sha256(file.read_bytes()).hexdigest() for file in files})!=1:
    raise SystemExit('pinned BusyBox rootfs is missing or has inconsistent binary copies')
shutil.copyfile(files[0],'/var/lib/reliaburger/soak-jobs/busybox')
Path('/var/lib/reliaburger/soak-jobs/busybox').chmod(0o755)
PYBOX
fi
cat > /etc/systemd/system/reliaburger-soak-audit.service <<UNIT
[Unit]
Description=Independent release job effect verifier
After=network-online.target
Before=reliaburger.service
[Service]
ExecStart=/usr/bin/python3 /var/lib/reliaburger/soak-jobs/job_soak.py serve --database /var/lib/reliaburger/soak-jobs/effects.sqlite --token-file /var/lib/reliaburger/soak-jobs/.token --address $1
Restart=on-failure
RestartSec=1
UMask=0077
MemoryMax=64M
TasksMax=40
[Install]
WantedBy=multi-user.target
UNIT
systemctl daemon-reload
systemctl enable --now reliaburger-soak-audit.service >/dev/null
/var/lib/reliaburger/soak-jobs/busybox true
GUEST
        ) || setup_fail "job verifier or pinned host executable setup failed on ${vm[node]}"
    done
    touch "$evidence/jobs/installed"
}

start_jobs() {
    local load=(--load "$job_load")
    [ -z "$target_rate" ] || load+=(--target-rate "$target_rate")
    # The controller writes jobs/exit-status as it exits; finish() reads that.
    rm -f "$evidence/jobs/exit-status"
    python3 "$job_controller" run --evidence "$evidence" --api-port "$api_port" --ca "$ca" --limactl "$limactl" "${load[@]}" > "$evidence/jobs/controller.log" 2>&1 &
    jobs_pid=$!
}
# --- council history (#1399) ----------------------------------------------------
# A client takes, renews, reads and releases test leases through every node for
# the whole soak and records each operation; once the soak is over the history
# is checked for linearizability. The day tier has no faults to check it under.
start_council_history() {
    [ "$tier" != day ] || return 0
    python3 "$history_client" run --history "$evidence/council-history.jsonl" --ca "$ca" \
        --token-file "$evidence/.token" --clients "$history_clients" \
        --node "${vm[1]}=$api_port" --node "${vm[2]}=$(( api_port + 1 ))" --node "${vm[3]}=$(( api_port + 2 ))" \
        >> "$evidence/council-history.log" 2>&1 &
    history_pid=$!
    meta council_history json:true
}
# SIGTERM: each client finishes its operation and releases its lease.
stop_council_history() {
    [ -n "$history_pid" ] || return 0
    kill -TERM "$history_pid" 2>/dev/null || true
    local until=$(( $(date +%s) + 90 ))
    while kill -0 "$history_pid" 2>/dev/null && [ "$(date +%s)" -lt "$until" ]; do sleep 1; done
    kill -KILL "$history_pid" 2>/dev/null || true
    history_pid=
}
check_council_history() {
    [ -f "$evidence/council-history.jsonl" ] || return 0
    local result=0
    python3 "$linearizability" check "$evidence/council-history.jsonl" --out "$evidence/council-history-check.json" \
        > /dev/null || result=$?
    case $result in
        0) event --phase council-history --verdict ok ;;
        # A fast or final tier with no linearizability coverage isn't green (#1437).
        3) if [ "$tier" = fast ] || [ "$tier" = final ]; then
               event --phase council-history --verdict fail --detail 'search over budget; see council-history-check.json'
               record_failure linearizability 'the council history check was inconclusive (search over budget); see council-history-check.json'
           else
               event --phase council-history --verdict inconclusive --detail 'search over budget; see council-history-check.json'
           fi ;;
        *) event --phase council-history --verdict fail
           record_failure linearizability 'the council history is not linearizable; see council-history-check.json' ;;
    esac
}

# The controller allows the drain 110 s once it sees job_stop_at; give it that
# and its last requests before the heavy check and teardown.
wait_for_job_drain() {
    local until=$(( $(date +%s) + 150 ))
    while [ ! -s "$evidence/jobs/exit-status" ] && [ "$(date +%s)" -lt "$until" ]; do sleep 2; done
}
# job_mark_fault NODE LABEL [wait]: record the job runs active on NODE as a
# fault strikes it. With `wait`, a fault of a kind the coverage gate owes
# (power-off, either bun kill, a node fault) is held, up to the controller's
# OVERLAP_WAIT_SECS, until a run of every mode is active on NODE (#2105):
# whether one is at the instant of the fault is chance, and 0.3.0 candidate
# 4's fast tier failed on it. A wait that runs out is recorded, and the fault
# goes ahead.
job_mark_fault() {
    [ -n "${jobs_pid:-}" ] || return 0
    local result=0 missing
    missing=$(python3 "$job_controller" mark "$evidence/jobs" "${vm[$1]}" "$2" ${3:+--wait}) || result=$?
    case $result in
        0) ;;
        3) event --phase job-overlap --target "${vm[$1]}" --verdict missing --detail "$2: no active run of $missing" ;;
        *) event --phase harness-error --target jobs --detail 'could not record active fault overlap' ;;
    esac
}

# --- evidence collection ---------------------------------------------------------

# Everything one guest reports in a single shell: leak inventory, served
# certificates, exporter source/destination and snapshot archives.
guest_report() {
    # Bun's memory by kind (#1417) is one awk pass over its smaps; the
    # program travels inside the report, quoted for `bash -s`.
    printf 'bun_memory_awk=%q\n' "$(cat "$bun_memory_awk")"
    cat <<'GUEST'
section() { printf '@@ %s\n' "$1"; }
section inventory
pid=$(systemctl show -p MainPID --value reliaburger.service)
echo "boot $(cat /proc/sys/kernel/random/boot_id)"
echo "nrestarts $(systemctl show -p NRestarts --value reliaburger.service)"
echo "bun_pid $pid"
if [ "${pid:-0}" -gt 0 ]; then
    echo "bun_fd $(ls /proc/"$pid"/fd | wc -l)"
    echo "bun_rss_kb $(awk '/^VmRSS/ {print $2}' /proc/"$pid"/status)"
    # Heap and other private memory against mapped files (#1417).
    echo "bun_rss_anon_kb $(awk '/^RssAnon/ {print $2}' /proc/"$pid"/status)"
    echo "bun_rss_file_kb $(awk '/^RssFile/ {print $2}' /proc/"$pid"/status)"
    # Heap, glibc thread arenas, thread stacks, other anonymous and
    # file-backed memory, and the largest anonymous mappings: bun_mem_* lines.
    awk "$bun_memory_awk" /proc/"$pid"/status /proc/"$pid"/smaps_rollup /proc/"$pid"/smaps 2>/dev/null || true
    # utime + stime: fields 14 and 15, counted after comm's closing parenthesis.
    echo "bun_cpu_ticks $(sed 's/.*) //' /proc/"$pid"/stat | awk '{print $12 + $13}')"
    echo "clk_tck $(getconf CLK_TCK)"
    # exec keeps the pid, but the kernel hands the new image a fresh
    # auxiliary vector whose addresses ASLR randomises: its checksum tells a
    # self-upgrade's exec apart from the process it replaced.
    echo "bun_image $(cksum < /proc/"$pid"/auxv | cut -d' ' -f1)"
fi
if [ -f /var/lib/reliaburger/soak-jobs/job_soak_inventory.py ]; then
    python3 /var/lib/reliaburger/soak-jobs/job_soak_inventory.py
else
    runc --root /var/lib/reliaburger/data/instances/runc/state list -q 2>/dev/null | sed 's/^/runc /'
    ls /run/netns 2>/dev/null | sed 's/^/netns /'
    ip -o link show type veth | awk -F': ' '{split($2, name, "@"); print "veth " name[1]}'
    find /sys/fs/cgroup/reliaburger -mindepth 3 -maxdepth 3 -type d 2>/dev/null | sed 's|^/sys/fs/cgroup/reliaburger/|cgroup |'
    leases=/var/lib/reliaburger/data/instances/runc/bundles/.network-leases.json
    [ ! -f "$leases" ] || python3 -c 'import json, sys; [print("lease", key) for key in json.load(open(sys.argv[1])).get("allocations", {})]' "$leases"
fi
find /sys/fs/bpf -mindepth 1 2>/dev/null | sed 's|^/sys/fs/bpf/|bpf |'
# Executor helpers' own CPU, outside the commands they run (M8).
find /sys/fs/cgroup/reliaburger -mindepth 4 -maxdepth 4 -type d -name helper -path '*/executor-*' 2>/dev/null \
    | while read -r group; do
        echo "executor_cpu ${group#/sys/fs/cgroup/reliaburger/} $(awk '/^usage_usec/ {print $2}' "$group/cpu.stat" 2>/dev/null)"
    done
ss -ltnH | awk '{print "listen " $4}'
for directory in data images logs metrics volumes soak-export; do
    echo "disk $directory $(du -sk /var/lib/reliaburger/$directory 2>/dev/null | cut -f1)"
done
# A log tail lists every Parquet file in the store (#1417).
echo "log_files $(find /var/lib/reliaburger/logs/parquet -maxdepth 1 -name '*.parquet' -type f 2>/dev/null | wc -l | tr -d ' ')"
echo "panics $(journalctl -u reliaburger --no-pager -q --cursor-file=/var/tmp/soak-journal.cursor 2>/dev/null | grep -c 'panicked at')"
# One clock source (#608): Lima's guest agent owns the clock, and every step
# it takes since the last report is counted.
echo "timesyncd $(systemctl is-active systemd-timesyncd.service 2>/dev/null)"
echo "chrony $(systemctl is-active chrony.service 2>/dev/null)"
echo "clock_steps $(journalctl -u lima-guestagent --no-pager -q --cursor-file=/var/tmp/soak-clock.cursor 2>/dev/null | grep -c 'SyncTime: system time synchronized')"
# The agent loop stall watchdog's snapshots since the last report (#1707);
# the checker cuts the blocks out and keeps them in loop-stalls.jsonl.
section loop_stalls
journalctl -u reliaburger --no-pager -q --cursor-file=/var/tmp/soak-stall.cursor 2>/dev/null \
    | grep -F -e 'agent loop stalled' -e 'bun:   ' -e 'bun: end of thread snapshot' | head -n 5000
section ingress
echo | timeout 5 openssl s_client -connect 127.0.0.1:443 -servername podinfo.localhost 2>/dev/null | openssl x509 -noout -serial -enddate 2>/dev/null
section api
echo | timeout 5 openssl s_client -connect 127.0.0.1:9117 2>/dev/null | openssl x509 -noout -serial -enddate 2>/dev/null
section export
for kind in logs metrics; do
    # A soak feature that exports this kind elsewhere checks it itself
    # (features/s3.sh: node 1's logs go to an S3 bucket).
    [ ! -e "/var/lib/reliaburger/soak-export/$kind.elsewhere" ] || continue
    source=/var/lib/reliaburger/$kind
    [ "$kind" = metrics ] || source=$source/parquet
    find "$source" -maxdepth 1 -name '*.parquet' -type f 2>/dev/null | while read -r file; do
        echo "src $kind ${file##*/} $(sha256sum "$file" | cut -d' ' -f1)"
    done
    destination=/var/lib/reliaburger/soak-export/$kind
    verified=$destination/.soak-verified
    find "$destination" -mindepth 2 -maxdepth 2 -name '*.parquet' -type f 2>/dev/null | while read -r file; do
        name=${file#"$destination"/}
        if grep -qxF "$name" "$verified" 2>/dev/null; then
            echo "dest $kind $name verified"
        else
            digest=$(sha256sum "$file" | cut -d' ' -f1)
            echo "dest $kind $name $digest"
            case ${file##*/} in "$digest"-*) echo "$name" >> "$verified" ;; esac
        fi
    done
done
GUEST
    # Once listed, metrics exports whose source left 30 minutes ago go
    # (#1418): the destination used to keep about 600 MiB a node a day.
    printf "python3 - /var/lib/reliaburger/metrics /var/lib/reliaburger/soak-export/metrics <<'RETENTION' || true\n"
    cat "$export_retention"
    printf 'RETENTION\n'
    cat <<'GUEST'
# Whether this node can snapshot into the directory listed below: its
# volumes' filesystem, its upload_url's scheme and how many managed volumes
# it holds (sustained_check.py's snapshot-none exempts all but `btrfs file N`
# with N above 0). Anything it can't read prints no line at all, which holds
# the node to the check: a failure here must never exempt a node.
python3 - <<'SNAPSHOTS' 2>/dev/null || true
import os, subprocess, sys, tomllib
with open("/etc/reliaburger/node.toml", "rb") as handle:
    config = tomllib.load(handle)
storage = config.get("storage") or {}
volumes = storage.get("volumes") or "/var/lib/reliaburger/volumes"
url = str((storage.get("snapshots") or {}).get("upload_url") or "")
path = volumes
while not os.path.exists(path) and path != "/":
    path = os.path.dirname(path)
kind = subprocess.run(["stat", "-f", "-c", "%T", path], capture_output=True, text=True, check=True).stdout.strip()
if not kind or not kind.replace("/", "").isalnum():
    sys.exit(1)
count = 0
for root, directories, files in os.walk(volumes):
    count += sum(1 for name in files if name.endswith(".volume.json"))
    if root.count(os.sep) - volumes.rstrip(os.sep).count(os.sep) >= 2:
        directories[:] = []
print("snapshots", kind, url.split("://", 1)[0] if "://" in url else "none", count)
SNAPSHOTS
# Archives are sealed from 0.4.2 (#2115), so the guest can't unzip one
# without the master key. Each is named by the SHA-256 of its bytes: whole
# means it starts with the seal's magic and hashes to its own name.
find /var/lib/reliaburger/soak-export/snapshots -name '*.tar.gz.sealed' -type f 2>/dev/null | while read -r file; do
    want=${file##*/sha256-}; want=${want%.tar.gz.sealed}
    if [ "$(head -c 8 "$file" 2>/dev/null)" = RBVOLARC ] \
        && [ "$(sha256sum "$file" 2>/dev/null | cut -d' ' -f1)" = "$want" ]; then state=ok; else state=bad; fi
    echo "snap ${file#/var/lib/reliaburger/soak-export/snapshots/} $state"
done
GUEST
}

# Guest memory, the guest agent and kernel OOM reports (#985). Heavy checks
# read the kernel messages since the last heavy check; failure bundles the
# last half hour.
memory_report() { gsh_in "$1" "$2" < "$guest_memory" 2>/dev/null; }

split_report() {
    local directory=$1 name=$2
    awk -v directory="$directory" -v name="$name" '
        /^@@ / {file = directory "/" $2 "-" name ".txt"; next}
        file {print > file}'
}

snapshot_count=0
snapshot_dir=
snapshot_started=
new_snapshot() {
    snapshot_count=$(( snapshot_count + 1 ))
    snapshot_dir=$evidence/snapshots/$(date -u +%Y%m%dT%H%M%S)-$1-$snapshot_count
    snapshot_started=$(date +%s)
    mkdir -p "$snapshot_dir"
    printf '{"ts": %s, "kind": "%s", "slot": "%s"}\n' "$snapshot_started" "$1" "${current_slot:-}" > "$snapshot_dir/meta.json"
}
# The guests are asked after the snapshot starts, so their own timestamps are
# later than meta.json's ts. Recording when collection ended lets the checker
# accept exactly the evidence taken in between.
finish_snapshot() {
    printf '{"ts": %s, "kind": "%s", "slot": "%s", "collected": %s}\n' \
        "$snapshot_started" "$1" "${current_slot:-}" "$(date +%s)" > "$snapshot_dir/meta.json"
}

collect_light() {
    local directory=$1
    if [ -f "$evidence/jobs/snapshot.json" ]; then
        cp "$evidence/jobs/snapshot.json" "$directory/jobs.json"
    fi
    curl -s -o /dev/null -w '%{http_code} %{time_total}\n' --max-time 5 -H 'Host: podinfo.localhost' \
        "http://127.0.0.1:$ingress_port/" > "$directory/http.txt" 2>/dev/null || true
    probe_forwards "$directory"
    [ -n "$window_label" ] || slo_reads "$directory"
    log_tails "$directory"
    resume_records "$directory"
}

# The writer's and the Redis client's last lines: their newest ACK and INCR.
log_tails() {
    local directory=$1
    if [ "$tier" = day ]; then
        # `relish logs` fans out to every node, so every store would be
        # queried; the day tier asks only the node holding the lines, and
        # node 3's store is never read (#1417).
        log_tail 2 soak-writer > "$directory/writer-log.txt" 2>&1 || true
        log_tail 1 soak-redis-client > "$directory/redis-log.txt" 2>&1 || true
    else
        rel logs soak-writer --tail 20 > "$directory/writer-log.txt" 2>&1 || true
        rel logs soak-redis-client --tail 20 > "$directory/redis-log.txt" 2>&1 || true
    fi
}

# Where each writer start resumed (/data/resumes on node 2), the counter each
# Redis client start found (soak:starts) and every step back the client saw
# (soak:regressions), both in Redis on node 3. Always read after log_tails:
# the checker holds a start these records don't show yet to every value the
# tails showed, so the tails must come first.
resume_records() {
    local directory=$1
    [ "${down[2]}" = 1 ] || rel_on 2 exec soak-writer cat /data/resumes \
        > "$directory/writer-resumes.txt" 2>/dev/null || rm -f "$directory/writer-resumes.txt"
    [ "${down[3]}" = 1 ] || rel_on 3 exec soak-redis redis-cli LRANGE soak:starts 0 -1 \
        > "$directory/redis-starts.txt" 2>/dev/null || rm -f "$directory/redis-starts.txt"
    [ "${down[3]}" = 1 ] || rel_on 3 exec soak-redis redis-cli LRANGE soak:regressions 0 -1 \
        > "$directory/redis-regressions.txt" 2>/dev/null || rm -f "$directory/redis-regressions.txt"
}

# Just before a power cut, the tails and records as they stand, so a start
# after the cut must resume at or past what was acknowledged just before it,
# not at the last check (up to 30 s and 300 writer lines earlier). Bounded
# tighter than other calls: it holds up the cut.
resume_cut_mark() {
    local directory
    directory=$evidence/snapshots/power-cut-mark-$(date +%s)
    mkdir -p "$directory"
    rel_budget=30 log_tails "$directory"
    rel_budget=30 resume_records "$directory"
    check resume-mark "$evidence" "$directory" 2>> "$evidence/harness-errors.log" || true
}

# The last 20 lines of APP from one node's own log store, through that
# node's per-node query (the endpoint a cross-node query fans out to), as
# `[instance] line`.
log_tail() {
    local node=$1 app=$2
    api_get "$node" "/v1/logs/entries/$app/default?tail=20" | check log-lines
}

# Every forwarded port (each node's API, node 1's ingress and registry),
# asked from the host, and from inside the guest when the host gets no
# answer. Every check runs it, so it follows each reboot, power-off, upgrade
# exec and Bun restart. A port the guest serves but the host can't reach is
# one `host-forward` failure, and the checks through it are excused rather
# than timing out settle after settle (#987).
probe_forwards() {
    local directory=$1 node down_nodes=()
    for node in 1 2 3; do [ "${down[node]}" = 0 ] || down_nodes+=(--down "$node"); done
    check forwards "$directory" --limactl "$limactl" --api-port "$api_port" --ingress-port "$ingress_port" \
        --registry-port "$registry_port" --node "${vm[1]}" --node "${vm[2]}" --node "${vm[3]}" \
        ${down_nodes[@]+"${down_nodes[@]}"} 2>> "$evidence/harness-errors.log" || true
}

# The latency SLOs' API reads (#1400): `relish status` and `relish nodes`
# on every node that is up, timed from the host. Never inside a fault
# window; the checker also drops a node whose forward the check above found
# cut.
slo_reads() {
    local directory=$1 node down_nodes=()
    for node in 1 2 3; do [ "${down[node]}" = 0 ] || down_nodes+=(--down "$node"); done
    slo api-latency "$directory" --api-port "$api_port" --ca "$ca" --auth-header "$evidence/.auth-header" \
        --node "${vm[1]}" --node "${vm[2]}" --node "${vm[3]}" ${down_nodes[@]+"${down_nodes[@]}"} \
        2>> "$evidence/harness-errors.log" || true
}

# Lima truncates a VM's host-agent log (ha.stderr.log, where forwarding
# errors land) when the VM starts again, so keep a copy before every stop
# and at the end (#987).
keep_host_logs() {
    local reason=$1; shift
    [ -n "${LIMA_HOME:-}" ] || return 0
    local node names=()
    for node in "$@"; do names+=("${vm[node]}"); done
    check keep-host-logs "$evidence" --lima-home "$LIMA_HOME" --reason "$reason" "${names[@]}" \
        2>> "$evidence/harness-errors.log" || true
}

# settle: what recovery needs; heavy: everything.
collect() {
    local kind=$1 directory=$2 node exit_code=0
    collect_light "$directory"
    rel --output json wtf > "$directory/wtf.json" 2>"$directory/wtf.err" || exit_code=$?
    echo "$exit_code" > "$directory/wtf.exit"
    rel --output json nodes > "$directory/nodes.json" 2>/dev/null || rm -f "$directory/nodes.json"
    instances_json > "$directory/status.json" 2>/dev/null || rm -f "$directory/status.json"
    # The soak workload's policies must survive every fault (#1311).
    rel --output json policy list > "$directory/policies.json" 2>/dev/null || rm -f "$directory/policies.json"
    for node in 1 2 3; do
        [ "${down[node]}" = 0 ] || continue
        # The agent loop's turn histogram, newest samples last: the checker
        # fails the tier on any turn over the 1 s budget (#351).
        api_get "$node" "/v1/metrics?name=bun_agent_loop_turn_seconds_bucket&start=$(( $(date +%s) - 900 ))" \
            > "$directory/turns-${vm[node]}.json" 2>/dev/null || rm -f "$directory/turns-${vm[node]}.json"
        if [ "$kind" = heavy ]; then
            api_get "$node" /v1/diagnostics > "$directory/diagnostics-${vm[node]}.json" 2>/dev/null || true
            guest_report | gsh_in "$node" 2>/dev/null | split_report "$directory" "${vm[node]}" || true
            memory_report "$node" cursor > "$directory/memory-${vm[node]}.txt" || true
            node_exec "$node" soak-identity default 'cat /run/reliaburger/identity/cert.pem' 2>/dev/null \
                | openssl x509 -noout -serial -enddate > "$directory/identity-${vm[node]}.txt" 2>/dev/null || true
        else
            guest_report | sed '/^section ingress/,$d' | gsh_in "$node" 2>/dev/null | split_report "$directory" "${vm[node]}" || true
        fi
    done
    # The instance list again, now the inventories are in: one read before
    # them misses an instance placed while they were read, and the checker
    # took its runc, netns and lease for leaks (#2925). The checker accepts
    # an owner from either list.
    instances_json > "$directory/status-after.json" 2>/dev/null || rm -f "$directory/status-after.json"
    if [ "$kind" = heavy ]; then
        # The writer's volume lives on node 2; exec reaches the local instance.
        # One pass over the whole file: the first line out of place, then
        # which values are missing or repeated. The old check's `exit` ran
        # END with NR at the bad line, so one repeated line read as a file
        # truncated there (V02, 28 Sep 2026).
        [ "${down[2]}" = 1 ] || rel_on 2 exec soak-writer awk '$0 != NR && bad == "" { bad = NR ": " $0 } { if (count[$0]++ == 1) { dups++; if (first_dup == "") first_dup = $0 } if ($0 + 0 > max) max = $0 + 0 } END { if (bad != "") print "BAD " bad; missing = 0; for (i = 1; i <= max; i++) if (!(i in count)) { if (!missing) first_missing = i; missing++ } if (dups) print "DUP " dups " first " first_dup; if (missing) print "MISSING " missing " first " first_missing; print "MAX " max + 0; print "LAST " NR }' /data/seq \
            > "$directory/writer-file.txt" 2>/dev/null || rm -f "$directory/writer-file.txt"
        [ "${down[1]}" = 1 ] || registry verify > "$directory/registry.json" 2>/dev/null || true
    fi
    features_collect "$directory" "$kind"
}

registry() {
    check registry "$evidence" "$1" --port "$registry_port" --server-name "${vm[1]}" --ca "$ca" \
        --token-file "$evidence/.token" "${@:2}"
}

failure_count=0
# record_failure CHECK DETAIL [SNAPSHOT] [KEY] [TEST_REPORT]
# Bundle the evidence for a failed check, straight away: every caller runs
# it before its own cleanup (fault clear, settle). A `relish test` cleans up
# its cases inside the run, so TEST_REPORT names its JSON report, whose
# failing cases carry the state captured before their leases were released;
# the bundle keeps that state and its journals reach back to the case's
# start rather than 15 minutes before the run ended (#2131).
record_failure() {
    local check_name=$1 detail=$2 snapshot=${3:-} key=${4:-} report=${5:-} directory node captured= since=-15min
    # A keyed failure that keeps recurring gets one bundle per half hour.
    if [ -n "$key" ] && check seen "$evidence" "$key"; then
        event --phase failure --target "$check_name" --verdict repeat --detail "$detail"
        return 0
    fi
    # A new check on probation (DISPOSITION probation) is recorded and fails nothing.
    local disposition=${6:-open}
    failure_count=$(( $(find "$evidence/failures" -mindepth 1 -maxdepth 1 -type d | wc -l) + 1 ))
    directory=$evidence/failures/$failure_count
    mkdir -p "$directory"
    if [ -n "$report" ]; then
        cp "$report" "$directory/test-report.json" 2>/dev/null || true
        read -r captured since <<<"$(check test-states "$report" "$directory/captured-state.json" 2>/dev/null)" || true
        since=${since:--15min}
    fi
    python3 - "$directory/summary.json" "$check_name" "$detail" "${current_slot:-}" "${snapshot:-}" "$captured" "$disposition" <<'PY'
import json, sys, time
path, check, detail, slot, snapshot, captured, disposition = sys.argv[1:]
summary = {"ts": int(time.time()), "check": check, "detail": detail, "slot": slot, "snapshot": snapshot,
           "class": "unclassified", "cause": "open", "action": "open", "disposition": "open"}
if disposition == "probation":
    summary.update({"class": "probation", "action": "recorded on probation", "disposition": "probation"})
if captured:
    summary["captured"] = captured
json.dump(summary, open(path, "w"), indent=1)
PY
    [ -z "$snapshot" ] || cp -R "$snapshot" "$directory/snapshot"
    for node in 1 2 3; do
        [ "${down[node]}" = 0 ] || continue
        gsh "$node" "journalctl -u reliaburger --since '$since' --no-pager" > "$directory/journal-${vm[node]}.txt" 2>&1 || true
        # The stall watchdog's thread snapshots, cut out of that journal (#1707).
        check loop-stalls "$directory/journal-${vm[node]}.txt" > "$directory/loop-stalls-${vm[node]}.txt" 2>/dev/null || true
        [ -s "$directory/loop-stalls-${vm[node]}.txt" ] || rm -f "$directory/loop-stalls-${vm[node]}.txt"
        api_get "$node" /v1/diagnostics > "$directory/diagnostics-${vm[node]}.json" 2>/dev/null || true
        memory_report "$node" recent > "$directory/memory-${vm[node]}.txt" || true
    done
    instances_json > "$directory/status.json" 2>&1 || true
    rel --output json wtf > "$directory/wtf.json" 2>&1 || true
    cp "$evidence/state.json" "$directory/state.json" 2>/dev/null || true
    printf 'slot %s\nwindow %s\ndown %s %s %s\n' "${current_slot:-}" "${window_label:-}" "${down[1]}" "${down[2]}" "${down[3]}" > "$directory/context.txt"
    event --phase failure --target "$check_name" --verdict fail --detail "$detail"
    say "FAILURE $failure_count: $check_name: $detail${captured:+; state at failure: failures/$failure_count/$captured}"
}

# A cluster that can't be set up can't be soaked: bundle the evidence and stop.
setup_fail() {
    record_failure setup "$1" "${last_snapshot:-}"
    fail "$1"
}

# Collect and evaluate one snapshot; failures get a bundle. Returns 0 when the
# cluster looks settled, 1 otherwise.
observe() {
    local kind=$1 directory result=0 output
    new_snapshot "$kind"
    directory=$snapshot_dir
    if [ "$kind" = light ]; then collect_light "$directory"; else collect "$kind" "$directory"; fi
    finish_snapshot "$kind"
    output=$(check evaluate "$evidence" "$directory") || result=$?
    [ -z "$output" ] || printf '%s\n' "$output" > "$directory/findings.txt"
    if [ "$result" -eq 1 ]; then
        record_failure "$kind-check" "$(grep '^fail' <<<"$output" | head -n 5 | tr '\n' ';')" "$directory"
    fi
    last_snapshot=$directory
    [ "$result" -eq 0 ]
}

# --- slots --------------------------------------------------------------------

window_label=
next_light=0
next_heavy=$(( $(date +%s) + heavy_every ))
next_slo=$(( $(date +%s) + slo_every ))
next_hook=$(( $(date +%s) + hook_every ))
next_rotation=$(( $(date +%s) + rotation ))
open_window() { window_label=$1; check window "$evidence" open "$1" --down "${2:-0}" ${3:+--node "$3"}; }
close_window() { check window "$evidence" "${1:-close}"; window_label=; }

# settle (sustained/power.sh) waits for two consecutive clean checks after a
# fault. Heavy checks and rotations keep their cadence through long settles.
settle_probe() {
    local kind=settle
    if [ "$(date +%s)" -ge "$next_heavy" ]; then
        kind=heavy
        next_heavy=$(( $(date +%s) + heavy_every ))
    fi
    observe "$kind"
}
settle_between() {
    if [ "$(date +%s)" -ge "$next_rotation" ]; then
        run_slot rotate_ingress
        next_rotation=$(( $(date +%s) + rotation ))
    fi
}
settle_timed_out() {
    local label=$1 deadline=$2 elapsed=$3
    close_window close
    event --phase "$label" --verdict fail --settle-seconds "$elapsed" --detail "not settled within $deadline s"
    record_failure settle "$label did not settle within $deadline s" "${last_snapshot:-}" '' '' "${4:-open}"
}
settle_succeeded() {
    local label=$1 seconds=$2
    close_window settled
    event --phase "$label" --verdict settled --settle-seconds "$seconds"
    say "$label settled in $seconds s"
}

# Every choice comes from the run's seed and is logged as a `choice` event
# (#1062): random_between WHAT LOW HIGH.
random_between() { check choose "$evidence" "$1" "$2" "$3"; }

current_leader() {
    rel --output json nodes > "$evidence/.nodes.json" 2>/dev/null || return 1
    node_index "$(check nodes-json "$evidence/.nodes.json" leader | head -n 1)"
}
random_follower() {
    local leader candidates=() i
    leader=$(current_leader) || leader=0
    for i in 1 2 3; do [ "$i" = "$leader" ] || [ "${down[i]}" = 1 ] || candidates+=("$i"); done
    echo "${candidates[$(random_between follower 0 $(( ${#candidates[@]} - 1 )))]}"
}

# Bun's main pid on a node, to show a kill replaced the process.
main_pid() { gsh "$1" 'systemctl show -p MainPID --value reliaburger.service' 2>/dev/null || echo '?'; }

slot_bun_kill() {
    local role=$1 node before
    if [ "$role" = leader ]; then node=$(current_leader) || node=1; else node=$(random_follower); fi
    say "fault: SIGKILL bun on the $role ${vm[node]}"
    open_window "bun-kill-$role"
    avoid=$node
    before=$(main_pid "$node")
    kill_bun "$node"
    event --phase "fault:bun-kill-$role" --target "${vm[node]}" --command 'kill -9 MainPID'
    settle "fault:bun-kill-$role" 300 || true
    event --phase "effect:bun-kill-$role" --target "${vm[node]}" --detail "MainPID $before -> $(main_pid "$node")"
    avoid=0
}

slot_deploy_kill() {
    local node offset before
    generation=$(( generation + 1 ))
    meta generation "$generation"
    write_workloads
    node=$(random_between deploy-kill-node 1 3)
    offset=$(random_between deploy-kill-offset 0 "$kill_offset")
    say "fault: rolling deploy (generation $generation), SIGKILL bun on ${vm[node]} after $offset s"
    open_window deploy-kill
    apply_soak_manifests "$evidence/snapshots/apply-$generation.log" || true
    sleep "$offset"
    avoid=$node
    before=$(main_pid "$node")
    kill_bun "$node"
    event --phase fault:deploy-kill --target "${vm[node]}" --detail "generation $generation, kill after $offset s"
    settle fault:deploy-kill 300 || true
    event --phase effect:deploy-kill --target "${vm[node]}" --detail "MainPID $before -> $(main_pid "$node")"
    avoid=0
}

# power_off and power_on (sustained/power.sh) cut a node's VM and bring it
# back; these hooks are the soak's bookkeeping around them.
power_offs=0
history_power=('' '' '' '')
power_before_off() {
    local node=$1
    # The wait comes after resume_cut_mark, so it can loosen that mark by as
    # long as it lasts; that mark is a lower bound, so it stays true.
    job_mark_fault "$node" "${current_slot:-power-off}" wait
    keep_host_logs power-off "$node"
    # The cut stops whatever runs on the node; the writer is pinned to node 2,
    # and the day tier pins the Redis client to node 1. Each must record a new
    # start before the checks pass again.
    local restarts=()
    [ "$node" != 2 ] || restarts+=(--restarts writer)
    [ "$node" != 1 ] || [ "$tier" != day ] || restarts+=(--restarts redis)
    check power-cut "$evidence" ${restarts[@]+"${restarts[@]}"}
    history_power[node]=$(history_fault_start power_off "$node")
}
power_after_off() { history_fault_active "${history_power[$1]}" "$2"; }
power_before_on() { history_fault_clear "${history_power[$1]}"; }
power_after_on() {
    local node=$1
    [ "$2" -ne 0 ] || history_fault_end "${history_power[node]}"
    push_current_pair "$node"
}

slot_power_off() {
    local node hold
    power_offs=$(( power_offs + 1 ))
    if [ $(( power_offs % 4 )) -eq 0 ]; then node=1; else node=$(random_between power-off-node 2 3); fi
    hold=$(random_between power-off-hold "$hold_min" "$hold_max")
    say "fault: power off ${vm[node]} for $hold s"
    open_window power-off 1
    resume_cut_mark
    power_off "$node"
    event --phase fault:power-off --target "${vm[node]}" --command 'limactl stop --force' --detail "held $hold s"
    event --phase effect:power-off --target "${vm[node]}" \
        --detail "Lima status $("$limactl" list --format '{{.Status}}' "${vm[node]}" 2>/dev/null || echo unknown)"
    wait_until $(( $(date +%s) + hold ))
    power_on "$node" || event --phase fault:power-off --target "${vm[node]}" --verdict fail --detail 'relish local start failed'
    settle fault:power-off 480 || true
}

# Node-level faults for the job qualification (#686, D19-B). They need no
# per-job targeting: the whole node slows down or runs out of disk while its
# executors hold work. `delay` adds netem latency on the interface towards a
# peer; `disk-full` leaves 64 MiB free on Bun's filesystem; `slow-fsync`
# throttles Bun's own writes (Raft log, ledgers) to 20 IOPS and 1 MiB/s.
node_fault_index=0
node_fault_kind() { local kinds=(delay disk-full slow-fsync); echo "${kinds[$1 % 3]}"; }
# Every three cycles each node gets one kind, and each kind moves on a node, so
# the hour-long fast tier reaches every node and puts each kind on two of them,
# and every nine cycles put each kind on every node (the leader among them).
node_fault_node() { echo $(( ($1 + $1 / 3) % 3 + 1 )); }
node_fault_script() {
    case $1:$2 in
        delay:start) printf '%s\n' 'dev=$(ip -o route get "$PEER" | sed -n "s/.* dev \([^ ]*\).*/\1/p"); [ -n "$dev" ] && tc qdisc replace dev "$dev" root netem delay 200ms 50ms && echo "$dev" > /run/soak-delay-dev' ;;
        delay:stop) printf '%s\n' 'tc qdisc del dev "$(cat /run/soak-delay-dev)" root && rm -f /run/soak-delay-dev' ;;
        disk-full:start) printf '%s\n' 'free=$(df --output=avail -B1 /var/lib/reliaburger | tail -n 1); [ "$free" -gt 134217728 ] && fallocate -l $(( free - 67108864 )) /var/lib/reliaburger/soak-disk-fill' ;;
        disk-full:stop) printf '%s\n' 'rm -f /var/lib/reliaburger/soak-disk-fill' ;;
        slow-fsync:start) printf '%s\n' 'source=$(findmnt -no SOURCE --target /var/lib/reliaburger); disk=$(lsblk -no PKNAME "$source" | head -n 1); disk=/dev/${disk:-${source#/dev/}}; systemctl set-property --runtime reliaburger.service "IOWriteIOPSMax=$disk 20" "IOWriteBandwidthMax=$disk 1M"' ;;
        slow-fsync:stop) printf '%s\n' 'systemctl set-property --runtime reliaburger.service IOWriteIOPSMax= IOWriteBandwidthMax=' ;;
        # What the fault is seen to do once injected, for the record (#1062).
        delay:effect) printf '%s\n' 'tc qdisc show dev "$(cat /run/soak-delay-dev)" root | grep -o "netem.*" || echo "no netem qdisc"' ;;
        disk-full:effect) printf '%s\n' 'echo "available $(df --output=avail -B1 /var/lib/reliaburger | tail -n 1) bytes"' ;;
        slow-fsync:effect) printf '%s\n' 'systemctl show -p IOWriteIOPSMax -p IOWriteBandwidthMax reliaburger.service | tr "\n" " "' ;;
    esac
}
slot_node_fault() {
    local kind node peer hold result=0 log
    kind=$(node_fault_kind "$node_fault_index")
    node=$(node_fault_node "$node_fault_index")
    node_fault_index=$(( node_fault_index + 1 ))
    [ "${down[node]}" = 0 ] || node=1
    peer=$(( node % 3 + 1 ))
    hold=$(random_between node-fault-hold "$hold_min" "$hold_max")
    log=$evidence/snapshots/node-$kind-$node_fault_index.log
    say "fault: $kind on ${vm[node]} for $hold s"
    # The checker excuses slow turns only on the node the fault throttles (#972).
    open_window "node-$kind" 0 "${vm[node]}"
    avoid=$node
    job_mark_fault "$node" "${current_slot%%:*}:$kind" wait
    local fault_kinds=(link_delay disk_full slow_disk) fault
    fault=$(history_fault_start "${fault_kinds[$(( (node_fault_index - 1) % 3 ))]}" "$node")
    gsh "$node" "PEER=${address[peer]}; $(node_fault_script "$kind" start)" > "$log" 2>&1 || result=$?
    history_fault_active "$fault" "$result"
    event --phase "fault:node-$kind" --target "${vm[node]}" --exit "$result" --command "$kind" --detail "held $hold s"
    [ "$result" -eq 0 ] || record_failure "node-$kind" "could not inject $kind on ${vm[node]}; see ${log##*/}"
    event --phase "effect:node-$kind" --target "${vm[node]}" \
        --detail "$(gsh "$node" "$(node_fault_script "$kind" effect)" 2>&1 | tr '\n' ' ' | cut -c1-200)"
    # A mark sees only the last 15 s, and runc attempts are sparse, so one mark
    # at injection was a coin toss for runc's overlap: mark all through the hold.
    local until=$(( $(date +%s) + hold )) next
    while [ "$(date +%s)" -lt "$until" ]; do
        next=$(( $(date +%s) + 5 ))
        wait_until $(( next < until ? next : until ))
        job_mark_fault "$node" "${current_slot%%:*}:$kind"
    done
    history_fault_clear "$fault"
    if gsh "$node" "$(node_fault_script "$kind" stop)" >> "$log" 2>&1; then
        history_fault_end "$fault"
    else
        record_failure "node-$kind" "could not remove $kind from ${vm[node]}; see ${log##*/}"
    fi
    # Before the settle's checks judge the node's RSS (#2946).
    [ "$kind" != slow-fsync ] || malloc_point_after "$node" "node-$kind-$node_fault_index"
    settle "fault:node-$kind" 300 || true
    avoid=0
}

# Every chaos kind against the rails: kill and pause meet the replica minimum,
# so they aim at the three-replica frontend, one replica at a time; delay,
# drop, partition and dns are network faults, which no replica rail guards;
# cpu and memory cap each frontend's cgroup until the clear lifts it (#699);
# the scenario runs its own checks.
# Print one running instance of APP, or nothing unless at least two run.
one_of_several() {
    instances_json > "$evidence/.chaos-status.json" 2>/dev/null || return 0
    python3 - "$evidence/.chaos-status.json" "$1" <<'PY'
import json, sys
ids = sorted(i["id"] for i in json.load(open(sys.argv[1])) if i["app_name"] == sys.argv[2] and i["state"] == "ready")
print(ids[0] if len(ids) >= 2 else "")
PY
}

chaos_index=0
chaos_kinds=(kill delay partition scenario pause drop dns cpu memory)
slot_chaos() {
    local round
    for (( round = 0; round < chaos_per_slot; round++ )); do chaos_one; done
}

chaos_one() {
    local kind instance result=0 output=$evidence/snapshots/chaos-$chaos_index.log
    kind=${chaos_kinds[chaos_index % ${#chaos_kinds[@]}]}
    chaos_index=$(( chaos_index + 1 ))
    say "fault: chaos $kind"
    open_window "chaos-$kind"
    case $kind in
        # One of three frontends: the replica-minimum rail refuses a kill that leaves none.
        kill) rel fault kill frontend --count 1 --acknowledge --reason v02 > "$output" 2>&1 || result=$? ;;
        delay) rel fault delay frontend 200ms --duration 60s --acknowledge --reason v02 > "$output" 2>&1 || result=$? ;;
        partition) rel fault partition soak-redis --from soak-redis-client --duration 60s --acknowledge --reason v02 > "$output" 2>&1 || result=$? ;;
        # One frontend instance: the replica-minimum rail counts an unscoped
        # pause as freezing every replica, and refuses it whatever the count.
        # The pause freezes the workload (#2079), its health checks fail and
        # Bun restarts it: that restart is the harness's own (#2197).
        pause)
            instance=$(one_of_several frontend)
            if [ -n "$instance" ]; then
                check expect "$evidence" workload-restart "$instance"
                rel fault pause frontend --instance "$instance" --duration 60s --acknowledge --reason v02 > "$output" 2>&1 || result=$?
            else
                printf 'fewer than two running frontend instances to pause one of\n' > "$output"; result=1
            fi ;;
        drop) rel fault drop frontend 10% --duration 60s --acknowledge --reason v02 > "$output" 2>&1 || result=$? ;;
        dns) rel fault dns soak-redis nxdomain --duration 60s --acknowledge --reason v02 > "$output" 2>&1 || result=$? ;;
        # The frontend declares a 128 MiB limit, which a memory fault needs.
        cpu) rel fault cpu frontend 80% --duration 60s --acknowledge --reason v02 > "$output" 2>&1 || result=$? ;;
        memory) rel fault memory frontend 90% --duration 60s --acknowledge --reason v02 > "$output" 2>&1 || result=$? ;;
        scenario)
            rel_budget=900 rel --output json test --chaos --yes --filter dead_worker_node_has_workloads_rescheduled \
                --timeout 600s > "$output" 2> "$output.err" || result=$? ;;
    esac
    event --phase "fault:chaos-$kind" --exit "$result" --command "$kind" --verdict "$([ "$result" -eq 0 ] && echo ok || echo fail)"
    if [ "$result" -ne 0 ]; then
        # A JSON report's last lines are only closing brackets: name the
        # failing case and its reason instead (#1068).
        if [ "$kind" = scenario ]; then
            record_failure "chaos-$kind" "$(check test-failures "$output" "$output.err")" '' '' "$output"
        else
            record_failure "chaos-$kind" "$(tail -n 3 "$output" | tr '\n' ' ')"
        fi
    fi
    case $kind in kill|scenario) ;; *) wait_until $(( $(date +%s) + 65 )) ;; esac
    rel fault clear > /dev/null 2>&1 || true
    settle "fault:chaos-$kind" 300 || true
}

# Relish test against the cluster, as users run it.
catalogue_pulse() {
    local result=0 output
    output=$evidence/snapshots/pulse-$(date +%s).json
    say 'catalogue pulse'
    open_window pulse
    # Seven groups, four at a time, 300 s each at most. firewall is the
    # network feature's (soak_features/network.py) and secrets-config the
    # secrets feature's (soak_features/secrets.py).
    rel_budget=1800 rel --output json test --profile full-runc --filter volumes,image-registry,workload-identity,ingress,deployments,firewall,secrets-config \
        --timeout 300s > "$output" 2>"$output.err" || result=$?
    event --phase pulse --exit "$result" --verdict "$([ "$result" -eq 0 ] && echo ok || echo fail)" --detail "${output##*/}"
    [ "$result" -eq 0 ] || record_failure pulse \
        "relish test exited $result: $(check test-failures "$output" "$output.err"); see ${output##*/}" '' '' "$output"
    settle pulse:settle 300 || true
}

# An offline export from another process contends for the checkpoint lock;
# both "exported" and "busy" are fine, and the archive must stay searchable.
offline_export() {
    local node output result=0
    output=$evidence/snapshots/offline-export-$(date +%s).log
    node=$(random_between export-node 2 3)
    [ "${down[node]}" = 0 ] || node=1
    gsh "$node" 'relish logs-export --source /var/lib/reliaburger/logs/parquet --dest /var/lib/reliaburger/soak-export/offline --node-id offline 2>&1; echo "export exit $?"
        relish logs-search /var/lib/reliaburger/soak-export/logs/'"${vm[node]}"' "SELECT count(*) AS n FROM logs" 2>&1; echo "search exit $?"' \
        > "$output" 2>&1 || result=$?
    if grep -q '^search exit 0' "$output" && { grep -q '^export exit 0' "$output" || grep -q 'busy' "$output"; }; then
        event --phase storage:offline-export --target "${vm[node]}" --verdict ok
    else
        event --phase storage:offline-export --target "${vm[node]}" --verdict fail
        record_failure offline-export "offline logs-export or logs-search failed on ${vm[node]}; see ${output##*/}"
    fi
}

special_graceful() {
    say 'special: graceful whole-cluster stop and start'
    open_window graceful-stop 3
    keep_host_logs graceful-stop 1 2 3
    down=(0 1 1 1)
    local result=0 fault
    fault=$(history_fault_start stop_cluster 1 2 3)
    "$relish" local stop > "$evidence/snapshots/graceful-stop.log" 2>&1 || result=$?
    history_fault_active "$fault" "$result"
    event --phase special:graceful-stop
    result=0
    history_fault_clear "$fault"
    "$relish" local start > "$evidence/snapshots/graceful-start.log" 2>&1 || result=$?
    [ "$result" -ne 0 ] || history_fault_end "$fault"
    down=(0 0 0 0)
    [ "$result" -eq 0 ] || record_failure graceful-start "relish local start exited $result"
    settle special:graceful-stop 600 || true
}

special_quorum_loss() {
    say 'special: quorum loss (nodes 2 and 3 powered off)'
    open_window quorum-loss 2
    power_off 2
    power_off 3
    event --phase special:quorum-loss --detail "held $quorum_hold s"
    wait_until $(( $(date +%s) + quorum_hold ))
    power_on 2 || true
    power_on 3 || true
    local returned deadline
    returned=$(date +%s)
    deadline=$(( returned + 120 ))
    if wait_cluster 120; then
        event --phase special:quorum-back --verdict ok --duration $(( $(date +%s) - returned ))
    else
        record_failure quorum "no quorum within 120 s of the second node returning"
    fi
    settle special:quorum-loss 600 || true
}

special_all_off() {
    say 'special: every VM powered off at once'
    open_window all-off 3
    resume_cut_mark
    power_off 1
    power_off 2
    power_off 3
    event --phase special:all-off
    wait_until $(( $(date +%s) + hold_min ))
    local result=0 node
    for node in 1 2 3; do history_fault_clear "${history_power[node]}"; done
    "$relish" local start > "$evidence/snapshots/all-off-start.log" 2>&1 || result=$?
    down=(0 0 0 0)
    for node in 1 2 3; do
        [ "$result" -ne 0 ] || history_fault_end "${history_power[node]}"
        push_current_pair "$node"
    done
    [ "$result" -eq 0 ] || record_failure all-off-start "relish local start exited $result"
    settle special:all-off 600 || true
}

# The candidate's version -> soak build -> back, from node 1 against its own
# registry (the host forward can't reach the registry address nodes are told
# to use). The version to return to is what the nodes reported at bootstrap
# (release_version), never a pinned release.
upgrade_walks=0
release_version=
slot_upgrade() {
    upgrade_walks=$(( upgrade_walks + 1 ))
    local target name inject started asked result=0
    name=${soak_bun##*/}
    target=${name#bun-v}
    inject=$(( upgrade_walks % 2 ))
    # Compressed runs see two walks at most, so both carry a fault: a leader
    # SIGKILL on the first and a follower power-off on the second.
    [ "$schedule" = full ] || inject=1
    say "upgrade walk $upgrade_walks to $target$([ "$inject" -eq 1 ] && echo ', with a fault mid-walk')"
    open_window upgrade
    # The countersigned envelope, under the name upgrade start looks for.
    with_timeout 300 "$limactl" copy "$soak_bun" "$soak_sig" "${vm[1]}:/var/tmp/" > /dev/null
    gsh 1 "install -m 600 /dev/null /root/.soak-token && cat > /root/.soak-token" < "$evidence/.token"
    asked=$(history_call 1 upgrade "to=$target")
    started=$(date +%s)
    gsh 1 "RELIABURGER_TOKEN=\$(cat /root/.soak-token) relish --endpoint https://127.0.0.1:9117 --ca-cert /etc/reliaburger/identity/root-ca.crt upgrade start --binary /var/tmp/$name --registry ${address[1]}:5050 --allow-downgrade" \
        > "$evidence/snapshots/upgrade-$upgrade_walks-start.log" 2>&1 || result=$?
    history_answer "$asked" "$result"
    [ "$result" -eq 0 ] || record_failure upgrade "upgrade start failed; see upgrade-$upgrade_walks-start.log"
    if [ "$inject" -eq 1 ]; then
        sleep "$(random_between walk-fault-delay 10 60)"
        if [ $(( upgrade_walks % 4 )) -eq 1 ]; then kill_bun "$(current_leader || echo 1)"; else
            local node; node=$(random_between walk-power-off-node 2 3); power_off "$node"; sleep "$hold_min"; power_on "$node" || true
        fi
    fi
    # Every node reporting the target isn't the end of the run: the leader
    # marks it Completed on a later tick, and a rollback before that is
    # refused as "already in progress". A paused run needs no wait, since
    # rollback replaces it.
    if wait_versions "$target" 600 "$started" upgrade; then wait_upgrade_idle 120 || true; fi
    asked=$(history_call 1 upgrade "to=$release_version")
    result=0
    started=$(date +%s)
    gsh 1 "RELIABURGER_TOKEN=\$(cat /root/.soak-token) relish --endpoint https://127.0.0.1:9117 --ca-cert /etc/reliaburger/identity/root-ca.crt upgrade rollback v$release_version" \
        > "$evidence/snapshots/upgrade-$upgrade_walks-rollback.log" 2>&1 || result=$?
    history_answer "$asked" "$result"
    [ "$result" -eq 0 ] || record_failure upgrade "upgrade rollback failed"
    wait_versions "$release_version" 600 "$started" rollback || true
    settle upgrade:settle 600 || true
    return 0
}

wait_upgrade_idle() {
    local budget=$1 started status
    started=$(date +%s)
    while :; do
        status=$(gsh 1 "RELIABURGER_TOKEN=\$(cat /root/.soak-token) relish --endpoint https://127.0.0.1:9117 --ca-cert /etc/reliaburger/identity/root-ca.crt upgrade status" 2>&1 || true)
        case $status in *[Nn]'o upgrade in progress'*) return 0 ;; esac
        if [ $(( $(date +%s) - started )) -ge "$budget" ]; then
            record_failure upgrade-complete "run still in progress $budget s after every node reported the target: $(printf '%s' "$status" | head -n 3 | tr '\n' ' ')"
            return 1
        fi
        sleep 5
    done
}

# The version each node's API reports, one line per node. A node the host
# can't reach is asked from inside its guest, so a cut host forward (#987)
# doesn't fail the walk; one that answers neither way is "?(why)".
node_versions() {
    local node reply code reason
    for node in 1 2 3; do
        code=0
        reply=$(curl -fsS --max-time 5 --cacert "$ca" --connect-to "${vm[node]}:9117:127.0.0.1:$(( api_port + node - 1 ))" \
            "https://${vm[node]}:9117/v1/version" 2>/dev/null) || code=$?
        if [ "$code" -eq 0 ] && version_of "$reply"; then continue; fi
        if [ "$code" -eq 0 ]; then reason='bad reply'; else reason=$(check curl-reason "$code"); fi
        if [ "${down[node]}" = 1 ]; then echo "?(host: $reason; powered off)"; continue; fi
        code=0
        reply=$(gsh "$node" 'curl -fsSk --max-time 5 https://127.0.0.1:9117/v1/version' 2>/dev/null) || code=$?
        if [ "$code" -eq 0 ] && version_of "$reply"; then continue; fi
        echo "?(host: $reason; guest: $(if [ "$code" -eq 0 ]; then echo 'bad reply'; else check curl-reason "$code"; fi))"
    done
}
version_of() { python3 -c 'import json,sys; print(json.loads(sys.argv[1])["version"])' "$1" 2>/dev/null; }

wait_versions() {
    local want=$1 budget=$2 started=$3 label=$4 version versions
    while :; do
        versions=
        while read -r version; do versions+="${version#v} "; done < <(node_versions)
        if [ "$versions" = "$want $want $want " ]; then
            event --phase "upgrade:$label" --verdict ok --duration $(( $(date +%s) - started )) --detail "$versions"
            return 0
        fi
        if [ $(( $(date +%s) - started )) -ge "$budget" ]; then
            event --phase "upgrade:$label" --verdict fail --duration "$budget" --detail "$versions"
            record_failure "upgrade-$label" "versions after $budget s: $versions (wanted $want)"
            return 1
        fi
        sleep 10
    done
}

# One quiet rolling update for the latency SLOs (#1400): soak-slo at its
# next generation, one instance on every node. The apply is an API write;
# each node's new deploy entry, from its start until the instance passes its
# health check, is an app start; from the apply returning until every node
# completed is the deploy-to-ready. The apply never carries the job
# fixtures or any other job, so it re-runs no job work (#963). Recorded, never a failure
# bundle: the SLO table in the record judges it.
slo_rollout() {
    [ -z "$window_label" ] || return 0
    local before=$evidence/.slo-before.json after=$evidence/.slo-after.json node expected=0 started applied
    local deadline starts code ms args=() asked
    for node in 1 2 3; do [ "${down[node]}" = 1 ] || expected=$(( expected + 1 )); done
    node=$(api_node)
    api_get "$node" /v1/deploys/history/soak-slo > "$before" 2>/dev/null || return 0
    slo_generation=$(( slo_generation + 1 ))
    meta slo_generation "$slo_generation"
    slo_workloads > "$evidence/workloads-slo.toml"
    asked=$(history_ask "$node" apply -f "$evidence/workloads-slo.toml")
    started=$(now_ms)
    code=0
    history_off=1 rel apply -f "$evidence/workloads-slo.toml" > "$evidence/snapshots/slo-apply-$slo_generation.log" 2>&1 || code=$?
    if [ "$code" -ne 0 ]; then
        applied=$(now_ms)
        history_answer "$asked" "$code" "$applied"
        slo rollout "$evidence" --apply-ms $(( applied - started )) --failed "generation $slo_generation: relish apply failed"
        event --phase slo:rollout --verdict fail --detail "generation $slo_generation: relish apply failed"
        return 0
    fi
    applied=$(now_ms)
    deadline=$(( $(date +%s) + slo_rollout_budget ))
    while :; do
        code=1
        if api_get "$node" /v1/deploys/history/soak-slo > "$after" 2>/dev/null; then
            code=0
            starts=$(slo rolled "$before" "$after" "$expected") || code=$?
        fi
        [ "$code" -ne 0 ] || break
        if [ "$code" -eq 2 ] || [ "$(date +%s)" -ge "$deadline" ]; then
            history_answer "$asked" 0 "$applied"
            [ "$code" -eq 2 ] || starts="not ready within $slo_rollout_budget s"
            slo rollout "$evidence" --apply-ms $(( applied - started )) --failed "generation $slo_generation: $starts"
            event --phase slo:rollout --verdict fail --detail "generation $slo_generation: $starts"
            return 0
        fi
        sleep 1
    done
    ms=$(( $(now_ms) - applied ))
    history_answer "$asked" 0 "$applied"
    for code in $starts; do args+=(--start-ms "$code"); done
    slo rollout "$evidence" --apply-ms $(( applied - started )) --ready-ms "$ms" ${args[@]+"${args[@]}"}
    event --phase slo:rollout --verdict ok --detail "generation $slo_generation: apply $(( applied - started )) ms, ready $ms ms, starts $starts"
}

# Before a final's quiet tail, spread the movable apps back out (#3223).
# Nothing moves a replica back when a node returns, so the fault schedule can
# leave most apps on one node: the 0.4.1 rehearsal's whole-cluster stop and
# start left 33/13/15 replicas, and node 1's 2 GiB VM held the 85% memory
# alert through the whole tail. soak_rebalance.py plans moves that bring every
# node down to ceil(movable / 3) plus the replicas it holds that can't move
# (volume apps, daemons, apps the scheduler is busy with); `relish move` runs
# them one at a time, each waited for, and the plan is made again after each
# round without the replicas whose move failed. A failed move is logged and
# skipped, and the whole step stops at its deadline: the tail's checks then
# judge whatever spread it reached. A move that ends `recovery-required` is
# logged and left for a person (`relish move resolve`): the harness never
# resolves or retries it. If the cluster doesn't settle after the moves, that
# is recorded on probation (a failure of class `probation`, an event and the
# record's line), not as a settle failure that fails the run, and the tail
# starts anyway (maintainer decision, 25 December 2026). The record's
# leak-checker section carries its line.
rebalance_budget=1200
rebalance_settle=600
rebalance_move_budget=300
# rebalance_plan LABEL [--skip FILE]: read the members, the council's apps
# and every instance into quiet-rebalance/, and plan the moves into
# moves-LABEL.txt (one a line) and plan-LABEL.json.
rebalance_plan() {
    local label=$1 directory=$evidence/quiet-rebalance
    shift
    rel --output json nodes > "$directory/nodes-$label.json" 2>/dev/null || return 1
    api_get "$(api_node)" /v1/diagnostics/apps > "$directory/apps-$label.json" 2>/dev/null || return 1
    instances_json > "$directory/instances-$label.json" 2>/dev/null || return 1
    python3 "$rebalance_tool" plan "$directory/apps-$label.json" "$directory/instances-$label.json" \
        "$directory/nodes-$label.json" --json "$directory/plan-$label.json" "$@" \
        > "$directory/moves-$label.txt" 2>> "$evidence/harness-errors.log"
}
rebalance_before_quiet() {
    local started deadline round line target ordinal source to id phase answer moved=0 planned=0 now settled=true
    local directory=$evidence/quiet-rebalance skip=$evidence/quiet-rebalance/skip.txt failed=() recovery=()
    started=$(date +%s)
    deadline=$(( started + rebalance_budget ))
    mkdir -p "$directory"
    : > "$skip"
    current_slot=quiet-rebalance
    open_window quiet-rebalance
    event --phase quiet-rebalance --detail "spreading the movable apps out before the quiet tail, for up to $rebalance_budget s"
    for round in 1 2 3; do
        if ! rebalance_plan "$round" --skip "$skip"; then
            event --phase quiet-rebalance --verdict fail --detail "round $round: could not read the placements"
            break
        fi
        [ "$round" -gt 1 ] || cp "$directory/plan-1.json" "$directory/plan-first.json"
        [ -s "$directory/moves-$round.txt" ] || break
        planned=$(( planned + $(wc -l < "$directory/moves-$round.txt") ))
        # The list comes in on fd 3, so nothing the loop runs reads it.
        while read -r target ordinal source to <&3; do
            [ "$(date +%s)" -lt "$deadline" ] || break 2
            if ! answer=$(rel --output json move "$target" --replica "$ordinal" --to "$to" 2>&1); then
                printf '%s %s\n' "$target" "$ordinal" >> "$skip"
                failed+=("$target-$ordinal: $(printf '%s' "$answer" | tr '\n' ' ' | head -c 200)")
                event --phase quiet-rebalance:move --target "$target-$ordinal" --verdict fail --detail "$source -> $to refused: $(printf '%s' "$answer" | tr '\n' ' ' | head -c 300)"
                continue
            fi
            id=$(printf '%s' "$answer" | python3 -c 'import json, sys; print(json.load(sys.stdin)["id"])' 2>/dev/null) || id=
            phase=requested
            now=$(date +%s)
            while [ -n "$id" ]; do
                phase=$(rel --output json move status "$id" 2>/dev/null \
                    | python3 -c 'import json, sys; print(json.load(sys.stdin)["phase"])' 2>/dev/null) || phase=unknown
                case $phase in completed|cancelled|recovery-required|released) break ;; esac
                if [ "$(date +%s)" -ge $(( now + rebalance_move_budget )) ] || [ "$(date +%s)" -ge "$deadline" ]; then
                    phase="still $phase"
                    break
                fi
                sleep 5
            done
            if [ "$phase" = completed ]; then
                moved=$(( moved + 1 ))
                event --phase quiet-rebalance:move --target "$target-$ordinal" --verdict ok --duration $(( $(date +%s) - now )) --detail "m$id $source -> $to"
            elif [ "$phase" = recovery-required ]; then
                # Left for a person: the harness doesn't resolve, cancel or
                # retry it, and goes on with the other moves.
                printf '%s %s\n' "$target" "$ordinal" >> "$skip"
                recovery+=("$target-$ordinal (m$id)")
                event --phase quiet-rebalance:move --target "$target-$ordinal" --verdict fail --duration $(( $(date +%s) - now )) --detail "m$id $source -> $to ended recovery-required: left for a person (relish move resolve m$id)"
            else
                printf '%s %s\n' "$target" "$ordinal" >> "$skip"
                failed+=("$target-$ordinal: move m${id:-?} ended $phase")
                event --phase quiet-rebalance:move --target "$target-$ordinal" --verdict fail --duration $(( $(date +%s) - now )) --detail "m${id:-?} $source -> $to ended $phase"
                # A move still running when its time ran out holds the
                # replica; another would only pile up behind it.
                case $phase in still*) break 2 ;; esac
            fi
        done 3< "$directory/moves-$round.txt"
    done
    # On probation: settle_timed_out records a timeout as a failure of class
    # `probation`, which fails nothing.
    if ! settle quiet-rebalance "$rebalance_settle" probation; then
        settled=false
        event --phase quiet-rebalance:settle --verdict probation --detail "the cluster didn't settle within $rebalance_settle s after the moves: recorded on probation, and the quiet tail starts anyway"
    fi
    # The spread the tail starts on, from the cluster after the settle.
    rebalance_plan after || true
    printf '%s\n' ${recovery[@]+"${recovery[@]}"} > "$directory/recovery-required.txt"
    if python3 - "$directory/state.json" "$directory/plan-first.json" "$directory/plan-after.json" \
        "$directory/recovery-required.txt" "$settled" "$rebalance_settle" \
        "$planned" "$moved" "$(( $(date +%s) - started ))" ${failed[@]+"${failed[@]}"} <<'PY'
import json, sys
from pathlib import Path
out, first, after, recovery, settled, settle_deadline, planned, moved, seconds, *failed = sys.argv[1:]
read = lambda path: json.loads(Path(path).read_text()) if Path(path).exists() else {}
first, after = read(first), read(after)
recovery = [line for line in Path(recovery).read_text().splitlines() if line]
json.dump(dict(before=first.get("before", {}), after=after.get("before") or first.get("after", {}),
               planned=int(planned), moved=int(moved), seconds=int(seconds), failed=failed, recovery=recovery,
               settled=settled == "true", settle_deadline=int(settle_deadline)), open(out, "w"), indent=1)
PY
    then :; else event --phase harness-error --target quiet-rebalance --detail 'could not write the rebalance summary'; fi
    line=$(python3 "$rebalance_tool" summary "$directory/state.json" 2>> "$evidence/harness-errors.log") \
        || line="The quiet tail's rebalance left no summary; see quiet-rebalance/ in the evidence."
    meta quiet_rebalance "$line"
    event --phase quiet-rebalance --verdict "$([ "${#failed[@]}" -eq 0 ] && [ "${#recovery[@]}" -eq 0 ] && echo ok || echo fail)" \
        --duration $(( $(date +%s) - started )) --detail "$line"
    say "$line"
}

# Wait until T, running light, heavy and rotation work when due.
wait_until() {
    local until=$1 now
    while :; do
        now=$(date +%s)
        [ "$now" -lt "$until" ] || return 0
        if [ "$now" -ge "$next_rotation" ]; then
            run_slot rotate_ingress
            next_rotation=$(( $(date +%s) + rotation ))
        elif [ "$now" -ge "$next_heavy" ]; then
            next_heavy=$(( now + heavy_every ))
            observe heavy || true
        elif [ "$malloc_points" = true ] && [ "$now" -ge "$next_malloc" ]; then
            next_malloc=$(( now + 60 ))
            malloc_hour=$(check malloc-due "$evidence" 2>> "$evidence/harness-errors.log" || true)
            [ -z "$malloc_hour" ] || run_slot malloc_point "$malloc_hour"
        elif [ "$now" -ge "$next_slo" ] && [ -z "$window_label" ]; then
            next_slo=$(( now + slo_every ))
            run_slot slo_rollout
        elif [ "$hook_every" -gt 0 ] && [ "$now" -ge "$next_hook" ] && [ -z "$window_label" ]; then
            next_hook=$(( now + hook_every ))
            run_slot hook_apply
        elif [ "$now" -ge "$next_light" ]; then
            next_light=$(( now + light_every ))
            observe light || true
        else
            sleep "$(( until - now < 5 ? until - now : 5 ))"
        fi
    done
}

# A slot that trips over a harness error must not end a day-long run: record
# it and carry on. (Inside `||`, bash also suspends `set -e` for the slot.)
run_slot() {
    local result=0
    "$@" || result=$?
    if [ "$result" -ne 0 ]; then
        event --phase harness-error --target "$1" --exit "$result" --detail "${current_slot:-}"
        say "harness error in $1 (exit $result); continuing"
        [ -z "$window_label" ] || close_window close
        avoid=0
    fi
    return 0
}

run_cycle() {
    local index=$1 start=$2
    say "cycle $index"
    current_slot="$index:follower-kill"; wait_until "$start"; run_slot slot_bun_kill follower
    current_slot="$index:leader-kill"; wait_until $(( start + slot )); run_slot slot_bun_kill leader
    if [ $(( index % 2 )) -eq 1 ] && [ "$walks" = true ]; then
        current_slot="$index:upgrade"; wait_until $(( start + 2 * slot )); run_slot slot_upgrade
        # Compressed runs chaos after the walk too, so cycles 0-3 run eight of the nine kinds.
        if [ "$schedule" = compressed ]; then
            current_slot="$index:chaos"; wait_until $(( start + 4 * slot )); run_slot slot_chaos
        fi
    else
        [ $(( index % 2 )) -eq 0 ] || event --phase upgrade --verdict skipped --detail 'no --soak-bun'
        current_slot="$index:deploy-kill"; wait_until $(( start + 2 * slot )); run_slot slot_deploy_kill
        current_slot="$index:power-off"; wait_until $(( start + 3 * slot )); run_slot slot_power_off
        current_slot="$index:chaos"; wait_until $(( start + 4 * slot )); run_slot slot_chaos
    fi
    # Smoker's node and disk faults: one a cycle, after the chaos slot.
    current_slot="$index:smoker"; wait_until $(( start + 4 * slot )); run_slot slot_smoker
    if [ "$node_faults" = true ]; then
        current_slot="$index:node-fault"; wait_until $(( start + 5 * slot )); run_slot slot_node_fault
        current_slot="$index:job-fault"; run_slot slot_job_fault
    fi
    current_slot="$index:settle"; wait_until $(( start + 5 * slot ))
    observe heavy || true
    next_heavy=$(( $(date +%s) + heavy_every ))
    if [ $(( index % push_every )) -eq 0 ] && [ "${down[1]}" = 0 ]; then
        registry push --tag "c$index-$(date +%s)" > "$evidence/snapshots/registry-push-$index.json" 2>&1 || true
        event --phase storage:registry-push --detail "$(cat "$evidence/snapshots/registry-push-$index.json")"
    fi
    if [ $(( index % export_every )) -eq $(( export_every - 1 )) ]; then run_slot offline_export; fi
    if { [ "$pulse_every" -gt 0 ] && [ $(( index % pulse_every )) -eq 0 ]; } || { [ "$schedule" = compressed ] && [ "$index" -eq 0 ]; }; then
        run_slot catalogue_pulse
    fi
    run_slot special_for_cycle "$index"
    for feature in $(features_with cycle); do
        current_slot="$index:feature-$feature"; run_slot feature_cycle "$feature" "$index"
    done
    current_slot=
}

# A feature's slot in cycle INDEX: never inside a fault window, though the
# slots before it close theirs. The slot has a budget (feature_budget); its
# length is recorded either way, as `overrun` past the budget.
feature_cycle() {
    local name=$1 index=$2 budget started status=0 took verdict=ok
    if [ -n "$window_label" ]; then
        event --phase "feature:$name" --verdict skipped --detail "cycle $index: inside the $window_label window"
        return 0
    fi
    budget=$(feature_budget "$name" "$index") || budget=$FEATURE_SLOT_SECONDS_FULL
    started=$(date +%s)
    feature_deadline=$(( started + budget ))
    "feature_${name}_cycle" "$index" || status=$?
    feature_deadline=
    took=$(( $(date +%s) - started ))
    # A minute's grace: a step that started in time may finish after it.
    [ "$took" -le $(( budget + 60 )) ] || verdict=overrun
    event --phase "slot:feature-$name" --verdict "$verdict" --duration "$took" --detail "cycle $index: $took s of a $budget s budget"
    return "$status"
}

# Specials scale with the run: graceful stop/start at each half, quorum loss
# at 40% and 85% of the hours, every VM off at 70%. An 8 h final-tier run gets
# graceful at 4 and 8, quorum loss at 3 and 7, all off at 6.
# The compressed schedule runs one of each on cycles 1-3 instead.
# min_cycles makes sure every scheduled one gets its cycle.
special_for_cycle() {
    local index=$1 hour
    if [ "$schedule" = compressed ]; then
        case $index in
            1) special_graceful ;;
            2) special_quorum_loss ;;
            3) special_all_off ;;
        esac
        return 0
    fi
    hour=$(( index + 1 ))
    local hours=$(( duration / 3600 )) half
    half=$(( hours / 2 )); [ "$half" -ge 1 ] || half=1
    if [ $(( hour % half )) -eq 0 ]; then special_graceful; fi
    if [ "$hour" -eq $(( (hours * 40 + 50) / 100 )) ] || [ "$hour" -eq $(( (hours * 85 + 50) / 100 )) ]; then
        special_quorum_loss
    fi
    if [ "$hour" -eq $(( (hours * 70 + 50) / 100 )) ]; then special_all_off; fi
}

# --- teardown and record -----------------------------------------------------

teardown=skipped
teardown_cluster() {
    if [ "$bootstrapped" != true ] || [ -z "$home" ] || [ ! -x "${relish:-}" ]; then
        teardown="not bootstrapped by this run; left in place: ${home:-none}"
        return 0
    fi
    "$relish" local destroy --name laptop --yes >> "$evidence/teardown.log" 2>&1 \
        || { teardown="\`relish local destroy --yes\` failed; $home is left in place"; return 1; }
    "$relish" uninstall --yes >> "$evidence/teardown.log" 2>&1 \
        || { teardown="\`relish uninstall --yes\` failed; $home is left in place"; return 1; }
    rm -rf "$home"
    teardown='`relish local destroy --yes` and `relish uninstall --yes` succeeded'
}

finish() {
    local result=$?
    trap - EXIT
    # Not `wait`: once the pid space wraps and a later command gets the
    # controller's old pid, macOS bash 3.2 drops the controller from its job
    # table without its status and `wait` fails with 127 (#1035). The status
    # file also says the controller has gone, so a reused pid is never signalled.
    local controller_status=
    if [ -n "${jobs_pid:-}" ]; then
        controller_status=$(cat "$evidence/jobs/exit-status" 2>/dev/null || true)
        if [ -n "$controller_status" ]; then
            if [ "$controller_status" != 0 ]; then
                meta notes+ "Job controller exited with status $controller_status"
                result=1
            fi
        elif kill -0 "$jobs_pid" 2>/dev/null; then
            kill "$jobs_pid" 2>/dev/null || true
            meta notes+ 'Job controller was still running at teardown; positive drain must be present to pass'
        else
            meta notes+ 'Job controller exited without recording its exit status'
            result=1
        fi
    fi
    [ -z "${background_pid:-}" ] || kill "$background_pid" 2>/dev/null || true
    [ -z "${history_pid:-}" ] || kill "$history_pid" 2>/dev/null || true
    [ -f "$evidence/metadata.json" ] || { printf 'sustained: stopped before the soak started\n' >&2; exit "$result"; }
    # The features' last word, with the cluster still up.
    [ "${features_ready:-false}" != true ] || features_finish
    meta finished_at "json:$(date +%s)"
    [ -z "${vm[3]:-}" ] || keep_host_logs end 1 2 3
    if [ "$keep" = true ]; then
        teardown="kept: RELIABURGER_HOME=${home:-none}"
    elif ! teardown_cluster; then
        result=1
    fi
    if [ -n "${jobs_pid:-}" ] && [ ! -s "$evidence/jobs/exit-status" ] && kill -0 "$jobs_pid" 2>/dev/null; then
        # Teardown is already over. Do not add another drain allowance or
        # leave an orphan controller making requests after the harness exits.
        kill -KILL "$jobs_pid" 2>/dev/null || true
        wait "$jobs_pid" 2>/dev/null || true
        result=1
    fi
    meta teardown "$teardown"
    if [ "$(real_home_state)" != "$real_before" ]; then
        meta notes+ '**The real ~/.reliaburger or ~/.local/bin/relish changed during the run.**'
        meta result FAIL
        result=1
    fi
    if [ "$result" -ne 0 ] && [ -z "$(meta_get result)" ]; then
        meta notes+ "The harness stopped early (exit $result) during ${current_slot:-setup}"
        meta result FAIL
    fi
    local rendered=0
    check render "$evidence" "$record" || rendered=$?
    printf '\nrecord: %s\n' "$record"
    # After the record, so an interrupt here costs only the history.
    history_write
    [ "$result" -ne 0 ] || result=$rendered
    exit "$result"
}

# --- main ------------------------------------------------------------------------

start_run() {
    meta tier "$tier"
    meta schedule "$schedule"
    meta evidence "\`$evidence\`"
    meta started_at "json:$(date +%s)"
    meta duration_target "json:$duration"
    meta quiet_tail "json:$quiet_tail"
    meta job_load "$job_load"
    [ -z "$target_rate" ] || meta target_rate "$target_rate"
    meta node_faults "json:$node_faults"
    meta features "json:$(features_json ${soak_features[@]+"${soak_features[@]}"})"
    meta skipped_features "json:$(features_json ${skipped_features[@]+"${skipped_features[@]}"})"
    meta ingress_rotation_secs "json:$rotation"
    [ -z "$base_url" ] || meta base_url "<$base_url>"
    meta candidate_digest "\`${qualified_digest:-not checked}\`"
    [ -z "$qualified_digest" ] || meta qualified_digest "$qualified_digest"
    if [ -n "$soak_bun" ]; then
        meta soak_bun "\`${soak_bun##*/}\`, SHA-256 \`$(sha256 "$soak_bun")\`"
    else
        meta soak_bun 'not supplied: upgrade slots skipped'
    fi
    if [ "$(uname -s)" = Darwin ]; then
        meta host "macOS $(sw_vers -productVersion), $(sysctl -n machdep.cpu.brand_string), $(( $(sysctl -n hw.memsize) / 1073741824 )) GiB"
    else
        # shellcheck source=/dev/null
        meta host "$(. /etc/os-release && printf '%s' "$PRETTY_NAME"), $(uname -srm), $(awk -F': ' '/^model name/ {print $2; exit}' /proc/cpuinfo), $(nproc) CPUs, $(awk '/^MemTotal/ {print int($2 / 1048576); exit}' /proc/meminfo) GiB"
    fi
}

if [ "$plan" = true ]; then
    # The schedule run_cycle follows, with every action replaced by a line.
    wait_until() { :; }; observe() { :; }; registry() { :; }; event() { :; }; say() { :; }
    run_slot() {
        case $1 in
            special_for_cycle) "$@" ;;
            slot_bun_kill) printf 'plan: cycle %s %s-kill\n' "$index" "$2" ;;
            slot_chaos) printf 'plan: cycle %s chaos' "$index"
                        for (( round = 0; round < chaos_per_slot; round++ )); do
                            printf ' %s' "${chaos_kinds[chaos_index % ${#chaos_kinds[@]}]}"
                            chaos_index=$(( chaos_index + 1 ))
                        done
                        printf '\n' ;;
            slot_node_fault) printf 'plan: cycle %s node-fault %s node %s\n' "$index" "$(node_fault_kind "$node_fault_index")" \
                                 "$(node_fault_node "$node_fault_index")"
                             node_fault_index=$(( node_fault_index + 1 )) ;;
            slot_smoker) printf 'plan: cycle %s smoker %s\n' "$index" "$(smoker_kind "$smoker_index")"
                         smoker_index=$(( smoker_index + 1 )) ;;
            slot_job_fault) printf 'plan: cycle %s job-fault %s\n' "$index" "$(job_fault_kind "$job_fault_index")"
                            job_fault_index=$(( job_fault_index + 1 )) ;;
            # A feature's slot, and the inventory items its plan hook says it completes.
            feature_cycle) printf 'plan: cycle %s feature %s' "$index" "$2"
                           if declare -F "feature_${2}_plan" > /dev/null; then
                               for item in $("feature_${2}_plan" "$index"); do printf ' %s' "$item"; done
                           fi
                           printf '\n' ;;
            *) printf 'plan: cycle %s %s\n' "$index" "$(printf '%s' "${1#slot_}" | tr _ -)" ;;
        esac
    }
    # shellcheck disable=SC2329  # special_for_cycle calls these by name
    special_graceful() { printf 'plan: cycle %s special graceful-stop\n' "$index"; }
    # shellcheck disable=SC2329
    special_quorum_loss() { printf 'plan: cycle %s special quorum-loss\n' "$index"; }
    # shellcheck disable=SC2329
    special_all_off() { printf 'plan: cycle %s special all-off\n' "$index"; }
    printf 'plan: tier %s schedule %s duration %s cycle %s job-load %s target-rate %s node-faults %s quiet-tail %s\n' \
        "$tier" "$schedule" "$duration" "$cycle" "$job_load" "${target_rate:-none}" "$node_faults" "$quiet_tail"
    plan_cycles=$(( (duration + cycle - 1) / cycle ))
    [ "$plan_cycles" -ge "$min_cycles" ] || plan_cycles=$min_cycles
    if [ "$schedule" = none ]; then
        plan_cycles=0
        printf 'plan: day %s s with no faults, walks or specials, then the drain\n' "$duration"
    fi
    [ "$tier" != day ] || printf 'plan: resize %s vCPU %s GiB each node, one at a time, before configuring\n' "$day_cpus" "$day_memory_gib"
    [ "$tier" != day ] || printf 'plan: host-busybox busybox-static %s %s\n' "$day_busybox_version" "$day_busybox_sha256"
    [ "$malloc_points" != true ] || printf 'plan: malloc-trim at hours 6 12 18 24 on every node (gdb: malloc_stats, malloc_trim(0))\n'
    [ "$tier" != day ] || printf 'plan: log-ab soak-quiet on node 3, never queried; tails ask only the node holding the lines\n'
    [ "$hook_every" -eq 0 ] || printf 'plan: hook-apply every %s s: the job fixtures again at unchanged generations, so every deploy hook and after job runs while the controller watches\n' "$hook_every"
    printf 'plan: %s\n' "$job_runs"
    [ "${#soak_features[@]}" -eq 0 ] || printf 'plan: features %s\n' "${soak_features[*]}"
    if [ "${#skipped_features[@]}" -gt 0 ]; then
        printf 'plan: skipped features %s (by request%s)\n' "${skipped_features[*]}" \
            "$([ "$tier" != final ] || echo '; a final tier with skipped features fails')"
    fi
    printf 'plan: seed %s for every fault and node choice\n' "${seed:-random}"
    [ "$tier" = day ] || printf 'plan: council-history %s clients, checked for linearizability after the soak\n' "$history_clients"
    for (( index = 0; index < plan_cycles; index++ )); do run_cycle "$index" 0; done
    [ "$quiet_tail" -eq 0 ] || printf 'plan: quiet-tail %s s with no faults, walks or specials after the last cycle\n' "$quiet_tail"
    rm -rf "$evidence"
    exit 0
fi

features_ready=false
history_log=$evidence/history-live.jsonl
trap finish EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP

# Every fault and node choice comes from one seed (#1062). A resumed run
# carries on with its own seed and its place in the sequence.
seed=$(check seed "$evidence" ${seed:+--seed "$seed"}) || fail 'cannot start the seeded fault choices'
say "fault and node choices from seed $seed (--seed $seed repeats them)"

if [ "$resume" = true ]; then
    home=$(meta_get home_path)
    [ "$(meta_get bootstrapped)" != true ] || bootstrapped=true
    discover
    [ "$(meta_get job_soak)" = True ] || fail '--resume needs a job-enabled campaign; start a fresh qualification for this harness'
    [ ! -f "$evidence/jobs/stop" ] || fail 'cannot resume a campaign already asked to drain'
    # A feature dropped at setup stays dropped.
    features_forget_dropped
    generation=$(meta_get generation); generation=${generation:-0}
    slo_generation=$(meta_get slo_generation); slo_generation=${slo_generation:-0}
    first_cycle=$(meta_get cycles); first_cycle=${first_cycle:-0}
    started_at=$(meta_get started_at)
    release_version=$(meta_get release_version)
    [ -z "$soak_bun" ] || [ -n "$release_version" ] || fail "--resume with --soak-bun needs a run that recorded release_version"
    last_event=$(tail -n 1 "$evidence/events.jsonl" | python3 -c 'import json,sys; print(json.load(sys.stdin)["ts"])')
    gap=$(( $(date +%s) - last_event ))
    event --phase pause --duration "$gap" --detail 'resumed after an interruption'
    # Carry on the chaos rotation and the walk count where the run left off.
    chaos_index=$(python3 -c 'import json,sys; print(sum(1 for e in map(json.loads, open(sys.argv[1])) if e.get("phase", "").startswith("fault:chaos-") and "exit" in e))' "$evidence/events.jsonl")
    upgrade_walks=$(python3 -c 'import json,sys; print(sum(1 for e in map(json.loads, open(sys.argv[1])) if e.get("phase") == "upgrade:upgrade"))' "$evidence/events.jsonl")
    node_fault_index=$(python3 -c 'import json,sys; print(sum(1 for e in map(json.loads, open(sys.argv[1])) if e.get("phase", "").startswith("fault:node-") and "exit" in e))' "$evidence/events.jsonl")
    smoker_index=$(python3 -c 'import json,sys; print(sum(1 for e in map(json.loads, open(sys.argv[1])) if e.get("phase", "").startswith("fault:smoker-") and "exit" in e))' "$evidence/events.jsonl")
    job_fault_index=$(python3 -c 'import json,sys; print(sum(1 for e in map(json.loads, open(sys.argv[1])) if e.get("phase", "").startswith("fault:job-") and e.get("settle_seconds") is None))' "$evidence/events.jsonl")
    ingress_rotations=$(find "$tls" -maxdepth 1 -name 'leaf-*' | wc -l | tr -d ' ')
    say "resuming at cycle $first_cycle after a $gap s gap"
    paused=$(python3 -c 'import json,sys; print(sum(e.get("duration", 0) for e in map(json.loads, open(sys.argv[1])) if e.get("phase") == "pause"))' "$evidence/events.jsonl")
    end=$(( started_at + duration + paused ))
    wait_cluster 600 || fail 'the cluster is not healthy; fix it before resuming'
    next_rotation=$(date +%s)
    features_ready=true
else
    start_run
    if [ -n "$home" ]; then
        home=$(cd "$home" && pwd)
        meta notes+ "Adopted the existing home $home instead of bootstrapping"
    else
        bootstrap
    fi
    meta home_path "$home"
    meta bootstrapped "$bootstrapped"
    meta home "\`$home\`"
    discover
    meta lima "$("$limactl" --version)"
    meta guest "$(gsh 1 '. /etc/os-release; printf "%s, kernel %s" "$PRETTY_NAME" "$(uname -r)"')"
    python3 - "$evidence/state.json" "${vm[1]}" "${vm[2]}" "${vm[3]}" <<'PY'
import json, sys
json.dump({"nodes": sys.argv[2:]}, open(sys.argv[1], "w"))
PY
    stop_guest_upgrades
    # Before any VM restart or apt of our own: a resize would cut a running
    # upgrade off, and gdb's apt-get would wait on its dpkg lock.
    wait_for_guest_upgrades stopped
    meta notes+ "Unattended upgrades were off on every guest $upgrade_waited s after they were asked to stop (snapshots/upgrades-stopped-N.txt)"
    [ "$tier" != day ] || resize_nodes
    configure_nodes
    [ "$malloc_points" != true ] || install_gdb
    verify_guest_upgrades_off
    if [ "$tier" = day ]; then
        meta deviations+ 'Log-store A/B (#1417): `soak-quiet` logs about 8 lines a second on node 3 (pinned by `soak-volume=redis`) and nothing queries it; `soak-redis-client` is pinned to node 1 (node.toml `[node.labels] soak-logs = "client"`); each check tails `soak-writer` and `soak-redis-client` through `/v1/logs/entries` on node 2 and node 1, the per-node query `relish logs` fans out to, so node 3'"'"'s log store is never read'
    fi
    apply_workloads
    features_ready=true
    versions=$(node_versions)
    meta versions "$(printf '%s\n' "$versions" | sort | uniq -c | awk '{printf "%s%s x%s", sep, $2, $1; sep=", "}')"
    if [ -n "$soak_bun" ]; then
        # shellcheck disable=SC2086  # one argument per node
        release_version=$(check release-version --soak-bun "$soak_bun" $versions) \
            || setup_fail "no release version to roll back to: the nodes report $(printf '%s' "$versions" | tr '\n' ' ')"
        meta release_version "$release_version"
    fi
    prepare_jobs
    say 'waiting for the baseline to settle'
    open_window baseline
    settle baseline 600 || setup_fail 'the cluster did not settle for the baseline'
    check baseline "$evidence" "$last_snapshot"
    event --phase baseline --verdict ok --detail "${last_snapshot##*/}"
    registry push --tag baseline > "$evidence/snapshots/registry-push-baseline.json" 2>&1 || true
    meta job_soak json:true
    start_jobs
    apply_workloads
    # A full check of the healthy cluster, before the first fault.
    observe heavy || true
    first_cycle=0
    started_at=$(date +%s)
    meta started_at "json:$started_at"
    end=$(( started_at + duration ))
    next_rotation=$(( started_at + rotation ))
fi
[ -n "$jobs_pid" ] || start_jobs
start_council_history

next_light=$(date +%s)
next_malloc=$(date +%s)
next_heavy=$(( $(date +%s) + heavy_every ))
next_slo=$(( $(date +%s) + slo_every / 2 ))
next_hook=$(( $(date +%s) + hook_every ))
index=$first_cycle
# A day tier runs no cycles: its whole length is the wait below.
while [ "$schedule" != none ]; do
    cycle_start=$(( started_at + index * cycle ))
    # A cycle that starts finishes; none starts once the soak time is up,
    # unless the run hasn't yet reached min_cycles.
    if [ "$index" -ge "$min_cycles" ] && { [ "$cycle_start" -ge "$end" ] || [ "$(date +%s)" -ge "$end" ]; }; then break; fi
    [ "$cycle_start" -ge "$(date +%s)" ] || cycle_start=$(date +%s)
    run_cycle "$index" "$cycle_start"
    index=$(( index + 1 ))
    meta cycles "json:$index"
done
current_slot=final
wait_until "$end"
# The last malloc point, with the job load still running (#1417).
[ "$malloc_points" != true ] || run_slot malloc_point 24
if [ "$quiet_tail" -gt 0 ]; then
    # The tail starts when the last cycle has finished, however late, and
    # always runs its full length, once the apps are spread out again.
    rebalance_before_quiet
    quiet_started=$(date +%s)
    say "quiet tail: no faults for $quiet_tail s, so every leak checker arms"
    event --phase quiet --detail "no faults, walks or specials for $quiet_tail s"
    current_slot=quiet
    wait_until $(( quiet_started + quiet_tail ))
    event --phase quiet --verdict ok --duration $(( $(date +%s) - quiet_started ))
fi
# The drain starts once every fault and special is over, and after any quiet
# tail, so the final heavy check sees a drained cluster. A drain timed from
# $end ran inside the last cycle, which can finish after $end: an 8 h final's
# hour-8 graceful stop held the cluster down for the drain's whole allowance
# (#1338).
if [ -n "${jobs_pid:-}" ]; then
    meta job_stop_at "json:$(date +%s)"
    wait_for_job_drain
fi
stop_council_history
check_council_history
observe heavy || true
say "soak finished after $index cycles"
