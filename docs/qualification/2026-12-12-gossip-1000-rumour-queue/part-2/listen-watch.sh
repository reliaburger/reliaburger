#!/usr/bin/env bash
# Watch the hollow council's report listeners during a fleet run (#2605).
# Every second: the one-minute load, each council reporting listener's
# listen queue (netstat -Lan: qlen/incqlen/maxqlen), and how many sockets on
# that port are ESTABLISHED and in TIME_WAIT.
# Usage: listen-watch.sh OUT_FILE
set -u
out=$1
pid=
while [ -z "$pid" ]; do
    pid=$(pgrep -f 'hollow_council_member' | head -1)
    sleep 1
done
ports=
while [ -z "$ports" ]; do
    sleep 2
    ports=$(lsof -a -p "$pid" -iTCP -sTCP:LISTEN -P -n 2>/dev/null \
        | awk 'NR>1 {n=split($9,a,":"); print a[n]}' | sort -n | uniq)
done
first=$(echo "$ports" | head -1)
# TCP listeners per member: Raft (base+1), reporting (base+2), API (base+3).
reporting="$((first + 1)) $((first + 5)) $((first + 9))"
echo "# council pid $pid tcp listeners: $(echo $ports) reporting: $reporting" > "$out"
echo "# time load port listen(q/inc/max) established time_wait" >> "$out"
while kill -0 "$pid" 2>/dev/null; do
    now=$(date +%H:%M:%S)
    load=$(sysctl -n vm.loadavg | awk '{print $2}')
    listen=$(netstat -Lan -p tcp 2>/dev/null)
    sockets=$(netstat -an -p tcp 2>/dev/null)
    for port in $reporting; do
        q=$(echo "$listen" | awk -v p="127.0.0.1.$port" '$2 == p {print $1}')
        est=$(echo "$sockets" | awk -v p=".$port" 'index($4, p) == length($4) - length(p) + 1 && $6 == "ESTABLISHED"' | wc -l | tr -d ' ')
        tw=$(echo "$sockets" | awk -v p=".$port" '(index($4, p) == length($4) - length(p) + 1 || index($5, p) == length($5) - length(p) + 1) && $6 == "TIME_WAIT"' | wc -l | tr -d ' ')
        echo "$now $load $port ${q:-none} $est $tw" >> "$out"
    done
    sleep 1
done
