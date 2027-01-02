# shellcheck shell=bash
# shellcheck disable=SC2154  # the globals are qualify-clean-restore.sh's
# What the clean-machine restore lane notes in the torture history's format
# (docs/design/torture-history.md), for the torture report's promise 10
# (#3421). Sourced by qualify-clean-restore.sh after sustained/history.sh,
# whose history_run does the writing: nothing here can fail the lane, and
# every function returns 0. Needs `helper`, `now_ms`, `node` and `evidence`.
#
# Unlike the soak's, this history is whole as it's written: history_log is
# history.jsonl itself, and the lane's exit closes it.

# rh_open NEW-NODE...: the first line, once the first cluster's names are known.
rh_open() {
    local name names=()
    for name in "${node[@]:1}" "$@"; do names+=(--node "$name"); done
    history_run open "$history_log" --run "clean-restore-$run_id" --harness clean-restore "${names[@]}" \
        --missing "a backup's own time comes from a node's clock" \
        --missing "what runs on each machine, and every reading that failed" \
        --missing "the time each late write was asked for: only that it was there by the reading"
}
rh_close() { [ ! -s "${history_log:-}" ] || history_run close "$history_log"; }

# rh_call OP FIELD=VALUE...: prints the token rh_done takes. The claim is that
# the whole thing is done, not only accepted.
rh_call() {
    local op=$1 field fields=()
    shift
    for field in "$@"; do fields+=(--field "$field"); done
    history_run call "$history_log" --op "$op" --node "${node[1]}" --claim done ${fields[@]+"${fields[@]}"}
}
rh_done() { [ -z "$1" ] || history_run answer "$history_log" "$1" "$2"; }

# rh_contents NAME BEGAN-MS DIGEST ENTRIES: what an app's data was.
rh_contents() {
    [ -n "$3" ] || return 0
    history_run observe "$history_log" --what contents --began-ms "$2" --field "name=$1" --field "digest=$3" --number "entries=$4"
}
# rh_data BEGAN-MS WHEN: the known data of every app, from the lane's own files
# for WHEN, before or after. An app whose file isn't there wasn't read.
rh_data() {
    local began=$1 when=$2 digest entries
    if [ -s "$evidence/files-$when.tsv" ]; then
        read -r digest entries < <(helper tree-digest "$evidence/files-$when.tsv" 2> /dev/null) || digest=
        rh_contents default/cr-files/tree "$began" "$digest" "${entries:-0}"
    fi
    for digest in pg redis; do rh_sum "$digest" "$began" "$evidence/$digest-$when.txt"; done
    # After the restore the lane reads cr-one earlier, and notes it there.
    [ "$when" != before ] || rh_contents default/cr-one/marker "$began" "$(cat "$evidence/one-before.txt")" 1
}
# rh_sum pg|redis BEGAN-MS FILE: FILE holds `ENTRIES DIGEST`.
rh_sum() {
    local entries='' digest=''
    [ -s "$3" ] || return 0
    read -r entries digest < "$3" || true
    [[ $entries =~ ^[0-9]+$ ]] && rh_contents "default/cr-$1/known" "$2" "$digest" "$entries"
    return 0
}
# rh_late APP BEGAN-MS ENTRIES: whether the late write is there, 1 or 0.
rh_late() { rh_contents "default/$1/late" "$2" "$([ "$3" = 1 ] && echo present || echo absent)" "$3"; }

# rh_apps BEGAN-MS: which apps the cluster knows.
rh_apps() {
    local entries
    r apps -o json > "$evidence/.history-apps.json" 2> /dev/null || return 0
    entries=$(helper app-entries "$evidence/.history-apps.json" 2> /dev/null) || return 0
    history_run observe "$history_log" --what apps --began-ms "$1" --field "apps=$entries"
}

# rh_backup BEGAN-MS HOLDS NAME TAKEN-MS: a backup that exists.
rh_backup() {
    [ -n "$3" ] || return 0
    history_run observe "$history_log" --what backup --began-ms "$1" --field "holds=$2" --field "backup=$3" --number "taken_node_ms=$4"
}
# rh_council_backup BEGAN-MS NAME: its time is in its name, as -m and digits.
rh_council_backup() {
    local taken=${2#*-m}
    taken=${taken%%-*}
    [[ $taken =~ ^0*([1-9][0-9]*)$ ]] && rh_backup "$1" settings "$2" "${BASH_REMATCH[1]}"
    return 0
}
# rh_archive BEGAN-MS APP EPOCH MANIFEST: times there are whole seconds.
rh_archive() { [ -z "${3:-}" ] || rh_backup "$1" "default/$2" "$4" "$(( $3 * 1000 ))"; }

# Every machine's power cut and its disk deleted, all at once. It never ends.
rh_destroy() {
    local name names=()
    for name in "${node[@]:1}"; do names+=(--node "$name"); done
    history_run fault "$history_log" start --kind destroyed "${names[@]}"
}
rh_destroyed() { [ -z "$1" ] || history_run fault "$history_log" active --id "$1" --outcome ok > /dev/null; }
