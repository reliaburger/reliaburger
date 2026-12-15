# Gossip at 1,000 nodes: where failure detection's time goes (12 December 2026)

Part 1 of [#2605](https://github.com/reliaburger/reliaburger/issues/2605):
at 1,000 hollow nodes the council took about a minute to stop listing a lost
10% as alive, and the suspected cause, never measured, was the gossip rumour
budget: 100 `Dead` rumours, 30 sends each, through 8 slots a datagram. This
record measures where the time goes, then measures the fix. Like the other
hollow-node records, it's a measurement, not a gate.

**Conclusion.** The minute didn't reproduce: on this branch the council
listed all 100 stopped nodes down in 13.7 s and 16.8 s, and in 16.3 s with
six CPU spinners pushing the load average to 20. Of that time, about 1 s is
the harness stopping the nodes and up to 5 s is the first probe failing; the
rest, up to 12 s, is the news spreading. The spread was set by the rumour
budget: every datagram left with all 8 slots full, a failure rumour waited
only about 0.1 s for its first send, but a node held about a hundred fresh
failure rumours at once and the queue deals its slots out round-robin, so each
rumour got a send every few seconds. A deterministic simulation with no CPU in
it shows the same thing: news of 100 failures takes 77 to 88 rounds to reach
every survivor of 1,000, against 7 to 9 for one failure. Letting failure
rumours and urgent refutations fill up to 32 slots a datagram (bytes
permitting) cut the council's time to 7.7 s and 6.6 s (7.6 s with the
spinners) and the simulation's to 21 to 24 rounds, with no rise in fleet
CPU.

