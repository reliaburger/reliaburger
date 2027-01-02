# The 0.4.2 exit test on real machines (run sheet)

**Written 28 December 2026 and rehearsed twice on the QEMU lab** (three
aarch64 nodes): on 29 December on the train with #3331 (image
2026.53.1053), and on 30 December on the frozen train at b19c6b325 (image
2026.53.1081), as the steps are written here. **It ran on the three Wyses
on 30 December 2026 and passed**, on the same build: the record is
`docs/qualification/2026-12-30-v0.4.2-exit-test.md`. Both rehearsals passed
every limit below. The first corrected this
sheet and found five bugs; the second ran with their fixes and needed none
of the first's workarounds. Both are under [What the QEMU rehearsals
found](#what-the-qemu-rehearsals-found). Check each command against `relish
manual` on the build under test. On the Wyses the commands ran as written;
the one change since is `ex-ledger`'s CPU limit, raised from 200m to 500m
because the Wyses throttled it, and not yet run.

It runs after `run-lab.sh`'s `claim` step, from the lab folder, beside the
[hardware lane](../README.md#9-the-hardware-lane). Once it has passed by
hand, its steps belong in `run-lab.sh`.

## What it proves

The plan's exit test (#2114): power off the node running an unreplicated
PostgreSQL. Then:

1. it serves again from another node within its stated window;
2. it has lost no more than its stated interval (`max_loss`);
3. the app has a standby with a current copy again, and the old node
   comes back without starting the app;
4. a second writer never ran.

Two things on top, because they only mean something on real disks:

5. a restore from an archive onto another node (`relish snapshot restore
   --from … --to …`);
6. a rehearsal of that archive (`relish snapshot rehearse`).

The hardware lane (#2656) merged in 0.4.1, so by the plan's question 15
(decided 17 December 2026) the run on the Wyses gates the tag. Rehearse it on
the QEMU lab first: the same steps, with the differences marked.

## The numbers to hold it to

| What | Limit | Where it comes from |
|---|---|---|
| Serving again after the cut | 300 s | 2 min dead in gossip, plus the start; the soak lane's limit |
| Rows lost (`ex-db`) | at most 300 (5 min at one a second) | `max_loss = "5m"` |
| Lines lost (`ex-ledger`) | at most 180 | `max_loss = "3m"`, the shortest window from 0.4.3 (0.4.2's own run had `2m`, so 120) |
| A standby holds a current copy again | 420 s after the failover with a third node to take it; 420 s after power returns with only two | the soak lane's limit |
| Lines the old home wrote after the failover was decided | 0 | "no second writer" |
| A cut-off home stops writing | within 60 s of its last lease renewal (40 to 60 s after the cable comes out) | the writer lease |
| A restore with `--node-is-off` activates | no sooner than 80 s after the home's last lease grant | the lease and its margin (#3331) |

## What it needs

- **Image:** an appliance build of `release-0-4-2` with the whole train on
  it: standby copies (#3259, #3268, #3288, #3298), the writer lease (#3263,
  #3277, #3291, #3293), failover (#3292), restore (#3265, #3311),
  rehearsals (#3278), file owners kept across a move and a failover (#3332,
  #3333), no empty volume in place of a moved one (#3322), the restore
  that waits out the lease (#3331) and the first rehearsal's fixes (#3354,
  #3357, #3358). The frozen train at b19c6b325 has them all. On an older
  build, `relish exec` into these apps fails (#3347) and steps 6 and 7 need
  `--archive` (#3350).
- **relish** from the same commit, with the admin token the claim leaves.
  Steps 2 and 5 take a node away: if `relish` talks to that node, point it
  at another one first (`RELIABURGER_ENDPOINT=https://<address>:9117`), or
  every command in the watch fails.
- **Three nodes, installed and claimed.** QEMU: sections 1 to 4 of the
  [lab's README](../README.md) (five nodes are fine; use three). Wyses:
  `run-lab.sh LABDIR install claim`.
- **An object store every node can reach**, for steps 6 and 7: SeaweedFS on
  the Mac that routes the lab, bound to its lab-side address, with one
  bucket per run, started the way `scripts/release/qualify-clean-restore.sh`
  starts its own on loopback. Each node's Bun gets the endpoint and keys
  from a systemd drop-in, as in that script (`AWS_ENDPOINT`,
  `AWS_ALLOW_HTTP`, `AWS_REGION`, `AWS_ACCESS_KEY_ID`,
  `AWS_SECRET_ACCESS_KEY`). A `file://` destination on one node won't do:
  the restore's target has to read the archive.
- **Snapshots that upload, on every node.** Archives come from the node's
  snapshot schedule, not from the app: each node's `node.toml` needs
  `[storage.snapshots]` with `upload_url = "s3://BUCKET/volumes"` and a
  short `interval_secs` (300 for this run; the appliance ships it as 0,
  which is off). The appliance already has `[security] master_key_path`
  and the same key on every node, from `relish cluster create`; on servers
  you set up yourself, check it: a node without the master key snapshots
  but uploads nothing, and can't open an archive as a restore's target
  (`no_master_key`). Set this before step 1 and restart Bun on each node,
  one at a time.
- **Internet for the nodes**, to pull `postgres:17` (about 150 MB a node
  that runs or stands by for it).
- **Hands (Wyses only):** three moments, each a few seconds: pull a power
  lead, put it back, pull and replace an Ethernet cable. With the plugs
  in `lab.toml`, `hardware/power.py` does the first two, and a `cable_plug`
  or `[router] mac_pf` the third.
- **Time:** about 75 minutes on QEMU, about 90 on the Wyses, half of it
  waiting. The soak must be stopped: a failover kills and moves apps.

## 0. Checks that decide whether this can run at all (5 min)

```sh
cd LABDIR                                  # the lab folder of the install under test
H=REPO/image/lab/hardware; E=results/90-exit-042; mkdir -p $E
S(){ ip=$1; shift; ssh -o ConnectTimeout=5 -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR root@$ip "$@"; }
ADDRS="ADDRESS-1 ADDRESS-2 ADDRESS-3"      # the three machines' addresses, from lab.toml
now(){ date -u +%FT%TZ; }
{ ./relish --version; ./relish nodes; ./relish nodes -o json; ./relish council status; ./relish wtf; ./relish volumes
  for ip in $ADDRS; do S $ip 'hostname; grep IMAGE_VERSION /etc/os-release; findmnt -no FSTYPE -T /var/lib/reliaburger; date -u +%FT%TZ'; done
} 2>&1 | tee $E/00-before.txt
```

Stop here unless all of these hold:

- three nodes alive, no cordon, `wtf` with 0 critical;
- the data filesystem is Btrfs on every node (a standby needs it);
- the three clocks agree with the laptop's to a second or two. Loss is
  counted across machines.

Whether every node can hold a writer lease (#3284: rootful runc) shows in
no command's output. Step 1 is the check: an app that is refused, or never
gets a standby, is the finding. Record it and stop.

## 1. Deploy and let the standbys settle (10 min)

```sh
cp $H/workloads/exit-test.toml $E/ex.toml && ./relish apply -f $E/ex.toml --wait 2>&1 | tee $E/01-apply.txt
./relish exec ex-db -- psql -U postgres -c 'create table t (n bigint primary key, at timestamptz default now(), host text default inet_server_addr()::text)' 2>&1 | tee -a $E/01-apply.txt
# the writer: one row a second, an "ack" only for a row the database confirmed
( n=0; while :; do n=$((n+1)); if ./relish exec ex-db -- psql -U postgres -tAc "insert into t(n) values ($n) returning n" >/dev/null 2>&1; then echo "$(now) ack $n"; else echo "$(now) fail $n"; n=$((n-1)); fi; sleep 1; done ) >> $E/10-db-writer.log &
echo $! > $E/.writer.pid
# "copy 2m 10s old", not "seeding its first copy for ..."
until ./relish inspect ex-db | grep -q 'Standby:.*standby on .*copy .* old'; do sleep 10; done; ./relish inspect ex-db | tee $E/02-inspect-db.txt
until ./relish inspect ex-ledger | grep -q 'Standby:.*standby on .*copy .* old'; do sleep 10; done; ./relish inspect ex-ledger | tee $E/02-inspect-ledger.txt
./relish volumes | tee $E/02-volumes.txt
```

Write down, from `inspect`: **HOME** (where `ex-db` runs), **STANDBY** (its
standby) and **THIRD**, and the same for `ex-ledger`, whose home is often
another node (it was in the rehearsal): step 4 reads the ledger on the node
`ex-ledger` ran on when its home was cut, in step 2 or in step 5. Write down
the leader too (`relish council status`). If HOME is the leader, the run is
the harder case under "What this doesn't cover"; it's worth doing, and the
rehearsal's home was the leader both times and held every limit. Go on only
when both apps show a copy younger than their `max_loss`, and the `Node
loss:` lines say what HOME's death would do: they name the standby the app
fails over onto and the most it loses.

```sh
./relish inspect ex-db | grep -i 'if .* dies' | tee $E/03-prediction.txt
```

Wait a further 5 minutes, so the cut in step 2 lands between two copies and
not just after the first.

## 2. Cut the power to HOME (the exit test; 8 min)

The copy's age at the cut is the loss to expect, so read it first.

```sh
./relish inspect ex-db | grep Standby | tee $E/20-copy-age-at-cut.txt
./relish logs ex-ledger --since 1h > $E/20-ledger-log-before.txt 2>&1
echo "$(now) CUT HOME=<name>" | tee $E/20-cut.txt
```

- **QEMU:** `kill -9 $(cat work/rb<N>.pid)` on the machine running the lab.
- **Wyse:** `$H/power.py <unit> off`, or pull HOME's power lead (H).

Then watch, touching nothing:

```sh
while :; do echo "--- $(now)"; ./relish nodes 2>&1 | tail -4; ./relish move status 2>&1 | tail -3; ./relish inspect ex-db 2>&1 | grep -E 'Standby|Failover|running'; sleep 10; done | tee $E/21-watch.txt
```

Stop the watch (Ctrl-C) once `ex-db` runs on STANDBY and the writer log
shows `ack` lines again. Then:

```sh
{ ./relish move status; ./relish move status -o json; ./relish timeline --app ex-db; ./relish timeline --app ex-ledger; ./relish wtf; ./relish volumes; } 2>&1 | tee $E/22-after-failover.txt
./relish exec ex-db -- psql -U postgres -tAc 'select count(*), min(n), max(n) from t' | tee $E/23-db-rows.txt
```

**Read off:**

- *Time to serve:* the first `ack` after the run of `fail` lines in
  `10-db-writer.log`, minus the time in `20-cut.txt`. Limit 300 s.
- *Loss:* the last `ack N` before the cut, minus `max(n)` at the first read
  after the failover. Limit 300. It should be close to the copy's age in
  `20-copy-age-at-cut.txt`, and the timeline's failover line should give
  the same figure. The writer doesn't renumber: it keeps trying the first
  number that failed, so after the failover the table has a gap, the lost
  rows, between the copy's last number and that one. Count the gap (`select
  max(n) from t where n < <first number acked after the cut>`). A `duplicate
  key` error on the first insert after the failover would mean the new home
  has a row the old home never acknowledged.
- *Decided by the leader:* the timeline says so, and nobody ran `relish
  volumes failover`.
- *Started on the copy, not on nothing:* the row count is the copy's, never
  0. An `ex-db` that came up with an empty table had its volume created
  fresh in place of the standby's copy (#3320): stop and record it. With
  #3322 on the build the new home refuses to start until the copy is there.

## 3. HOME comes back (10 min)

```sh
echo "$(now) POWER BACK" | tee $E/30-power-back.txt
```

- **QEMU:** `./rbnode.sh <N> run`. **Wyse:** `$H/power.py <unit> on`, or the
  power lead back in (H).

```sh
until ./relish inspect ex-db | grep -q "Standby:.*standby on <HOME>.*copy .* old"; do echo "--- $(now)"; ./relish inspect ex-db | grep -E 'Standby|Failover'; sleep 10; done 2>&1 | tee $E/31-rejoin.txt
{ ./relish nodes; ./relish volumes; ./relish move status; ./relish wtf; ./relish timeline --app ex-db; } 2>&1 | tee $E/32-after-rejoin.txt
```

With three nodes the leader gives the app a new standby on THIRD seconds
after the failover, without waiting for HOME, so the `until` above never
ends: wait for `Standby:.*standby on <THIRD>.*copy .* old` instead. HOME is
the standby again only in a cluster with no third node that can take it.

**Read off:**

- a standby holds a copy younger than `max_loss` within 420 s: of the
  failover when it is THIRD, of `30-power-back.txt` when it is HOME;
- HOME never started the app: `relish apps` shows one instance, on STANDBY,
  and HOME's journal says `moves: fenced default/ex-db-0 at epoch N; it
  stops here`;
- `relish volumes` lists HOME's old copy kept aside
  (`<volume>.move-tombstone-<id>-e<epoch>`). A failover's old copy may hold
  the rows the failover lost, so nothing removes it but `relish volumes
  delete`, and the note under `relish volumes` says so.

## 4. No second writer, from the data (5 min)

The ledger app wrote by itself until the power went. Its kept-aside copy on
HOME is a plain file, so root can read it. This step needs `ex-ledger` to
have been on the node that was cut: if its home was another node, step 5
makes the same reading on that node, and this step has nothing to read.

```sh
S <address of HOME> 'find /var/lib/reliaburger -path "*ex-ledger*" -name ledger -exec sh -c "echo == {}; tail -3 {}; wc -l {}" \;' 2>&1 | tee $E/40-home-ledgers.txt
./relish exec ex-ledger -- sh -c 'tail -3 /data/ledger; wc -l /data/ledger; cat /data/starts' 2>&1 | tee $E/41-live-ledger.txt
./relish logs ex-ledger --since 2h > $E/41-ledger-log-after.txt 2>&1
```

**Read off:**

- the last line of the kept-aside ledger on HOME is timed before the cut in
  `20-cut.txt`, and so before the failover the timeline records;
- in the live ledger, every line's hostname changes once, at the failover,
  and no line from the old hostname is timed after the first line from the
  new one;
- the numbers lost (the old copy's last number minus the last number the
  live ledger holds from the old hostname) are at most 120.

After a power cut this can't fail by much: a dead machine doesn't write.
Step 5 is the case where it could.

## 5. The home that is cut off but still running (Wyse: H; 10 min)

This is the case the writer lease exists for: the home is alive, its app is
writing, and the cluster can't reach it. Use `ex-ledger`'s current home
(**LHOME**). If `ex-db` runs there too (it does when step 2 failed it over
onto `ex-ledger`'s home), it fails over with it, and the writer log shows a
second run of `fail` lines: read its time to serve as in step 2.

```sh
echo "$(now) CABLE OUT LHOME=<name>" | tee $E/50-cable-out.txt
```

- **Wyse:** pull LHOME's Ethernet cable (H). Leave it out for **5 minutes**.
- **QEMU:** take the link down inside the VM, not the VM (a paused VM's
  clock stops, which is the one case the lease doesn't cover). The lab has
  no tap device to pull, so, as root on LHOME, from a shell that outlives
  the SSH session:
  `nohup sh -c 'sleep 2; ip link set enp0s1 down; sleep 300; ip link set enp0s1 up' >/dev/null 2>&1 &`

Watch as in step 2 until `ex-ledger` runs elsewhere. Put the cable back,
wait for the node to be alive, then:

```sh
echo "$(now) CABLE IN" | tee $E/51-cable-in.txt
sleep 180
S <address of LHOME> 'find /var/lib/reliaburger -path "*ex-ledger*" -name ledger -exec sh -c "echo == {}; tail -3 {}; wc -l {}" \;; journalctl -u reliaburger --since "-15 min" | grep -i -E "lease|fenc|failed over" | tail -40' 2>&1 | tee $E/52-lhome.txt
{ ./relish timeline --app ex-ledger; ./relish move status; ./relish volumes; ./relish wtf; } 2>&1 | tee $E/53-after.txt
./relish exec ex-ledger -- sh -c 'tail -3 /data/ledger; cat /data/starts' 2>&1 | tee $E/54-live-ledger.txt
```

**Read off:**

- the kept-aside ledger on LHOME stops **within about 60 s of the cable
  coming out** (the lease is 60 s, renewed every 10 s, and the node stops
  the app 10 s before it runs out, so expect 40 to 60 s of lines after
  `50-cable-out.txt`; the rehearsal saw 40);
- its last line is timed **before** the first line the new home wrote. This
  is the test: an overlap is a second writer, and fails the release;
- LHOME stopped the app with no cluster to tell it to, and its journal
  says so at that moment: `writer lease on default__ex-ledger-0 runs out in
  10 s and no leader has renewed it, so its owner stops it now`. `relish
  timeline --app ex-ledger` has the same line as a `stop` event, and one
  more `stop` with the decision `restart.awaits_writer_lease`;
- with the cable back, LHOME doesn't start the app (`moves: fenced … it
  stops here`). It becomes the standby only if no third node took that
  over meanwhile;
- `relish wtf` shows no `crashloop` for either app. It may warn
  `standby_stale` for a few minutes while the new standby takes its first
  copy (about ten minutes in the second rehearsal); it must clear by
  itself.

## 6. Restore from an archive onto another node (10 min)

Needs the object store and the nodes' snapshot schedule from "What it
needs". `<URL>` is `s3://BUCKET/volumes`, and the laptop's `relish` needs
the same `AWS_*` settings as the nodes. The snapshot has to reach the bucket
before the restore: the node uploads on its next sweep, so wait up to
`interval_secs` for the list to show the `exit-042` row. Read the row count
when the snapshot is taken, not after that wait: the writer is still
running. With no `--archive`, the restore takes the newest archive in the
store, which is `exit-042` or a scheduled one taken after it. To restore
`exit-042` itself, add `--archive <KEY>`, the MANIFEST column of its row.

```sh
./relish snapshot create ex-db --volume /var/lib/postgresql/data --name exit-042 2>&1 | tee $E/60-snapshot.txt
./relish exec ex-db -- psql -U postgres -tAc 'select count(*), max(n) from t' | tee $E/61-rows-before.txt
until ./relish snapshot list ex-db --from <URL> | grep -q exit-042; do sleep 10; done   # the archive must be listed before going on
./relish snapshot list ex-db --from <URL> 2>&1 | tee -a $E/60-snapshot.txt
kill $(cat $E/.writer.pid)                                                      # the writer, by its PID
./relish stop ex-db 2>&1 | tee $E/62-restore.txt
./relish snapshot restore ex-db --from <URL> --to <THIRD> 2>&1 | tee -a $E/62-restore.txt
until ./relish move status | grep -q 'archive -> .*completed'; do sleep 5; done
./relish apply -f $E/ex.toml --wait 2>&1 | tee -a $E/62-restore.txt
./relish exec ex-db -- psql -U postgres -tAc 'select count(*), max(n) from t' | tee $E/63-rows-after.txt
{ ./relish inspect ex-db; ./relish volumes; ./relish timeline --app ex-db; } 2>&1 | tee $E/64-after-restore.txt
```

**Read off:** the restore completes with the app still stopped (`relish move
status` says to apply it again), and the apply starts it on THIRD; the row
count is the restored archive's: at least `61-rows-before.txt`, and no more
than the writer's last `ack` (the restore's output names the archive it
took; rows written after that archive are not in it); the old home's volume
is kept aside, not deleted; the standby seeds a whole new copy of the restored
volume and `inspect` says so. The app was stopped and its home alive, so
this restore waits for no lease.

## 7. Rehearse the archive (5 min)

```sh
./relish snapshot rehearse ex-db --from <URL> --validate sh -c 'for i in $(seq 1 30); do pg_isready -U postgres && exit 0; sleep 1; done; exit 1' 2>&1 | tee $E/70-rehearse.txt
{ ./relish volumes; ./relish apps; ./relish wtf; ./relish snapshot rehearsals ex-db; } 2>&1 | tee $E/71-after-rehearse.txt
```

The check runs as soon as the copy's container has started, which is before
PostgreSQL has finished its crash recovery: a bare `pg_isready` fails with
`rejecting connections`, so the check waits for it.

**Read off:** the rehearsal passes; it left no app and no volume behind;
`ex-db` kept running throughout and its row count didn't change.

## 8. Clean up and the record (5 min)

```sh
./relish delete ex-db; ./relish delete ex-ledger
# then every volume `relish volumes` still lists: each app's last volume and one kept-aside copy per move (five and six in the rehearsals)
./relish volumes delete ex-db <VOLUME> -n default --node <NODE> --yes     # --yes: it asks, and refuses without a terminal
{ ./relish volumes; ./relish nodes; ./relish wtf; } 2>&1 | tee $E/80-clean.txt
```

Before the record leaves the laptop, redact MACs, UUIDs, claim keys,
tokens, the object store's keys and home paths, as the earlier lab records
do.

The record's table, one row per line of "The numbers to hold it to", with
the measured value, plus:

- the image version, the relish commit, and which hardware;
- the copy's age at each cut, and the loss the timeline stated against the
  loss counted from data;
- anything `relish wtf` said that wasn't expected;
- what wasn't run, and why.

## What the QEMU rehearsals found

Both ran on the QEMU lab with three aarch64 nodes, and in both HOME was the
leader at each cut. The first, on 29 December 2026 on image 2026.53.1053
(the train with #3331), wrote and read the database's rows with `runc exec`
on the node and named the archive, because of its first two findings. The
second, on 30 December on image 2026.53.1081 (the frozen train at
b19c6b325), ran the steps as written here.

| What | 29 December | 30 December | Limit |
|---|---|---|---|
| Serving again after the power cut | 148 s | 140 s | 300 s |
| Rows lost (`ex-db`) | 59 (copy 1m 12s old at the cut) | 38 (copy 45s old) | 300 |
| Cut-off home's last write after the cable came out | 40 s | 45 s | 60 s |
| Between the cut-off home's last write and the new home's first | 98 s, no overlap | 86 s, no overlap | no overlap |
| Lines lost (`ex-ledger`) | 94 | 98 | 120 |
| Restore of the stopped app onto another node | about 20 s, the archive's rows | under 30 s, the newest archive's rows | none stated |
| Rehearsal | passed, nothing left behind | passed, nothing left behind | passes |

In the second, the cut-off node ran `ex-db` as well as `ex-ledger`: the
database served again 132 s after the link went down.

What the first found in the product, all fixed on the build the second ran:

- `relish exec` into an app with a standby failed (#3347).
- After a failover, a restore or a rehearsal needed `--archive` (#3350).
- `relish wtf` called the failed-over apps a crash loop (#3351).
- The cut-off home's journal had no line for its lease stopping the app
  (#3352).
- `relish volumes` said a failover's kept-aside copy goes after a day
  (#3353).

The second confirmed each fix and found no new bug. Two things it saw that
a reader of the record should expect: `relish wtf` warned `standby_stale`
for both apps for about ten minutes after the second failover, then cleared;
and seconds after the power cut the new leader's journal said `ex-db`
`won't fail over by itself: lab-2 hasn't said it can stop the app`, two
minutes before it failed the app over as it should.

## What this doesn't cover

- **A leader that dies with the home**, on real machines. If HOME is also
  the leader, the new leader counts both waits from its own takeover, so
  the time to serve is longer, and the manual says the 300 s limit may not
  hold. On QEMU it took 148 s. Placement decides whether a run gets this
  case; note which it was.
- **Two homes at once**, a failover with a leader change in the middle, and
  Bun crashing at each phase: the cluster suite and the soak's
  `failover-recovery` profile cover those.
- **A failover by hand** (`relish volumes failover`). One run with
  `failover = "manual"` on `ex-ledger` would cover it: cut the power, wait
  for `relish wtf` to say `failover-withheld`, run the command, expect it to
  refuse until the lease has run out and then succeed.
- **A restore of a running app whose home is powered off** (`relish
  snapshot restore ex-db --from <URL> --to <THIRD> --node-is-off <HOME>`,
  with `failover = "manual"` so the leader doesn't fail over first). One
  run would cover it: cut HOME's power, run the command, and expect it to
  wait in `requested` until gossip has called HOME dead for 30 s, then, with
  #3331 on the build, to hold before activation until HOME has gone 80 s
  without a lease grant (`relish move status` says how long is left). A
  HOME that is cut off rather than off can't renew either, so the same wait
  ends the same way, and its own lease has stopped the app by then. Only a
  HOME that still reaches the leader keeps renewing: the restore is then
  cancelled after 10 minutes, saying HOME isn't powered off.
- **Losing every machine**: the clean-machine drill (#3307) has its own
  script and record.
