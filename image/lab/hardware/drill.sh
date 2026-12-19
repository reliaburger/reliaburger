#!/usr/bin/env bash
# drill.sh <address> <name> <kill|reboot>: disrupt one node and time Bun,
# the council's leader and nginx coming back. Run it from the lab folder,
# whose ./relish talks to the cluster; run-lab.sh's drills step does.
# WANT is nginx's full count (6/6, the soak workload's six replicas).
set -uo pipefail
address=$1; name=$2; what=$3
WANT=${WANT:-6/6}
R=./relish
S(){ ssh -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=3 "root@$address" "$@"; }
nginx(){ local out; out=$($R apps 2>&1); awk '$2=="nginx"{print $4}' <<<"$out"; }
leader(){ local out; out=$($R council status 2>&1); awk '/^Leader/{print $2}' <<<"$out"; }
echo "### $(date -u +%FT%TZ) [laptop] drill: $what on $name ($address)"
echo "before: leader $(leader), nginx $(nginx)"
t0=$(date +%s)
case $what in
    kill) S 'kill -9 $(systemctl show -p MainPID --value reliaburger) && echo "bun (reliaburger.service MainPID) killed with SIGKILL"' ;;
    reboot) S 'systemctl reboot'; echo "reboot sent"; sleep 10 ;;
    *) echo "drill.sh: kill or reboot, not $what" >&2; exit 2 ;;
esac
leader_seen=""; bun=""; dipped=""
for _ in $(seq 1 120); do
    sleep 5; el=$(( $(date +%s) - t0 ))
    if [ -z "$bun" ]; then
        s=$(S 'systemctl is-active reliaburger; curl -sk -o /dev/null -w "%{http_code}" https://127.0.0.1:9117/v1/health' 2>/dev/null | tr '\n' ' ')
        case "$s" in "active 200"*) bun=$el; echo "bun active and healthy at +$el s" ;; esac
    fi
    l=$(leader); [ -n "$l" ] && [ "$l" != "$leader_seen" ] && { echo "leader: $l at +$el s"; leader_seen=$l; }
    r=$(nginx); [ "$r" != "$WANT" ] && [ -z "$dipped" ] && { echo "nginx $r at +$el s"; dipped=1; }
    if [ -n "$bun" ] && [ "$r" = "$WANT" ] && [ "$el" -ge 60 ]; then echo "nginx $WANT at +$el s"; echo "drill: PASS"; exit 0; fi
done
echo "after: leader $(leader), nginx $(nginx)"
echo "drill: FAIL (bun ${bun:-not} healthy, nginx $(nginx) after 600 s)"
exit 1