What became of the minute isn't settled here: see
[Where the minute went](#where-the-minute-went).

## Method

### Build

- **Code:** branch `0-4-1/2605-rumour-queue`, based on `origin/0-4-0/integration`
  at `ed19c54e827d171794ee44bd62faba40eb468bd6`, plus this change's
  instrumentation (runs 1 to 3) and then its instrumentation and fix (runs 4
  to 6). The working tree was uncommitted during the runs; the commit that
  carries this record is the "after" code, plus a test-only change to
  `tests/gossip_10k.rs` for Clippy.
- **Binary:** `scripts/release/qualify-hollow-nodes.sh`'s own build, `cargo
  test --profile hollow --test hollow_nodes`, Rust 1.98.0,
  `CARGO_INCREMENTAL=0`, a target directory of its own. Run 6 ran the binary
  run 5 built, directly, with the script's settings and environment.

### Instrumentation

Two additions, both in this change:

- **Queue counters** in `GossipStats` (`src/mustard/stats.rs`), bumped by the
  dissemination queue (`src/mustard/dissemination.rs`): per class of failure
  rumour (`Dead`/`Left`, and `Suspect`), how many the queue took, how many
  went out at least once, the wait from queued to first send (total, longest,
  how many over 1 s and over 5 s), the datagram slots they took, and how
  many were retired spent or superseded. Per datagram: how many drew from the
  queue, how many updates they carried, how many left updates behind for lack
  of room, and the queue's length as each was built. Each queued update
  carries the instant it was queued; nothing else changed in the queue for
  runs 1 to 3.
- **A detection timeline** in the hollow-node harness (`tests/hollow_nodes.rs`,
  `churn`): from the moment the harness starts stopping nodes, for each
  stopped node, when some surviving hollow node first holds it `Suspect` or
  worse, when one first holds it `Dead`, when half and then all of the 900
  survivors hold it down, and when the council (the first of its three
  members whose API answers) stops listing it alive and when it lists it
  dead. A thread of its own reads every survivor's roster watch every 500 ms;
  the council is polled every 500 ms. The queue counters are summed over the
  survivors from the stop until the council lists none of the stopped nodes
  alive. All of it lands in the report's `churn.detection`.

### Runs

`scripts/release/qualify-hollow-nodes.sh --sizes 1000 --ports 36000-48000`:
1,000 hollow nodes and a three-member council, 60 s steady, then 10% (100
nodes) stopped by closing their traffic first, as if their hosts lost power.
One size at a time, one run at a time.

| Run | Code | Start (GMT) | Host load |
|---|---|---|---|
| 1 | instrumentation only | 13:58 | quiet: load 6 to 9 from other sessions, 13.3 at most in the churn |
| 2 | instrumentation only | 14:07 | quiet: 7.4 at most in the churn |
| 3 | instrumentation only | 14:15 | six `while :; do :; done` spinners for the whole run: 20.3 at most in the churn |
| 4 | with the fix | 14:36 | quiet: 6.5 at most in the churn |
| 5 | with the fix | 14:45 | quiet: 9.0 at most in the churn |
| 6 | with the fix | 14:49 | six spinners: 14.2 at most in the churn, as the other sessions' load had dropped since run 3 |

Runs 3 and 6 stand in for the shared Mac Studio's load during the
1 December train runs (12 to 19). The spinners started with the run and a
`trap` killed them when it ended.

The simulation is `rounds_until_a_correlated_failure_is_known` in
`tests/gossip_10k.rs`, in a debug build: every node knows every other; for
each dead node one survivor, chosen by a seeded generator, has just suspected
it and queued the rumour; each round every survivor PINGs a random survivor
and every PING draws an ACK, each carrying what the sender's queue selects;
no suspicion timer runs. It counts rounds until every survivor holds every
dead node down. The sizes below came from a temporary sweep over that
function; the committed test checks 30 of 300.

### Host

A MacBook Pro, Apple M2 Max, 12 logical CPUs, 32 GiB, macOS 26.3.1, shared
with other agent sessions (load 5 to 8 from them before the runs). Free disk
121 to 124 GiB.

## Results

Times in seconds from the moment the harness began stopping nodes. "p50 /
max" is over the 100 stopped nodes.

| | 1 | 2 | 3 (loaded) | 4 (fix) | 5 (fix) | 6 (fix, loaded) |
|---|---|---|---|---|---|---|
| Join (every hollow node sees every member) | 33.3 | 35.5 | 33.6 | 31.3 | 35.7 | 37.5 |
| Harness stops the 100 nodes | 1.1 | 1.1 | 1.5 | 1.1 | 1.1 | 1.4 |
| Some survivor holds it suspect, p50 / max | 1.6 / 3.8 | 1.6 / 4.8 | 2.0 / 6.4 | 1.7 / 4.8 | 1.6 / 4.3 | 2.0 / 4.6 |
| Some survivor holds it dead, p50 / max | 7.0 / 8.5 | 7.0 / 9.6 | 7.0 / 11.3 | 6.4 / 10.2 | 7.0 / 9.7 | 6.8 / 9.5 |
| Half the survivors hold it down, p50 / max | 5.4 / 11.8 | 4.8 / 12.8 | 5.3 / 13.5 | 3.8 / 7.0 | 3.8 / 6.4 | 3.6 / 6.3 |
| Every survivor holds it down, p50 / max | none of 100 by 16 s | 12 of 100 by 20 s | 4 of 100 by 19 s | 8.6 / 12.3 | 8.1 / 11.3 | 8.4 / 11.7 |
| **Council stops listing it alive, p50 / p90 / max** | 5.1 / 10.2 / **13.7** | 5.1 / 11.2 / **16.8** | 5.6 / 11.8 / **16.3** | 4.1 / 5.1 / **7.7** | 3.6 / 5.1 / **6.6** | 3.5 / 5.5 / **7.6** |
| Council lists it dead, p50 / max | 9.2 / 14.7 | 9.7 / 16.8 | 9.2 / 16.3 | 8.2 / 11.7 | 8.2 / 11.2 | 8.6 / 11.1 |
| Every lost replica running elsewhere | 16.3 | 20.3 | 18.9 | 14.3 | 12.7 | 13.2 |
| Fleet CPU in the churn phase | 467% | 458% | 500% | 447% | 459% | 500% |

"Council stops listing it alive", at its maximum, is the harness's
`detected_ms`, the "dead detected" column of the earlier records. Suspect
counts as not alive, so the council needs only one of the two rumours about a
node.

The survivors' queues, from the stop until the council listed all 100 down
(rates per survivor, so the windows' different lengths don't matter):

| | 1 | 2 | 3 (loaded) | 4 (fix) | 5 (fix) | 6 (fix, loaded) |
|---|---|---|---|---|---|---|
| Datagrams drawing from the queue, per node per second | 4.68 | 4.53 | 4.52 | 5.03 | 5.03 | 5.04 |
| Updates per datagram | 7.99 | 7.99 | 7.99 | 26.6 | 25.6 | 26.7 |
| Datagrams that left updates behind for lack of room | 100% | 100% | 100% | 100% | 100% | 100% |
| Mean queue length as a datagram was built | 1,089 | 1,103 | 1,102 | 1,070 | 1,062 | 1,068 |
| `Dead` rumours: mean / longest wait for first send, ms | 93 / 3,150 | 96 / 3,499 | 94 / 2,057 | 68 / 516 | 20 / 500 | 53 / 523 |
| `Suspect` rumours: mean / longest wait for first send, ms | 102 / 702 | 102 / 701 | 103 / 705 | 145 / 501 | 146 / 564 | 147 / 532 |
| Failure-rumour sends per node per second | 34.5 | 34.0 | 34.6 | 128.3 | 122.6 | 129.4 |

The longest waits are since each node started, not only in the window.

The simulation, rounds until every survivor holds every dead node down,
seeds 1, 2 and 3:

| Nodes, dead | Before | After |
|---|---|---|
| 1,000, 1 | 8, 7, 9 | 8, 7, 9 |
| 1,000, 10 | 10, 10, 10 and 10, 10, 11 | 9, 9, 9 |
| 1,000, 100 | 78, 77, 87 and 81, 81, 88 | 24, 22, 21 |
| 500, 50 | 39, 31, 35 | 12, 12, 12 |
| 300, 30 | 22, 24, 20 | 8, 8, 8 |

"Before" ran twice at the larger sizes; the probe targets come from the seed,
but each node's relays and the order its table iterates in don't, so runs
differ by a round or a few.

## Where the 14 to 17 seconds went

Before the fix, for the slowest of the 100 nodes:

1. **About 1 s: the harness.** It stops the nodes one after another, and the
   clock starts before the first.
2. **Up to 5 s: the first failed probe.** Each survivor probes a random
   member every 500 ms, so a dead node is probed about twice a second; the
   probe and the indirect probes time out after 400 ms. Every node was held
   suspect somewhere within 3.8 to 6.4 s, half of them within 2 s.
3. **The rest, up to 12 s: the news spreading.** The council saw half the
   nodes go down within about 5 s and the last of them 14 to 17 s in, and 20
   seconds in, most of the hundred still weren't held down by every survivor.

The queue wasn't slow, it was crowded. A failure rumour waited about 0.1 s
for its first send, and almost none waited over a second. But every
datagram left full, with about 1,100 updates queued: up to 200 failure
rumours and, behind them, most of the mass join's `Alive` rumours, still
spending their 30 sends each two to three minutes after the join. Failure
rumours took 34 of each node's 36 to 37 slots a second. Among updates of equal
priority the one with the most sends left goes first, which deals slots out
round-robin, so with about a hundred fresh failure rumours each got a send
every three seconds or so, where one rumour on its own would go out on every
datagram. News that has to double about ten times to reach 1,000 nodes then
takes ten of those three-second steps at each hop's pace. The simulation
isolates exactly this: one failure spreads in 7 to 9 rounds, a hundred in 77
to 88.

The 5 s suspicion timer helps the tail: every survivor that holds a node
`Suspect` declares it `Dead` five seconds later and queues a fresh `Dead`
rumour, which outranks every `Suspect`. That's why the council's last nodes
arrived about when the first `Dead` rumours had spread (the council's
"dead" and "not alive" maxima are equal in runs 2 and 3, and a second apart in
run 1), and why the real fleet beats
the simulation, which runs no timers.

## The fix and after

`MAX_FAILURE_PIGGYBACK_UPDATES` (32): failure rumours (`Suspect`, `Dead`,
`Left`) and urgent refutations may fill up to 32 slots of a datagram, as far
as its 1,400-byte budget allows; ordinary updates still stop at
`MAX_PIGGYBACK_UPDATES` (8). The hollow fleet's 11-byte names fit about 26.
The council then listed all 100 down in 7.7 s and 6.6 s, and 7.6 s
with the spinners, and every survivor held every one down within 11 to 12 s,
where before most were still missing somewhere after 20 s. Fleet CPU in the
churn phase didn't rise (447% and 459% quiet, 500% loaded, against 458% to
467% quiet and 500% loaded before).

Lowering the 30 sends per rumour wouldn't have helped: fresh rumours already
go first, so resends only take slots nothing fresh wants.

## Where the minute went

The issue's "about 60 s" came from the 1 December train runs on the shared
Mac Studio (60.6 s and 45.3 s, load 12 and 19) and the 30 November run
(56.6 s, load 21), in
[the v0.3.5 hollow-node record](2026-12-01-v0.3.5-hollow-nodes-1000.md).
The same record's release run, on the v0.3.5 tag and a quiet Studio, took
20.8 s. This branch took 13.7 s and 16.8 s on a quiet laptop and 16.3 s with
the load at 20, so load as six spinners make it doesn't bring the minute back
on this code. The train runs branched before
[#2592](https://github.com/reliaburger/reliaburger/issues/2592), which moved
Bun's diagnostics to a writer thread so a slow stderr can't stall a runtime
worker, and a churn writes many lines; that's a candidate, not a finding:
nobody has rerun the train runs' code, so this record can't say which of the
changes since removed the minute, or whether the Studio's load differed in
kind from the spinners'.

## What this doesn't prove

- **Real hardware.** A thousand hollow nodes in one process on one laptop,
  sharing it with other sessions. As in every hollow-node record, the times
  are upper bounds.
- **Long names.** The fix helps only where the bytes allow. With 63-byte
  names, IPv6 addresses and a full label set a PING still carries as few as
  one update, before and after.
- **The council's own queues.** The council runs in a process of its own, so
  its counters aren't in these figures; its view is measured through its API.
- **Repeat runs.** Two quiet and one loaded run on each side. The spread
  within each side is small next to the gap between them.
- **Sampling.** The fleet and the council are sampled every 500 ms, so every
  time here is up to half a second late.
- **The join's `Alive` backlog.** About a thousand `Alive` rumours were still
  queued on every node two to three minutes after the join, filling every datagram
  it had room for. Failure rumours outrank them, so they don't slow failure
  detection, but they make every datagram full in steady state. This record
  doesn't change or measure that further.

## Part 2: the leader's report listener (13 December 2026)

Part 2 of [#2605](https://github.com/reliaburger/reliaburger/issues/2605):
at 1,000 hollow nodes the leader's report listener filled its listen queue,
128 of 128 in `netstat -Lan`, because every report opened a TCP connection
of its own, three per node per five-second tick, about 600 a second. The
maintainer chose a long-lived connection per worker over the reporting tree
(#364). This part measures the listener before and after that change.

**Conclusion.** Before, the leader's reporting port carried up to about
14,900 sockets in `TIME_WAIT` at once, a new connection for every report,
and on a busy host the listen queue filled: in one run it sat at 128 of 128
in 30% of the samples, 24,512 reports failed (319 with `Connection reset by
peer`, 12,200 with a connect that timed out because macOS drops a SYN that
finds the queue full) and the run wedged and was killed after 29 minutes.
After, the port held one established connection per node, 1,003 at most,
`TIME_WAIT` peaked at about 1,600 during the join and then settled near 400
(connections retiring at their 50- to 60-second age limit), the deepest
listen queue sampled was 6, and in three of the four runs, two of them
with the load near 40, no report failed. The fourth, at a load of up to
110, failed 4,550 reports and found a bug in the sender's backoff, fixed
before run after-4 (below).

### Method

- **Code:** "before" is this branch at `71e7eac90` (part 1's commit); "after"
  is this change. After-1 to after-3 ran the first version of the change;
  after-4 the final one, which backs off only from a leader it can't reach
  or that stalls (see [The backoff bug](#the-backoff-bug)).
- **Binary:** `cargo test --profile hollow --test hollow_nodes --no-run`,
  Rust 1.98.0, `CARGO_INCREMENTAL=0`, copied aside so the two codes could
  alternate. Each run used `qualify-hollow-nodes.sh --sizes 1000 --ports
  36000-48000`'s settings, run directly by
  [`run-1000.sh`](2026-12-12-gossip-1000-rumour-queue/part-2/run-1000.sh).
- **Listener:** [`listen-watch.sh`](2026-12-12-gossip-1000-rumour-queue/part-2/listen-watch.sh)
  found the council process's TCP listeners with `lsof` and, about every
  two seconds (each pass of `netstat` over a fleet's sockets takes that
  long), logged the one-minute load and, for each member's reporting port,
  its listen queue (`netstat -Lan`, `queued/incomplete/limit`) and its
  sockets in `ESTABLISHED` (the leader's side) and `TIME_WAIT` (either
  side). The busiest port is the leader's.
- **Connections a second:** `netstat -s` reads zero on this macOS for
  every TCP counter, so the accept rate isn't measured directly. A
  connection one side closes sits in `TIME_WAIT` for 30 s
  (`net.inet.tcp.msl` is 15 s), so `TIME_WAIT` sockets on the port divided
  by 30 estimates connections closed a second: 14,900 at most before is
  about 500 a second, against the nominal 600; 1,600 at most after is about
  50 a second during the join, and 400 in steady state about 13 a second,
  near the 1,000 nodes / 50 s age limit's 20.
- **Failed reports:** every report a worker couldn't deliver leaves a
  `report worker: admission at ... failed` line in the fleet's log, which
  `qualify-hollow-nodes.sh` counts; "resets" are those ending `Connection
  reset by peer`. Lines saying "reporting is quiesced" are the harness
  stopping nodes, and aren't counted.
- **Load:** the MacBook was shared with another agent session whose Linux
  VM and builds ran at 4 to 10 cores' worth through the night; runs marked
  "6 spinners" also ran six `while :; do :; done` loops, killed by a
  `trap` when the run ended.

### Results

| Run | Code | Host | Listen queue mean / max, time full | Leader's established, max | `TIME_WAIT` mean / max | Failed reports (resets) | Outcome |
|---|---|---|---|---|---|---|---|
| before-1 | before | other session's VM and build, load up to 63.6 | 73.1 / 128, 30% of samples | 193 | 6,311 / 14,874 | 24,512 (319) | wedged in the deploy; killed after 29 min |
| before-2 | before | quiet, load up to 27.1 | 0 / 0 | 29 | 10,293 / 14,699 | 0 | complete |
| before-3 | before | 6 spinners, load up to 21.4 | 1.7 / 126 | 185 | 10,101 / 14,476 | 0 | complete |
| after-1 | first version | other session, load up to 43.1 | 0 / 0 | 1,003 | 387 / 1,359 | 0 | complete |
| after-2 | first version | quiet, load up to 17.2 | 0 / 0 | 1,003 | 384 / 1,581 | 0 | complete |
| after-3 | first version | 6 spinners and the other session's VM, load up to 110 | 0 / 6 | 1,003 | 465 / 1,223 | 4,550 (17) | gossip never converged; harness stopped |
| after-4 | final | 6 spinners and the other session, load up to 37.9 | 0 / 2 | 1,003 | 427 / 1,218 | 0 | complete |

Means count every sample, including the minute before the fleet starts,
so compare maxima across runs.

Before-1's failures: 11,561 reports not acknowledged (the leader closed the
connection, its ten-second deadline spent waiting for the aggregator's
queue), 10,476 connects that timed out and 1,724 that failed with
`Operation timed out` (SYNs dropped at the full queue), 432 broken pipes,
and 319 resets. Before-2 and before-3 filled nothing much: the problem needs
a busy host, as the 0.3.5 record's release run (1 of 128 at most) had
already shown. Part 1's six runs of this "before" code reported no failed
admissions either.

The harness's own figures (`hollow_summary.py`):

| Run | Join | Council sees all | All replicas | Council CPU, steady | Apply p50 / p99 | Fleet lag max / total, deploy | Dead detected | Rescheduled |
|---|---|---|---|---|---|---|---|---|
| before-2 | 31.8 s | 0.4 s | 13.2 s | 64% | 19 / 67 ms | 14 / 360 ms | 6.2 s | 12.8 s |
| before-3 | 31.1 s | 2.3 s | 11.3 s | 87% | 22 / 97 ms | 17 / 601 ms | 8.8 s | 13.4 s |
| after-1 | 51.9 s | 7.7 s | 15.3 s | 70% | 38 / 71 ms | 41 / 679 ms | 6.0 s | 13.7 s |
| after-2 | 33.3 s | 0.5 s | 12.8 s | 74% | 20 / 36 ms | 3 / 355 ms | 12.5 s | 15.4 s |
| after-4 | 35.0 s | 4.0 s | 16.4 s | 62% | 49 / 104 ms | 194 / 2,965 ms | 92.3 s | 106.0 s |

These follow the host's load more than the code: after-1 started while the
other session's load was at 11 and rising, and after-4 ran at up to 38. In
after-4 the harness took 81.4 s just to stop the 100 nodes (each stop waits
for the hollow runtime's list of running replicas, behind an agent loop the
load had slowed to seconds a turn), and "dead detected" counts from the
first stop, so its 92.3 s is mostly that: the council listed the last node
down 10.9 s after the last stop. After-2's 12.5 s, against 6.2 s to 8.8 s
before and part 1's 6.6 s to 7.7 s, is its slowest node of the hundred; its
median and 90th percentile (3.6 s and 5.1 s) match before-2's (3.6 s and
5.2 s). Failure detection is gossip's, which this change doesn't touch.

### The backoff bug

After-3 ran the first version under the heaviest load of the night (load up
to 110: the six spinners plus the other session's VM at four cores). Gossip
never converged there, so the harness stopped, and 4,550 reports failed:
1,177 not acknowledged, because the overloaded leader closed connections
whose frames it couldn't queue within ten seconds, as before-1's did, and
3,338 refused by the sender itself with "reconnecting ... next try in N ms".
The first version backed off after any failed attempt on a fresh
connection, so one unacknowledged report made the worker drop the rest of
that tick's messages without trying. A leader that answers and then closes
is reachable, though, and backing off from it only loses reports. The final
version backs off only when the connect or the TLS handshake fails or a
frame's deadline passes; `a_leader_that_closes_without_acknowledging_is_dialled_again_at_once`
failed against the first version and passes now. After-4, at up to 38,
failed none.

### What part 2 doesn't prove

- **The accept rate**, which is estimated from `TIME_WAIT`, not counted.
- **Linux.** Its listen queue cap is 4,096, not 128, so the overflow is
  much harder to reach there, before or after; the connection count is the
  same.
- **mTLS.** The hollow fleet runs plaintext, so this doesn't measure the
  handshakes saved (one a minute per node instead of three every five
  seconds) or the per-frame CRL check.
- **Repeat runs.** Three before and four after, on a host whose load came
  and went with another session's work.

## Raw files

[`2026-12-12-gossip-1000-rumour-queue/`](2026-12-12-gossip-1000-rumour-queue/):
each run's `hollow-1000.json` (`run-1` to `run-3` before, `run-4` to `run-6`
after; run 6 ran the binary directly, so it has no `summary.md` row of its
own), `summary.md` (the summary script's tables), and `simulation.md` (the
simulation's output, before and after). The fleet logs (about 0.5 MB each)
stayed out of the repository.

Part 2's files are in
[`2026-12-12-gossip-1000-rumour-queue/part-2/`](2026-12-12-gossip-1000-rumour-queue/part-2/):
for each run, `listen.log` (the watcher's samples), `runs.log` (start, end,
and the failed-report count), `failed-admissions.txt` (the failures by
reason) and, for each run that finished or stopped, `hollow-1000.json`;
`listen-summary.txt` and the three scripts that made them. The fleet and
council logs stayed out of the repository.
