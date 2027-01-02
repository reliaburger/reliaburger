# shellcheck shell=bash
# The torture history's live log: what the soak asks of the cluster and what
# it breaks, as it happens (docs/design/torture-history.md). Sourced by
# qualify-sustained.sh, which sets:
#   history_tool   torture_history.py
#   history_log    the log, history-live.jsonl in the evidence
#   vm[N]          node N's name
# and defines with_timeout SECONDS COMMAND...
#
# It watches and never takes part: every function here returns 0 whatever
# happens, writes its errors to HISTORY_LOG.err and leaves the caller's output
# alone, and gives up after history_limit seconds. The converter counts those
# errors in the history's first line. A command that only reads costs one `case`, not a Python start.

history_limit=5
history_run() {
    [ -n "${history_log:-}" ] || return 0
    local result=0
    with_timeout "$history_limit" python3 "$history_tool" "$@" < /dev/null 2>> "$history_log.err" || result=$?
    # The start of this line is torture_history.py's ERROR.
    [ "$result" -eq 0 ] || printf 'torture history error: %s exited %s\n' "$1" "$result" >> "$history_log.err" || true
}

# history_ask NODE RELISH-ARGUMENTS...: a relish command is about to run.
# Print the token history_answer takes, or nothing for a command that only reads.
history_ask() {
    local node=$1 word command='' next='' skip=''
    shift
    for word in "$@"; do
        if [ -n "$skip" ]; then skip=; continue; fi
        case $word in
            --output|-o) skip=1 ;;
            -*) ;;
            *) if [ -z "$command" ]; then command=$word; else next=$word; break; fi ;;
        esac
    done
    case $command:$next in
        *:status|*:list|*:pubkey|*:encrypt) return 0 ;;
    esac
    case $command in
        apply|delete|rollback|move|drain|uncordon|fault|test|addresses|gitops|token|secret|ca|identity)
            history_run ask "$history_log" "${vm[node]}" "$@" ;;
    esac
}

# history_answer TOKEN STATUS [WALL_MS]: that command exited with STATUS, just
# now or at WALL_MS.
history_answer() {
    [ -n "$1" ] || return 0
    history_run answer "$history_log" "$1" "$2" ${3:+--at-ms "$3"} > /dev/null
}

# history_call NODE OP FIELD=VALUE...: a change made without `rel`. Prints its token.
history_call() {
    local node=$1 op=$2 field fields=()
    shift 2
    for field in "$@"; do fields+=(--field "$field"); done
    history_run call "$history_log" --op "$op" --node "${vm[node]}" ${fields[@]+"${fields[@]}"}
}

# history_fault_start KIND NODE...: a fault is about to be injected on the
# nodes. Prints the id the other fault functions take.
history_fault_start() {
    local kind=$1 node nodes=()
    shift
    for node in "$@"; do nodes+=(--node "${vm[node]}"); done
    history_run fault "$history_log" start --kind "$kind" ${nodes[@]+"${nodes[@]}"}
}
# history_fault_active ID STATUS: the injection returned STATUS.
history_fault_active() {
    [ -n "$1" ] || return 0
    local outcome=ok
    [ "$2" -eq 0 ] || outcome=unknown
    history_run fault "$history_log" active --id "$1" --outcome "$outcome" > /dev/null
}
# history_fault_start_with KIND NODE FIELD=VALUE...: the same for one node,
# with more said about the fault. A value that is JSON is kept as JSON.
history_fault_start_with() {
    local kind=$1 node=$2 field fields=()
    shift 2
    for field in "$@"; do fields+=(--field "$field"); done
    history_run fault "$history_log" start --kind "$kind" --node "${vm[node]}" ${fields[@]+"${fields[@]}"}
}
# Just before the fault is removed, and once it has gone.
history_fault_clear() { [ -z "$1" ] || history_run fault "$history_log" clear --id "$1" > /dev/null; }
history_fault_end() { [ -z "$1" ] || history_run fault "$history_log" end --id "$1" > /dev/null; }

# The whole history, from the live log and the rest of the evidence, once the
# soak is over and its record is written. It has no say in the result.
history_write() {
    [ -n "${history_log:-}" ] || return 0
    with_timeout 900 python3 "$history_converter" "$evidence" > "$evidence/history-write.log" 2>&1 \
        || printf 'sustained: the torture history could not be written; see %s\n' "$evidence/history-write.log" >&2
    return 0
}
