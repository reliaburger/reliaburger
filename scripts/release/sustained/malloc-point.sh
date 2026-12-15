#!/usr/bin/env bash
# One malloc point (#1417, #2946), run as root inside a node over `bash -s`,
# after lines that set `bun_memory_awk` to bun-memory.awk's program and
# `malloc_via` to how to ask Bun:
#
#   gdb     the day tier's hour points: attach gdb to Bun and call glibc's
#           malloc_stats() (to Bun's stderr, so the journal) and
#           malloc_trim(0). gdb stops every Bun thread while it's attached.
#   signal  after a slow-disk fault: send Bun SIGUSR2, which makes it call
#           the same two functions itself and then log a line starting
#           "bun: malloc point on SIGUSR2:". Nothing stops. A Bun that
#           doesn't catch SIGUSR2 (one from before #2946) isn't sent it,
#           because the signal's default action ends the process.
#
# It prints Bun's memory by kind, takes the point, waits about 5 s, prints
# Bun's memory again, then the malloc_stats lines from Bun's journal:
#
#   @@ before   bun_pid and bun_mem_* lines
#   @@ attach   via, start EPOCH, gdb's or Bun's output, exit N, end EPOCH
#   @@ after    bun_pid and bun_mem_* lines
#   @@ stats    Arena N: / system bytes / in use bytes / Total ... lines
#
# sustained_check.py malloc-point turns it into a malloc.jsonl row.
set -u
: "${bun_memory_awk:?bun_memory_awk must hold bun-memory.awk}"
malloc_via=${malloc_via:-gdb}
# The tests point these at a fake /proc and a short wait.
proc=${proc:-/proc}
point_wait=${point_wait:-120}
point_line='bun: malloc point on SIGUSR2:'
pid=$(systemctl show -p MainPID --value reliaburger.service)
memory() {
    echo "bun_pid $pid"
    awk "$bun_memory_awk" "$proc/$pid/status" "$proc/$pid/smaps_rollup" "$proc/$pid/smaps" 2>/dev/null
}
# Whether the process whose /proc status file is $1 catches SIGUSR2
# (signal 12, bit 11 of the SigCgt mask).
catches_usr2() {
    local mask
    mask=$(sed -n 's/^SigCgt:[[:space:]]*//p' "$1")
    [ -n "$mask" ] && (( (16#$mask >> 11) & 1 ))
}
journal_since() {
    journalctl -u reliaburger.service --no-pager -q -o cat --since "$1" 2>/dev/null
}
echo '@@ before'
memory
# journalctl --since reads local time to the second; start a second early.
since=$(date -d '-1 second' '+%Y-%m-%d %H:%M:%S')
echo '@@ attach'
echo "via $malloc_via"
echo "start $(date +%s.%N)"
case $malloc_via in
    gdb)
        timeout 120 gdb -p "$pid" -batch -nx -iex 'set debuginfod enabled off' \
            -ex 'call (void)malloc_stats()' -ex 'call (int)malloc_trim(0)' -ex detach 2>&1 | tail -n 40
        echo "exit ${PIPESTATUS[0]}"
        ;;
    signal)
        if ! catches_usr2 "$proc/$pid/status"; then
            echo "Bun $pid does not catch SIGUSR2: no malloc point handler, not sent"
            echo 'exit 3'
        elif ! kill -USR2 "$pid"; then
            echo 'exit 1'
        else
            # Bun logs its line once malloc_stats and the trim are done;
            # point_wait half-seconds, a minute by default.
            result=124
            for _ in $(seq "$point_wait"); do
                if journal_since "$since" | grep -qF "$point_line"; then result=0; break; fi
                sleep 0.5
            done
            journal_since "$since" | grep -F "$point_line" | tail -n 1
            echo "exit $result"
        fi
        ;;
    *)
        echo "unknown malloc_via $malloc_via"
        echo 'exit 2'
        ;;
esac
echo "end $(date +%s.%N)"
sleep 5
echo '@@ after'
memory
echo '@@ stats'
journal_since "$since" \
    | grep -E '(Arena [0-9]+:|system bytes|in use bytes|Total \(incl\. mmap\):|max mmap (regions|bytes))' \
    | tail -n 200
exit 0
