# Plan: how big the rest of the torture report is

2 January 2027. The [torture report](2026-12-31-plan-torture-report.md) comes
out with the release candidate on **29 January**, and again with 1.0.0, from
**12 February**. Seven of its tests aren't built, and
[#2067](https://github.com/reliaburger/reliaburger/issues/2067) has no
three-node run. The issues still name 12 and 26 February.

This page is from reading the code, the issues and the December records.
**Nothing was run for it.** A time marked "measured" has its source beside it.
Any other time is an estimate, and the first trial run replaces it.

## The short answer

- **Two of the seven share one cluster:** #3415 and #3417. The soak already
  builds that cluster and injects most of the faults, so both join it.
  #3422 is a wrapper around the same run.
- **#3416, #3419, #3421, #3418 and #2067 need runs of their own.** For #3416,
  #3421 and #2067 most of the harness exists.
- **Only #3418 may miss 29 January.** It waits for #3411, which waits for five
  open issues. Everything else waits for a free Studio, a build with the 0.4.3
  fixes, or somebody to write it.
- **"Every test, every night" doesn't fit.** One round of everything is up to
  40 hours of Studio time without the power cuts, and the plan also wants a
  week of those in the same two weeks. A rotation fits (see
  [the Studio's time](#the-studios-time)).

## The seven tests

"Smallest" is the least that lets the report say something true about the
promise. "Writing" is an agent's own time, with the script's unit tests. Trial
runs are extra, and they decide the real date: count three to five for each.

| Issue | Promises | Starts from | Writing | One trial | The run that counts | Waits for |
|---|---|---|---|---|---|---|
| #3415 | 1, 2, 7 | The soak, as a feature that's off by default | 1–2 h | 1 h | 1 h, then 8 h nights | Nothing |
| #3417 | 5, 11 | #3415's client, the soak's request probe | 1 h, and the JSON field's own PR | 1 h | About 2 h alone, then inside #3415's nights | The JSON field's name, before #3410 pins the shape |
| #3416 | 4 | `qualify-failover-recovery.sh`, in rounds | under 1 h | A plain round, 75 min | 11 to 12 h on the Mac, in three runs, and 75 min on Linux | #3385 in the build |
| #3421 | 10 | `qualify-clean-restore.sh`, in a loop | under 1 h | 17 min | 3 h for ten | Nothing. The stale-archive case needs #3367 |
| #3419 | 8 | `job_soak.py`'s ledger, the failover harness's cluster | 1 h | 15 min | 2–4 h | Nothing |
| #3418 | 6, 12 | The soak's upgrade walk, #3411's second build | under 1 h, after #3411 | 20 min | Up to 9 h | **#3411**, so #3404 to #3408 |
| #3422 | none of its own | #3415's one-hour run and the checker | under 1 h | 1 h | 1 h on a Mac, 1 h on Linux | #3415, #3413's checker |
| #2067, three nodes | 3, 7 | `qualify-power-cut-endurance.sh` | 1–2 h | 30 min | A week | Nothing |

What the times rest on:

- **Failover (corrected on 2 January):** in 0.4.3 the profile has 14 scenarios
  in 16 runs and takes about 75 minutes, by its own help. Twelve of the 14 fail
  over. So 108 failovers are nine rounds, in three runs of three on different
  nights, each with its own seed and cluster. In rounds, `leader-lost-waiting`
  runs once instead of three times, and each scenario waits up to a minute
  first. I expect 3.5 to 4 hours for three rounds, and nobody has measured it.
  This page first said 6 hours for all nine, from 0.4.2's twelve scenarios.
- **Restore:** 17 minutes from nothing to checked data, over 4 of them spent
  waiting for the next archive
  ([record](../qualification/2026-12-31-v0.4.2-clean-restore.md)).
- **Upgrades:** the soak upgrades and goes back inside a 20-minute slot, settle
  included. So 50 upgrades are 25 walks: 8.3 hours at most, plus the cluster.
- **Power cuts:** 206 cuts in 24 hours of running on one node, 7 minutes each
  (run 11, on 0.3.1). The power-cut plan counts 9. Three nodes will be slower,
  and nobody has measured it.
- **Deploys:** the soak's slot that rolls two apps took a median of 55 seconds
  ([record](../qualification/2026-12-31-v0.4.2-sustained-v02-fast-rerun.md)).
  A bad deploy takes as long as its health check's patience, which isn't
  measured. 500 deploys in two hours means about six apps at once.

## One by one

### #3415: changes, splits and recovery (promises 1, 2 and 7)

**Exists.** The soak kills Bun on leaders and followers, powers nodes off, takes
away the quorum, powers everything off, delays a link, fills a disk and slows
one. It records all of it, has a seed, and has a client that asks for locks
six times a second through every node.

**Smallest version.** A soak feature, `changes`, that runs only when asked for:

1. A client program on the Mac. Several threads deploy, scale, change a
   setting and change a secret, each through any of the three nodes, for the
   whole run. Each thread owns its apps, so it knows what should be there.
2. After every fault, each accepted change is read back through every node.
3. New faults in the feature's slot: one node cut off, a one-way cut, a node
   that can talk to only one of its two peers, and packet loss. The leader is cut off as often as a
   follower. During a split, each side is asked for a change at the same
   moment.
4. Every copy of the client's apps is read every few seconds, so the history
   shows when each came back.

The one-hour run is the soak's `fast` tier with the feature, and the night is
its 8-hour schedule.

**Then the report says it doesn't cover:** clock jumps; a whole machine frozen;
two faults at once, other than the ones the soak already overlaps; clusters of
five nodes; changes by GitOps. It also says that a fault's order and node
repeat from the seed, and its exact timing doesn't.

**Next, if there's time:** a fault during another, then clock jumps. The soak's
own checks compare clocks, so a clock jump needs those taught about it first.

### #3417: bad deploys (promises 5 and 11)

**Exists.** `soak_ingress_probe.py` polls one blue-green app about once a
second and counts failures. The soak ships one kind of bad version, the one
that never becomes healthy. `tests/suite/rollout_failed.rs` has others.

**Smallest version.** First the fix: `apply --wait` puts "this may be early"
in its JSON, in a PR of its own. Then #3415's client gets a second job: six
apps, rolling and blue-green, one replica and six, each getting good and bad
versions in turn. The bad ones crash at once, crash after a minute, never open
the port, answer 500, or name an image that doesn't exist. A probe asks each app
ten times a second through the ingress and writes down every failure with its
reason. A success is checked by asking which version answers.

Run it alone first for two hours, so that no fault can be blamed. Then it rides
along with #3415's nights: that gives the lost node and the changed leader.

**Not covered:** an image for another architecture, slow answers, traffic from
app to app, load above ten requests a second per app, and ingress through more
than one node.

### #3416: failover (promise 4)

**Exists.** Twelve scenarios, both platforms, a ledger that names every writer,
and a judge. It runs each once, always with the same `max_loss`.

**Smallest version.** `--rounds N --seed S`: the same scenarios in a shuffled
order, with the fault at a random moment; a `max_loss` picked from three values
for each round, the minimum among them; and a history in the checker's format. Two more
scenarios: a second failover back onto the first home, and a full disk on the
standby. Every failover also writes down both clocks before and after.

**Not covered:** PostgreSQL, unless there's a day left for it. The ledger app
flushes every line, which is the harder case for loss, but "the database opens
clean" is a different claim. Also a paused VM, which we don't promise, and real
power cuts, unless the Wyse lab is free.

It can't share #3415's cluster. Each scenario needs a quiet start with a
current standby, and a cut-off home would spoil #3415's recovery times. The
soak's own failovers, a few a night, still go into #3415's history.

### #3421: restore (promise 10)

**Exists.** The whole test: three nodes, files, Redis, PostgreSQL, destroy,
restore, compare. Somebody has to start it, and the nightly doesn't.

**Smallest version, in two parts.**

1. **Today's script in a loop,** with a history line for each backup, restore
   and checksum. No new checks, and it's useful from the first evening.
2. **More state and bad backups.** Before the backup, create one of each: a
   schedule, a namespace with a quota, a token, a secret, a policy, an alert
   and a proposal, and look for each after the restore. Then offer damaged,
   cut-short, wrong-key and wrong-cluster backups to `relish council recover`.
   That command works offline, so each is seconds and needs no cluster.

The issue asks for ten nights in a row. Ten in a row, back to back, in one
evening is the same count. What a night adds is ten different days of the
Mac's own life, and that isn't in the promise. From the candidate to 1.0.0
there are fourteen nights, so the second report can have both.

**Not covered:** destroying the cluster in the middle of a backup, fewer nodes
than before, and object stores other than SeaweedFS.

It shares nothing, since it destroys its cluster. But it only counts data, so
it can probably run while something else does. Its timings then don't count.

### #3419: one-off jobs (promise 8)

**Exists.** The soak's `audit` jobs report each start to a ledger on two nodes
before they do anything. `soak_features` kills and pauses jobs, at no
particular moment. `tests/job_recovery.rs` has chosen moments, on one node
with stand-ins for the rest.

**Smallest version.** A cluster from the failover harness's own functions, and
a ledger that's one small HTTP server on the Mac. Twenty single-task jobs run
at a time, and each sleeps a different fraction of a second before it exits.
One cut then catches some before they end, some as they end and some just
after. That makes 50 cuts cover 1,000 jobs. The cuts rotate over: kill the
worker's Bun, power the worker off, kill the leader, split the worker off.
Scheduled jobs get the same around their minute, 50 times.

**Not covered:** `run_before` jobs in a deploy, and one exact moment in the
code. The attack on "the ledger's write, then the launch" needs a stop in
between, which only a test build has. I'd give that one to #3414 as a planted
bug with a unit test.

"1,000 jobs with a fault" must be said as it is: 1,000 jobs in 50 to 60 cuts.

### #3418: upgrades (promises 6 and 12)

**Exists.** The soak's walk to a second signed build and back, 2 in an hour and
4 in a night, with restarts checked. Kills and power cuts overlap it only by
chance. The made-up level 2 is #3411, and no branch for it exists.

**Smallest version, in two parts,** so that the report has something on the 29th:

1. **Without a format change,** which can start now: 25 walks, each with one
   fault at a random moment, and a version that won't start. That's promise 6.
2. **With level 2,** once #3411 has it: the same loop with its build. Saved
   examples of each format (#3408) are read after each walk. That's promise 12
   as far as it can be known before there is a 1.1.

**Not covered:** `relish os upgrade` on real machines, unless the lab is free,
and every future release. If part 2 isn't ready, the report must say that
promise 12 is a rule with a test of the reader, not of an upgrade.

### #3422: the laptop version

Once #3415 runs, this is about a hundred lines: check memory, disk and tools,
run the one-hour tier on the published release, run the checker, print the
verdict and the seed. It can't be honest before the checker exists. As the plan
says, it's the first to go: without it the report gives #3415's own command.

### #2067 with three nodes (promise 3)

**Exists.** The one-node loop: resumable, seeded, with its own checks for the
writer, Redis, recovery and the disk. Every function takes one node.

**Smallest version.** Three nodes in the same loop, with three kinds of cut:
the whole site, one node, and the whole site with nodes coming back minutes
apart. The same two writers, a check that the council has one leader and three
voters again, and a change through the API before each cut that must be there
afterwards. Full and slow disks come from the soak's own functions. History
lines for each cut and ledger.

**Not covered:** five nodes, cuts aimed at named moments, and the rest of step
2's checks (I3, I8 to I13).

**What a killed VM can and can't show.** This belongs beside the number in the
report, not at its end:

- **It loses what was only in the machine's memory.** So a program that never
  asks for a flush loses data, if the cut comes before the system writes it
  out by itself, some seconds later. The
  [calibration](../qualification/2026-11-18-power-cut-calibration.md) saw that
  loss. A "skip one flush" bug can therefore be caught, but only by a cut soon
  after the write.
- **It may keep what the machine had handed to its disk with no flush after
  it.** A real disk can lose that from its own cache. Nobody has measured what
  happens here: `calibrate.sh --raw` would, and it hasn't run.
- **It never tears a write or breaks a disk.**

**A cheap way to lose unflushed writes on one node,** described and neither
built nor tried. Put Bun's data on a network block device served inside the
same guest by [`nbdkit`](https://libguestfs.org/nbdkit-cache-filter.1.html) with
its `cache` filter. In its default mode the filter keeps writes to itself and
passes them on only when the client asks for a flush. The cache is a
temporary file that a new start doesn't read, so a cut drops everything since
the last flush. It needs one package and one unit that starts before Bun. That's far less than
step 4 of the power-cut plan, which does it with `dm-log-writes` and a thin
pool. The risks to try first: a block device served by the machine that uses it
can hang when memory is short, and its speed would change the recovery times,
so those runs wouldn't count for promise 7.

One node and three nodes at once need about 11 GiB of memory, which the Studio
has.

## What can share a cluster and a run

| Run | Tests | Faults are aimed by |
|---|---|---|
| **A.** The soak with the `changes` feature | #3415, #3417, and a few failovers, jobs and upgrades | The soak's schedule and seed |
| **B.** The failover profile in rounds | #3416 | Its scenarios |
| **C.** The job cuts | #3419 | The jobs' own ends |
| **D.** Upgrade walks | #3418 | The walk's phase |
| **E.** Restore in a loop | #3421 | Everything is destroyed |
| **F.** Power cuts, one and three nodes | #2067 | The seed |

B and C can use one cluster, one after the other, since C only needs three
healthy nodes. That saves four minutes and ties their failures together, so I
wouldn't.

E and F count things. A, B and D also publish times, so they need the Studio to
themselves. **Whether F can run beside another test is the question that
decides the calendar,** and one evening answers it: run A's hour with F going
and without, and compare the recovery times.

## The Studio's time

One round of everything, without the power cuts, in hours: A 8 and 1, #3417
alone 2, B 13 (12 on the Mac and one plain round on Linux), C 4, D 9 at most,
E 3. That's 40 if C and D take their longest.

Between the candidate and 1.0.0 there are fourteen days, 336 hours. A week of
power cuts takes 168 of them if it has the Studio to itself. That leaves 168
hours: four full rounds, or this rotation:

| | |
|---|---|
| Every second night | A |
| Every night | E, one restore |
| Twice | B in three nights, C, D |
| The rest | F |

It fits **only if the two weeks aren't restarted.** A bug that breaks a promise
restarts them, so the reports of the first week matter most, and F should start
on the first day.

Before the 29th each run needs a build. Until the candidate, a history says
what an earlier build did, and the first report has to say which.

## The order I'd build them in

1. **#3415.** #3417 and #3422 stand on it.
2. **#3421, part 1.** It's a loop around a script that works, and its count
   grows from then on.
3. **#3416.** Small, and the promise that hurts most when it breaks.
4. **#2067 with three nodes.** It needs the longest run, so its harness must be
   proven before the candidate's first day.
5. **#3417,** with the JSON field first, because of #3410's date.
6. **#3419.**
7. **#3418, part 1,** then part 2 when #3411 allows.
8. **#3421, part 2,** and **#3422.**

The writing is about 8 hours of one agent's time, and separate pieces can be
written side by side. The trial runs are about 15 to 25 hours on one Studio,
before any run against a planted bug, and they queue behind each other, the gate and everybody's `make ci`. So the
calendar is set by the Studio, not by the writing.

**If the time isn't there,** cut from the bottom: #3422, then #3421's second
part, then the Linux half of #3416. Cut runs before cutting a promise, since an
honest "40 failovers" is worth more than a missing row.

## Decided

2 January 2027, by the reviewing session, for this milestone:

- This session writes them in the order above, each on a branch of its own that
  says it hasn't run. Its other 1.0 work and 0.4.4 come first when it can build.
- Trial runs go into the nights. First #3415, and one evening to see whether
  power cuts can run beside another test.
- **Histories before counts:** a run that doesn't write the
  [history format](../design/torture-history.md) counts for nothing in the
  report.
- #3411 stays with the Studio's session. #3418 is split as described.
- Ten restores in a row for the first report, and ten nights for the second.
- #3415's feature stays out of the release gate for now.
