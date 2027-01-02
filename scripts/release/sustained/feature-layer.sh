# shellcheck shell=bash
# shellcheck disable=SC2154  # features_dir, feature_checks_dir and evidence are qualify-sustained.sh's
# The soak's feature layer, sourced by qualify-sustained.sh (the soak
# coverage plan's chunk 0, docs/plans/2026-12-05-plan-soak-coverage.md). It
# lets a feature join the soak from its own files, so the soak's core files
# (qualify-sustained.sh, sustained_check.py, soak-workloads.toml) don't
# change for each one.
#
# A feature is a NAME (lower-case letters, digits and underscores, starting
# with a letter: it becomes part of shell function and Python module names)
# with any of three files:
#
#   sustained/features/NAME.toml  apps, namespaces and policies, applied after
#                                 soak-workloads.toml in name order, at every
#                                 generation; SOAK_GENERATION rolls with the
#                                 soak's own
#   sustained/features/NAME.sh    the hooks below; sourcing it only defines
#                                 functions
#   soak_features/NAME.py         the checker's side: findings, required
#                                 items and gates (sustained_check.py)
#
# Every hook is optional, and each runs for one feature after another in
# name order:
#
#   feature_NAME_configure NODE   before NODE's node.toml is written: add
#                                 `toml-set` assignments to the array
#                                 `settings` (settings+=('section.key=VALUE')),
#                                 set the guest up with `gsh NODE` or
#                                 `gsh_in NODE`, and record each change with
#                                 `meta deviations+ '...'`. A failure is a
#                                 setup failure (below)
#   feature_NAME_want             add APP=COUNT to the array `want`: running
#                                 instances the setup waits for, beside the
#                                 soak's own (soak_want). A failure is a
#                                 setup failure
#   feature_NAME_applied          once the soak's workloads, the feature's
#                                 among them, are running; at setup, after
#                                 each of its two applies. A failure is a
#                                 setup failure
#   feature_NAME_cycle INDEX      a slot at the end of cycle INDEX, after its
#                                 special, outside fault windows; a failure
#                                 is a harness-error event and the soak goes on
#   feature_NAME_budget INDEX     how many seconds cycle INDEX's slot may
#                                 take (feature_budget). Without it, a slot
#                                 gets FEATURE_SLOT_SECONDS
#   feature_NAME_plan INDEX       for --plan: print the inventory items
#                                 (feature:NAME:WHAT) the cycle slot completes
#                                 at INDEX. It must touch nothing
#   feature_NAME_collect DIR KIND add files to snapshot DIR at each settle and
#                                 heavy check (KIND); the feature's Python
#                                 reads them. A failure is a harness-error event
#   feature_NAME_finish           once, after the last heavy check (or when
#                                 the harness stops early), with the cluster
#                                 still up. A failure is a harness-error event
#   feature_NAME_teardown         only when the feature is dropped once the
#                                 cluster runs (below), after its finish:
#                                 remove every app and job it applied, with
#                                 `feature_delete NAME [NAMESPACE/]WORKLOAD...`.
#                                 A failure is a harness-error event
#
# A setup failure (configure, want or applied) stops the soak, unless the
# feature is on probation: its soak_features/NAME.py sets `PROBATION = True`
# (feature_on_probation). Then the failure is recorded on probation, and the
# feature is dropped for the rest of the run: out of soak_features, so no
# hook of its runs again and the core's applies leave its NAME.toml out;
# listed in metadata.json's `dropped_features`, so the checker skips its
# findings and gives it one FAIL (probation) row; and, once the cluster
# runs, finished and torn down, so a half-deployed app doesn't fail the
# soak's own checks. A configure failure comes before the cluster runs: the
# feature's settings for that node are taken back, and those it already
# wrote for an earlier node stay, which every feature keeps harmless (an
# allowlist entry, a label, a provider or a webhook nobody else uses).
# The harness calls a hook under `||`, where bash ignores `set -e`, so a
# hook returns non-zero itself when a step fails (`gsh 1 '...' || return 1`).
# Hooks use the harness's own helpers: gsh, gsh_in, rel, rel_on, api_get,
# event, meta, check, open_window and close_window. `feature_done NAME WHAT
# [DETAIL]` records that the feature completed inventory item
# feature:NAME:WHAT, which its Python's `required` may owe. The day tier
# runs no features.
#
# `--skip-features NAME[,NAME...]` (or SOAK_SKIP_FEATURES) leaves features
# out of a run before anything else happens (feature_skip): none of their
# hooks, manifests or plan lines run. metadata.json's `skipped_features`
# lists them, and the checker records each as MISSING (skipped), so a final
# tier with a skipped feature fails.

# A feature named in FEATURES_BY_REQUEST runs only with
# `--with-features NAME[,NAME...]` (feature_ask). Without it the run is as if
# the feature's files weren't there: no hook, no plan line, no inventory item.
FEATURES_BY_REQUEST=(changes)

