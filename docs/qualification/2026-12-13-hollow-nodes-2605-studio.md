# Hollow nodes after #2605: 1,000 nodes on a quiet Mac Studio (13 December 2026)

A rerun of the hollow-node harness on the Mac Studio, with both parts of
[#2605](https://github.com/reliaburger/reliaburger/issues/2605) in: the
failure-rumour budget (part 1) and one long-lived reporting connection per
worker (part 2). The [12 December record](2026-12-12-gossip-1000-rumour-queue.md)
measured both on a shared laptop; this puts the same code on the host of the
[v0.3.5 release run](2026-12-01-v0.3.5-hollow-nodes-1000.md#release-run-on-v035-6c930754e),
so the two can be set side by side. Like the other hollow-node records, it's
a measurement, not a gate.

**Conclusion.** At 1,000 nodes the council listed the 100 stopped nodes as
down in 7.1 s, against 20.8 s for v0.3.5 on the same host, and every lost
replica ran elsewhere in 11.7 s against 22.9 s. That's part 1's laptop
result (6.6 s to 7.7 s) reproduced on the Studio. No report failed, the
leader's listen queue never held a connection in any sample, and the
reporting port carried 1,003 established connections at most: part 2's
picture again. Nothing regressed beyond run-to-run noise: the join, the
applies, council CPU and the runtime's wake-up lateness came out the same as
v0.3.5's or better. Council memory is 43 MB (4%) higher and fleet memory
367 MB (5%) higher in steady state. The Raft commit's p99 in steady state
went from 29 ms to 54 ms (p50 16 ms in both), on a host whose load reached
7.4, against 3.7 for v0.3.5.

## Method

### Build

- **Code:** branch `0-4-1/2605-rumour-queue` at
  `d71fef7c9c9f313648dee254aa5388e257e1dff6` ("Reporting: one long-lived
  connection per worker to the leader", protocol 65 on that branch; 64 on
  the 0.4.0 train, which shares the release's one bump), checked out detached
  in a worktree of its own, clean.
- **Binary:** `cargo test --profile hollow --test hollow_nodes --no-run`,
  Rust 1.99.1, `CARGO_INCREMENTAL=0`, a fresh target directory of its own,
  in 4 min 59 s. The release script's own build step then found nothing to
  rebuild.

### Runs

`scripts/release/qualify-hollow-nodes.sh --sizes 1000 --ports 36000-48000`,
then the same with `--sizes 500`: the script's settings (60 s steady, 10%
churn, a load stop at 40), the same as the v0.3.5 release run's. The 1,000-node
run took 182 s, so the 500-node run followed at once. A watcher (part 2's
`listen-watch.sh`, sampling every 10 s as the v0.3.5 release run's watcher
did, not every second) logged the load, the reporting ports' listen queues
and their `ESTABLISHED` and `TIME_WAIT` sockets.

**Plaintext.** The harness has no mTLS mode: council and fleet talk
plaintext, as in every earlier hollow-node record. So this doesn't measure
part 2's saving on TLS handshakes or its per-frame CRL check.

### Host and load

The Mac Studio: Apple M5 Max, 18 logical CPUs, 128 GiB, macOS 27.2. Two
other agents' builds share it and pause while `rb-wt/QUIET` exists. The quiet
lock went up at 12:49 GMT, after this run's own build; the one-minute load
was 18.4 then (mostly that build) and the wrapper waited until it was under
6, which took two minutes. The 1,000-node run started at 12:51:08 GMT with
the load at 4.79, and nothing else used over a core then (`host-before.log`).
The load reached 7.36 during the 1,000-node run and 7.17 during the 500-node
run, against 3.74 and 3.19 in the v0.3.5 release run. Both sizes ended at
12:56:39 GMT and the lock came down.

## Results

At 1,000 nodes, beside the v0.3.5 release run on this host and two of the
12 December laptop runs (a 12-core MacBook Pro, M2 Max, shared with another
session, so their CPU and memory figures aren't comparable with the Studio's):

| | v0.3.5 release, Studio (4 Dec, `6c930754e`) | Part 1 run 5, laptop (12 Dec) | Part 2 after-2, laptop (13 Dec) | **This run, Studio (13 Dec, `d71fef7c9`)** |
|---|---|---|---|---|
| Start every hollow node | 31.6 s | 44.6 s | 44.8 s | 31.4 s |
| Join: every hollow node sees every member | 37.1 s | 35.7 s | 33.3 s | **34.0 s** |
| Council lists every node alive, after the last started | 0.3 s | 0.4 s | 0.5 s | 0.3 s |
| Big apply returns | 20 ms | 36 ms | 20 ms | 17 ms |
| Big apply → every replica running | 9.7 s | 13.5 s | 12.8 s | 9.2 s |
| Small applies, p50 / p99 | 15 / 40 ms | 19 / 39 ms | 20 / 36 ms | **15 / 22 ms** |
| Raft commit p50 / p99, steady | 16 / 29 ms | 19 / 27 ms | 27 / 56 ms | 16 / 54 ms |
| Council CPU, deploy / steady / churn | 50 / 50 / 49% | 65 / 67 / 69% | 68 / 74 / 84% | 47 / 48 / 48% |
| Council RSS, steady | 1,173 MB | 461 MB | 353 MB | 1,216 MB |
| Fleet CPU, join / steady / churn | 198 / 248 / 289% | 253 / 366 / 459% | 252 / 438 / 542% | 179 / 229 / 283% |
| Fleet RSS, steady | 7,669 MB | 5,616 MB | 4,405 MB | 8,036 MB |
| Runtime wake-up lateness, max / total: join | 34 / 1,860 ms | 227 / 4,326 ms | 278 / 5,358 ms | 80 / 1,797 ms |
| deploy | 2 / 273 ms | 6 / 377 ms | 3 / 355 ms | 2 / 248 ms |
| steady | 29 / 1,385 ms | 4 / 1,350 ms | 86 / 1,987 ms | 3 / 1,289 ms |
| churn | 90 / 873 ms | 175 / 1,315 ms | 549 / 8,849 ms | 63 / 490 ms |
| Nodes stopped / replicas lost | 100 / 120 | 100 / 104 | 100 / 104 | 100 / 104 |
| **Council lists none of them alive** | 20.8 s | 6.6 s | 12.5 s | **7.1 s** |
| Every lost replica running elsewhere | 22.9 s | 12.7 s | 15.4 s | **11.7 s** |
| Restarted nodes seen alive again | 4.5 s | 5.5 s | 8.2 s | 2.5 s |
| Report admissions that failed (script's count) | 0 | 0 | 0 | 0 |
| Agent loop turns over 1 s | 134 | — | — | 134 (longest 1,908 ms, all in `deploy_op`) |
| Highest one-minute load (harness) | 3.74 | 9.03 | 15.92 | 7.36 |

100% CPU is one core. Wake-up lateness is how late the fleet process's
runtime woke a 50 ms sleep, summed over each phase (#1412).

The council's view of the 100 stopped nodes, from the first stop (the
harness took 0.6 s to stop them all):

| | p50 | p90 | max |
|---|---|---|---|
| Some survivor holds it suspect or worse | 1.1 s | 2.1 s | 3.2 s |
| Some survivor holds it dead | 6.3 s | 7.3 s | 7.9 s |
| Half the 900 survivors hold it down | 3.2 s | 4.2 s | 5.3 s |
| Every survivor holds it down | 7.9 s | 9.4 s | 10.5 s |
| Council stops listing it alive | 4.1 s | 5.1 s | 7.1 s |
| Council lists it dead | 7.6 s | 9.1 s | 10.1 s |

The reporting listener, from the watcher's 48 samples over the 1,000-node
run: listen queue 0 of 128 in every sample; the leader's port at most 1,003
`ESTABLISHED`, 952 in `TIME_WAIT`. The fleet log has no `Connection reset
by peer` line and no failed admission.

At 500 nodes, beside the v0.3.5 release run:

| | v0.3.5 release | This run |
|---|---|---|
| Join | 23.9 s | 23.9 s |
| Big apply → every replica running | 6.9 s | 4.5 s |
| Small applies, p50 / p99 | 18 / 38 ms | 17 / 21 ms |
| Raft commit p50 / p99, steady | 18 / 69 ms | 16 / 31 ms |
| Council CPU / RSS, steady | 26% / 620 MB | 18% / 645 MB |
| Fleet CPU / RSS, steady | 103% / 3,064 MB | 70% / 3,186 MB |
| Council lists none of the 50 stopped alive | 6.8 s | 6.3 s |
| Every lost replica running elsewhere | 12.5 s | 11.8 s |
| Restarted nodes seen alive again | 1.8 s | 3.7 s |
| Report admissions that failed / loop turns over 1 s | 0 / 0 | 0 / 0 |
| Highest one-minute load | 3.19 | 7.17 |

## What we learnt

1. **Part 1 holds on the Studio.** Failure detection at 1,000 nodes fell from
   20.8 s (v0.3.5, quiet Studio) to 7.1 s, and rescheduling from 22.9 s to
   11.7 s. At 500 nodes, where the rumour budget wasn't the limit, nothing
   moved (6.8 s and 6.3 s).
2. **Part 2 holds on the Studio, at a lower load.** One connection per node,
   an empty listen queue in every sample, no failed reports. The v0.3.5
   release run had no failures on a quiet Studio either: the overflow needs a
   busy host, which this run wasn't, so this confirms part 2 does no harm
   here rather than measuring the overflow again.
3. **No regression found.** Join, apply latency, council CPU and wake-up
   lateness match v0.3.5's or improve. At 500 nodes the restarted nodes took
   3.7 s to be seen again against 1.8 s (at 1,000, 2.5 s against 4.5 s).
   Two more figures moved the wrong way, both
   small and inside what one run against one run can tell: the steady Raft
   commit p99 (29 → 54 ms, p50 unchanged at 16 ms; at 500 nodes it went the
   other way, 69 → 31 ms), and memory, council +43 MB and fleet +367 MB at
   1,000 nodes (+25 MB and +122 MB at 500). Part 2's connections, one per
   node held for up to 60 s, are a plausible source of a few megabytes on
   the council; this record doesn't separate them from the 0.4.0 changes on
   the branch.
4. **The agent loop's slow turns are unchanged**: 134 turns over 1 s at
   1,000 nodes, the same count as v0.3.5's, all in the big deploy's
   `prepare_fresh_instance`.

## What this doesn't prove

- **mTLS.** The harness runs plaintext; part 2's handshake saving and
  per-frame CRL check aren't measured.
- **A busy host.** The load stayed under 7.4. The 1 December train runs
  that first showed the minute and the full listen queue ran at 12 to 19.
- **Repeat runs.** One run at each size. Part 1's laptop runs give a
  spread for detection (6.6 s to 7.7 s after the fix); this run sits in it.
- **A clean before-and-after.** The v0.3.5 tag and `d71fef7c9` differ by
  the whole 0.3.6 and 0.4.0 trains, not only #2605.
- **Real hardware.** A thousand hollow nodes in one process on one machine;
  as in every hollow-node record, times are upper bounds.

## Raw files

[`2026-12-13-hollow-nodes-2605-studio/`](2026-12-13-hollow-nodes-2605-studio/):
`hollow-1000.json`, `hollow-500.json`, `summary.md` (the script's table),
`host-before.log`, `runs.log`, `listen.log` and `listen-500.log`. The fleet
and council logs stayed out of the repository.
