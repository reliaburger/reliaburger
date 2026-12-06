# shellcheck shell=bash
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
#                                 `meta deviations+ '...'`. A failure stops
#                                 the setup
#   feature_NAME_want             add APP=COUNT to the array `want`: running
#                                 instances the setup waits for, beside the
#                                 soak's own (soak_want)
#   feature_NAME_applied          once the soak's workloads, the feature's
#                                 among them, are running; at setup, after
#                                 each of its two applies. A failure stops
#                                 the setup
#   feature_NAME_cycle INDEX      a slot at the end of cycle INDEX, after its
#                                 special, outside fault windows; a failure
#                                 is a harness-error event and the soak goes on
#   feature_NAME_plan INDEX       for --plan: print the inventory items
#                                 (feature:NAME:WHAT) the cycle slot completes
#                                 at INDEX. It must touch nothing
#   feature_NAME_collect DIR KIND add files to snapshot DIR at each settle and
#                                 heavy check (KIND); the feature's Python
#                                 reads them. A failure is a harness-error event
#   feature_NAME_finish           once, after the last heavy check (or when
#                                 the harness stops early), with the cluster
#                                 still up. A failure is a harness-error event
#
# The harness calls a hook under `||`, where bash ignores `set -e`, so a
# hook returns non-zero itself when a step fails (`gsh 1 '...' || return 1`).
# Hooks use the harness's own helpers: gsh, gsh_in, rel, rel_on, api_get,
# event, meta, check, open_window and close_window. `feature_done NAME WHAT
# [DETAIL]` records that the feature completed inventory item
# feature:NAME:WHAT, which its Python's `required` may owe. The day tier
# runs no features.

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

# The feature names as a JSON list, for metadata.json.
features_json() {
    local name separator= json='['
    for name in ${soak_features[@]+"${soak_features[@]}"}; do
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

features_configure() {
    local name
    for name in $(features_with configure); do
        "feature_${name}_configure" "$1" || setup_fail "feature $name could not configure node $1"
    done
}

features_want() {
    local name
    for name in $(features_with want); do "feature_${name}_want"; done
}

features_applied() {
    local name
    for name in $(features_with applied); do
        "feature_${name}_applied" || setup_fail "feature $name failed once the workloads were running"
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