# A cycle slot has a budget, so one slow feature can't push every later
# fault and check back (6 December's fast tier spent 24 minutes on its first
# ten-minute cycle). A hook bounds each wait by `feature_time_left` and
# records it when it gives up; the harness records each slot's length as a
# `slot:feature-NAME` event, `overrun` when it went past its budget. Outside
# a slot (setup, collect, finish) there is no deadline.
FEATURE_SLOT_SECONDS_COMPRESSED=180
FEATURE_SLOT_SECONDS_FULL=600
feature_deadline=

# feature_budget NAME INDEX: the seconds NAME's slot in cycle INDEX may take.
feature_budget() {
    if declare -F "feature_${1}_budget" > /dev/null; then
        "feature_${1}_budget" "$2"
    elif [ "${schedule:-full}" = compressed ]; then
        echo "$FEATURE_SLOT_SECONDS_COMPRESSED"
    else
        echo "$FEATURE_SLOT_SECONDS_FULL"
    fi
}

# feature_time_left: the seconds the running slot has left (never below 0),
# or a day outside a slot.
feature_time_left() {
    local left
    [ -n "${feature_deadline:-}" ] || { echo 86400; return 0; }
    left=$(( feature_deadline - $(date +%s) ))
    echo $(( left > 0 ? left : 0 ))
}

# feature_wait SECONDS: SECONDS, or less when the slot has less left.
feature_wait() {
    local left
    left=$(feature_time_left)
    echo $(( $1 < left ? $1 : left ))
}

# feature_names DIRECTORY...: every feature name in the directories, once
# each, in name order. Fails on a file whose name can't be a feature's.
feature_names() {
    local directory file name names=
    for directory in "$@"; do
        [ -d "$directory" ] || continue
        for file in "$directory"/*.toml "$directory"/*.sh "$directory"/*.py; do
            [ -f "$file" ] || continue
            name=${file##*/}
            name=${name%.*}
            case $name in _*|test_*) continue ;; esac
            if ! [[ $name =~ ^[a-z][a-z0-9_]*$ ]]; then
                printf 'soak feature %s: a name is lower-case letters, digits and underscores, starting with a letter\n' "$file" >&2
                return 1
            fi
            names+="$name"$'\n'
        done
    done
    [ -z "$names" ] || printf '%s' "$names" | LC_ALL=C sort -u
}

# Source each feature's hooks (soak_features holds the names).
feature_load() {
    local name
    for name in ${soak_features[@]+"${soak_features[@]}"}; do
        # shellcheck source=/dev/null
        if [ -f "$features_dir/$name.sh" ]; then . "$features_dir/$name.sh"; fi
    done
}

# features_with HOOK: the features that define HOOK, one a line.
features_with() {
    local name
    for name in ${soak_features[@]+"${soak_features[@]}"}; do
        if declare -F "feature_${name}_$1" > /dev/null; then echo "$name"; fi
    done
}

# features_json NAME...: the names as a JSON list, for metadata.json.
features_json() {
    local name separator= json='['
    for name in "$@"; do
        json+="$separator\"$name\""
        separator=', '
    done
    printf '%s]\n' "$json"
}

# The features' TOML files, in name order.
feature_manifests() {
    local name
    for name in ${soak_features[@]+"${soak_features[@]}"}; do
        if [ -f "$features_dir/$name.toml" ]; then echo "$features_dir/$name.toml"; fi
    done
}

feature_done() {
    event --phase "feature:$1:$2" --verdict ok ${3:+--detail "$3"}
}

# feature_on_probation NAME: whether soak_features/NAME.py sets
# `PROBATION = True` at the start of a line, as the checker reads it.
feature_on_probation() {
    local module=$feature_checks_dir/$1.py
    [ -f "$module" ] && grep -Eq '^PROBATION[[:space:]]*=[[:space:]]*True[[:space:]]*(#.*)?$' "$module"
}

# feature_setup_failed NAME STAGE REASON: stop the setup, or drop a feature
# on probation.
feature_setup_failed() {
    feature_on_probation "$1" || setup_fail "$3"
    feature_drop "$@"
}

# feature_forget NAME: take NAME out of soak_features, so none of its hooks
# runs again and feature_manifests leaves its TOML out.
feature_forget() {
    local each kept=()
    for each in ${soak_features[@]+"${soak_features[@]}"}; do
        [ "$each" = "$1" ] || kept+=("$each")
    done
    soak_features=(${kept[@]+"${kept[@]}"})
}

# feature_ask [NAME,NAME...]: forget every feature that runs only by request
# and isn't named. Fails on a name that isn't one of them.
feature_ask() {
    local name names
    IFS=, read -r -a names <<< "$1"
    for name in ${names[@]+"${names[@]}"}; do
        [ -n "$name" ] || continue
        if ! [[ " ${FEATURES_BY_REQUEST[*]} " == *" $name "* && " ${soak_features[*]-} " == *" $name "* ]]; then
            printf 'soak feature %s: not one that runs by request\n' "$name" >&2
            return 1
        fi
    done
    for name in "${FEATURES_BY_REQUEST[@]}"; do
        [[ ",$1," == *",$name,"* ]] || feature_forget "$name"
    done
}

