#!/usr/bin/env bash
# The rest of the cold-move sheet after move m1 (24 Dec 2026), as run by the laptop session.
set -uo pipefail
cd ~/wyse-lab/lab-v0.4.1c || exit 1
H=~/wyse-lab/plans/helpers; E=results/70-moves
S(){ ip=$1; shift; ssh -o ConnectTimeout=5 -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR root@$ip "$@"; }
ip_of(){ case $1 in wyse-1) echo 10.77.0.11;; wyse-2) echo 10.77.0.12;; wyse-3) echo 10.77.0.13;; esac; }
snap(){ app=$1; tag=$2; ./relish logs $app --since 6h > $E/$tag-$app-log.txt 2>&1
  ./relish exec $app -- cat /data/ledger > $E/$tag-$app-ledger.txt 2> $E/$tag-$app-ledger.err
  ./relish exec $app -- cat /data/starts > $E/$tag-$app-starts.txt 2>> $E/$tag-$app-ledger.err; }
verdict(){ app=$1; tag=$2; cat $E/*-$app-log.txt > $E/.all-$app-log.txt
  python3 -I $H/xt-ledger-check.py $E/$tag-$app-ledger.txt $E/.all-$app-log.txt $E/$tag-$app-starts.txt > $E/$tag-$app-verdict.json 2>&1; echo "exit $?" >> $E/$tag-$app-verdict.json; }
backend(){ for n in wyse-1 wyse-2 wyse-3; do echo "== $n"; S $(ip_of $n) 'btrfs subvolume list / 2>&1 | grep volumes; btrfs qgroup show -re / 2>&1 | grep -E "Qgroupid|volumes"; losetup -a'; done; }
sample(){ app=$1; date -u +%T; ./relish move status; ./relish apps | grep "$app"
  for n in wyse-1 wyse-2 wyse-3; do S $(ip_of $n) "echo \"\$(hostname): \$(runc list 2>/dev/null | grep -c $app) runc instance(s) of $app\""; done; }

# A. after m1
sleep 45; snap mv-sized 26-post; verdict mv-sized 26-post
S 10.77.0.12 'ls -la /var/lib/reliaburger/volumes/default/mv-sized/' > $E/25-source-disk.txt 2>&1
backend > $E/27-backend-after.txt 2>&1

# B. the plain volume: wyse-1 -> wyse-2 (m2)
snap mv-plain 30-pre
( while :; do sample mv-plain; sleep 1; done ) > $E/32-move-watch.txt 2>&1 & W=$!
sleep 4
./relish move default/mv-plain --to wyse-2 > $E/31-move.txt 2>&1
M2=$(sed -n '1s/ .*//p' $E/31-move.txt)
for i in $(seq 1 120); do ./relish move status "$M2" 2>/dev/null | grep -qiE 'completed|cancelled|recovery|released' && break; sleep 2; done
sleep 10; kill $W
./relish move status "$M2" > $E/33-move-final.txt 2>&1; ./relish move status "$M2" -o json > $E/33-move-final.json 2>&1
./relish volumes > $E/34-volumes-after.txt 2>&1
sleep 50; snap mv-plain 36-post; verdict mv-plain 36-post

# C. refusals
{ echo "## move to the node it is on (wyse-3)"; ./relish move default/mv-sized --to wyse-3; echo "exit $?"
  echo "## move to a cordoned node (wyse-1)"; ./relish cordon wyse-1; ./relish move default/mv-sized --to wyse-1; echo "exit $?"; ./relish uncordon wyse-1
  ./relish apps; } > $E/37-refused.txt 2>&1

# D. drain wyse-3 with --move-volumes (mv-sized is on it)
snap mv-sized 40-pre; snap mv-plain 40-pre
./relish apps > $E/41-apps-before.txt 2>&1
( while :; do date -u +%T; ./relish drain status wyse-3; ./relish move status; ./relish apps | grep -E 'mv-|NAME'; sleep 2; done ) > $E/42-drain-watch.txt 2>&1 & W=$!
( sleep 6; ./relish wtf > $E/42b-wtf-during.txt 2>&1; ./relish drain status wyse-3 -o json > $E/42c-drain-status-during.json 2>&1 ) &
./relish drain wyse-3 --move-volumes --timeout 10m > $E/43-drain.txt 2>&1; echo "exit $?" >> $E/43-drain.txt
sleep 4; kill $W
./relish drain status wyse-3 > $E/44-drain-status.txt 2>&1; ./relish drain status wyse-3 -o json > $E/44-drain-status.json 2>&1
{ ./relish nodes; ./relish apps; } > $E/45-nodes.txt 2>&1; ./relish volumes > $E/46-volumes.txt 2>&1
S 10.77.0.13 'runc list' > $E/47-runc-on-drained.txt 2>&1
sleep 60; snap mv-sized 48-post; snap mv-plain 48-post; verdict mv-sized 48-post; verdict mv-plain 48-post

# 6. timeline and wtf, before the uncordon
./relish timeline --since 1h --limit 500 > $E/60-timeline.txt 2>&1; ./relish timeline --since 1h --limit 500 -o json > $E/60-timeline.json 2>&1
./relish timeline --app mv-sized --since 1h --limit 500 > $E/61-timeline-app.txt 2>&1
./relish wtf > $E/62-wtf.txt 2>&1; ./relish wtf -o json > $E/62-wtf.json 2>&1
./relish uncordon wyse-3 > $E/49-uncordon.txt 2>&1
sleep 5; { ./relish nodes; ./relish apps; ./relish wtf | tail -4; } > $E/63-after-uncordon.txt 2>&1
echo done