# The by-request features a resumed run had when it started, comma-separated.
features_asked_before() {
    python3 -c 'import json, sys
ran = json.load(open(sys.argv[1])).get("features") or ()
print(",".join(name for name in sys.argv[2:] if name in ran))' \
        "$evidence/metadata.json" "${FEATURES_BY_REQUEST[@]}" 2> /dev/null
}

# feature_skip NAME[,NAME...]: leave each named feature out of the run, by
# request, and list it in the array `skipped_features`. Fails on a name that
# isn't one of soak_features.
skipped_features=()
feature_skip() {
    local name names
    IFS=, read -r -a names <<< "$1"
    for name in ${names[@]+"${names[@]}"}; do
        [ -n "$name" ] || continue
        if ! [[ " ${soak_features[*]-} " == *" $name "* ]]; then
            printf 'soak feature %s: no such feature to skip\n' "$name" >&2
            return 1
        fi
        feature_forget "$name"
        skipped_features+=("$name")
    done
    if [ "${#skipped_features[@]}" -gt 0 ]; then
        # shellcheck disable=SC2207  # feature names have no spaces or globs
        skipped_features=($(printf '%s\n' "${skipped_features[@]}" | LC_ALL=C sort -u))
    fi
}

# The features a resumed run skipped when it started, comma-separated.
features_skipped_before() {
    python3 -c 'import json, sys; print(",".join(json.load(open(sys.argv[1])).get("skipped_features") or ()))' \
        "$evidence/metadata.json" 2> /dev/null
}

# feature_drop NAME STAGE REASON: record the failure on probation, forget
# NAME and list it in metadata.json's dropped_features; past the configure
# stage, run its finish and teardown hooks.
feature_drop() {
    local name=$1 stage=$2 reason=$3 dropped hook status
    record_failure "feature-$name" "dropped at setup ($stage): $reason" "${last_snapshot:-}" '' '' probation
    event --phase "feature:$name" --verdict fail --detail "dropped at setup ($stage): $reason"
    dropped=$(python3 - "$evidence/metadata.json" "$name" "$stage" "$reason" <<'PY'
import json, sys
path, name, stage, reason = sys.argv[1:]
try:
    dropped = json.load(open(path)).get("dropped_features") or {}
except (OSError, ValueError):
    dropped = {}
dropped[name] = {"stage": stage, "reason": reason}
print(json.dumps(dropped, sort_keys=True))
PY
) && meta dropped_features "json:$dropped"
    feature_forget "$name"
    [ "$stage" != configure ] || return 0
    for hook in finish teardown; do
        declare -F "feature_${name}_$hook" > /dev/null || continue
        status=0
        "feature_${name}_$hook" || status=$?
        [ "$status" -eq 0 ] || event --phase harness-error --target "feature-$name" --exit "$status" --detail "$hook"
    done
}

# A resumed run leaves out the features it dropped before.
features_forget_dropped() {
    local name
    for name in $(python3 -c 'import json, sys; print(" ".join(json.load(open(sys.argv[1])).get("dropped_features") or ()))' \
        "$evidence/metadata.json" 2> /dev/null); do
        feature_forget "$name"
    done
}

# feature_delete NAME [NAMESPACE/]WORKLOAD...: `relish delete` each of a
# feature's apps or jobs (in `default` without a NAMESPACE), for its
# teardown hook. Tries every one, keeps the output in
# $evidence/features/NAME-teardown.log and fails if any delete did.
feature_delete() {
    local name=$1 workload status=0 log
    shift
    mkdir -p "$evidence/features" || return 1
    log=$evidence/features/$name-teardown.log
    for workload in "$@"; do
        case $workload in
            */*) rel delete "${workload#*/}" --namespace "${workload%%/*}" >> "$log" 2>&1 || status=1 ;;
            *) rel delete "$workload" >> "$log" 2>&1 || status=1 ;;
        esac
    done
    return "$status"
}

# A hook that fails takes back what it added to `settings` or `want`.
features_configure() {
    local name kept
    for name in $(features_with configure); do
        kept=(${settings[@]+"${settings[@]}"})
        "feature_${name}_configure" "$1" && continue
        settings=(${kept[@]+"${kept[@]}"})
        feature_setup_failed "$name" configure "feature $name could not configure node $1"
    done
}

features_want() {
    local name kept
    for name in $(features_with want); do
        kept=(${want[@]+"${want[@]}"})
        "feature_${name}_want" && continue
        want=(${kept[@]+"${kept[@]}"})
        feature_setup_failed "$name" want "feature $name could not say what it waits for"
    done
}

features_applied() {
    local name
    for name in $(features_with applied); do
        "feature_${name}_applied" || feature_setup_failed "$name" applied "feature $name failed once the workloads were running"
    done
}

features_collect() {
    local name status
    for name in $(features_with collect); do
        status=0
        "feature_${name}_collect" "$1" "$2" || status=$?
        [ "$status" -eq 0 ] || event --phase harness-error --target "feature-$name" --exit "$status" --detail "collect $2"
    done
}

features_finish() {
    local name status
    for name in $(features_with finish); do
        status=0
        "feature_${name}_finish" || status=$?
        [ "$status" -eq 0 ] || event --phase harness-error --target "feature-$name" --exit "$status" --detail finish
    done
}
