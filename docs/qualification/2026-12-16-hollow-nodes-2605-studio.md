# Hollow nodes with #2605 on the 0.4.0 train: 1,000 nodes on the Mac Studio (16 December 2026)

The hollow-node harness on the Mac Studio after
[#2605](https://github.com/reliaburger/reliaburger/issues/2605) was merged
onto the 0.4.0 train: the failure-rumour budget (part 1) and one long-lived
reporting connection per worker (part 2). The maintainer made a 1,000-node
run on the train a condition of landing it there. The
[13 December record](2026-12-13-hollow-nodes-2605-studio.md) ran the same
two commits on their own branch; this runs them on top of the train as it
stands, beside the train without them and the
[v0.3.5 release run](2026-12-01-v0.3.5-hollow-nodes-1000.md#release-run-on-v035-6c930754e).
Like the other hollow-node records, it's a measurement, not a gate.

**Conclusion.** On the train, the council listed the 100 stopped nodes as
down in 6.7 s and 12.2 s in two runs, against 26.9 s for the train without
#2605 and 20.8 s for v0.3.5; every lost replica ran elsewhere in 11.8 s and
13.7 s, against 29.9 s and 22.9 s. In the 12.2 s run 99 of the 100 were
listed down within 6 s and one straggler took the rest. No report failed in
any run, the leader's listen queue was empty in every sample, and the
reporting port held one established connection per node (1,003) with about
1,100 sockets in `TIME_WAIT`, where the train without #2605 left 15,417. The
join, the applies, the Raft commit and council CPU and memory are within
the spread of the other runs. Fleet memory in the first run (11.7 GB) was
well above the others; the second run, back to back with the train without
#2605 on a quieter host, measured 8.0 GB against its 8.2 GB, so #2605
doesn't explain it.

## Method

### Build

- **Code:** branch `0-4-0/2605-failure-detection` at `c60cc40c1`: the train
  `release-0-4-0` at `4c0c5afbf` with `0-4-1/2605-rumour-queue`
  (`71e7eac90`, `d71fef7c9`) merged in, and the compatibility fix that puts
  the change under the train's own protocol bump (64, not 65). Clean
  worktree.
- **Baseline:** the train without #2605, `4c0c5afbf`, detached in a
  worktree of its own.
- **Binaries:** `cargo test --profile hollow --test hollow_nodes --no-run`,
  Rust 1.99.1, `CARGO_INCREMENTAL=0`, a fresh target directory each (5 min
  17 s for the branch). The release script's own build step then found
  nothing to rebuild.

### Runs

`scripts/release/qualify-hollow-nodes.sh --sizes 1000 --ports 36000-48000`,
then `--sizes 500`: the script's settings (60 s steady, 10% churn, a load
stop at 40), as in the v0.3.5 release run and on 13 December. That was run
1. Its fleet memory and its higher load prompted two more 1,000-node runs
back to back about 45 minutes later: the baseline, then the branch again
(run 2). A watcher (part 2's `listen-watch.sh`, every 10 s, as on 13
December) logged the load, the reporting ports' listen queues and their
`ESTABLISHED` and `TIME_WAIT` sockets.

**Plaintext.** The harness has no mTLS mode, so this doesn't measure part
2's per-frame CRL check or its saving on handshakes.

### Host and load

The Mac Studio: Apple M5 Max, 18 logical CPUs, 128 GiB, macOS 27.2. Before
each run a wrapper waited until `rb-wt/QUIET` was gone (another agent's
calibration held it until 01:24 GMT) and the one-minute load was under 4,
then created `QUIET` itself, which pauses the other agents' builds, and
removed it at the end. No power-cut endurance run was going, so no quiet
lock holder was needed.

- **Run 1** started at 01:33:50 GMT with the load at 3.32, but a `rustc`
  and a Python process were each using a whole core
  (`run-1/host-before.log`): builds already under way didn't stop. The load
  reached 11.7 during the 1,000-node run and 12.1 during the 500-node run.
- **Baseline** started at 02:24:06 GMT (load 3.19) and reached 5.04.
- **Run 2** started at 02:27:31 GMT (load 3.69) and reached 6.32.

The v0.3.5 release run reached 3.74; the 13 December run 7.36.

## Results

At 1,000 nodes:

| | v0.3.5 release (4 Dec, `6c930754e`) | #2605 branch (13 Dec, `d71fef7c9`) | Train without #2605 (16 Dec, `4c0c5afbf`) | **Train with #2605, run 1** | **Train with #2605, run 2** |
|---|---|---|---|---|---|
| Start every hollow node | 31.6 s | 31.4 s | 31.2 s | 35.4 s | 30.6 s |
| Join: every hollow node sees every member | 37.1 s | 34.0 s | 38.4 s | 40.4 s | 39.4 s |
| Council lists every node alive, after the last started | 0.3 s | 0.3 s | 0.3 s | 0.3 s | 0.3 s |
| Big apply returns | 20 ms | 17 ms | 19 ms | 17 ms | 22 ms |
| Big apply → every replica running | 9.7 s | 9.2 s | 9.0 s | 10.4 s | 10.7 s |
| Small applies, p50 / p99 | 15 / 40 ms | 15 / 22 ms | 15 / 28 ms | 15 / 20 ms | 15 / 35 ms |
| Raft commit p50 / p99, steady | 16 / 29 ms | 16 / 54 ms | 17 / 36 ms | 16 / 22 ms | 16 / 50 ms |
| Council CPU, steady | 50% | 48% | 50% | 50% | 48% |
| Council RSS, steady | 1,173 MB | 1,216 MB | 1,241 MB | 1,263 MB | 1,247 MB |
| Fleet CPU, steady / churn | 248 / 289% | 229 / 283% | 239 / 266% | 244 / 332% | 236 / 283% |
| Fleet RSS, steady | 7,669 MB | 8,036 MB | 8,181 MB | 11,688 MB | 8,025 MB |
| Runtime wake-up lateness max, steady / churn | 29 / 90 ms | 3 / 63 ms | 9 / 106 ms | 34 / 71 ms | 2 / 42 ms |
| Nodes stopped / replicas lost | 100 / 120 | 100 / 104 | 100 / 104 | 100 / 104 | 100 / 104 |
| **Council lists none of them alive** | 20.8 s | 7.1 s | 26.9 s | **6.7 s** | **12.2 s** |
| **Every lost replica running elsewhere** | 22.9 s | 11.7 s | 29.9 s | **11.8 s** | **13.7 s** |
| Restarted nodes seen alive again | 4.5 s | 2.5 s | 2.4 s | 4.4 s | 2.5 s |
| Report admissions that failed / connection resets | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 |
| Listen queue, deepest sample | not logged | 0 of 128 | 0 of 128 | 0 of 128 | 0 of 128 |
| Reporting port, most `ESTABLISHED` / `TIME_WAIT` | not logged | 1,003 / 952 | 0 / 15,417 | 1,003 / 833 | 1,003 / 1,137 |
| Highest one-minute load (harness) | 3.74 | 7.36 | 5.04 | 11.71 | 6.32 |

100% CPU is one core. "Failed admissions" is the release script's count;
resets are `Connection reset by peer` lines in the fleet log. The baseline's
harness predates part 1's failure timeline, so it has no breakdown below.

The council's view of the 100 stopped nodes, from the first stop, in the
two runs with #2605 (p50 / p90 / max):

| | Run 1 | Run 2 |
|---|---|---|
| Some survivor holds it suspect or worse | 1.2 / 2.2 / 3.8 s | 1.2 / 2.2 / 5.9 s |
| Some survivor holds it dead | 6.5 / 7.0 / 9.1 s | 6.4 / 7.4 / 11.1 s |
| Half the 900 survivors hold it down | 3.3 / 4.3 / 5.9 s | 3.3 / 4.3 / 12.1 s |
| Every survivor holds it down | 8.0 / 9.6 / 11.2 s (99 of 100) | 7.9 / 9.5 / 13.2 s |
| Council stops listing it alive | 3.7 / 4.2 / 6.7 s | 3.2 / 5.2 / 12.2 s |
| Council lists it dead | 7.7 / 8.7 / 9.7 s | 8.2 / 8.7 / 12.2 s |

In run 1 the harness stopped sampling at 12 s, once the council listed
every node dead and every replica ran again; one node was then held down
by all but some of the survivors, which is why that row counts 99. In run 2
the council listed 99 of the 100 down by 6 s; the last was first suspected
only at 5.9 s and listed down at 12.2 s, so its first failed probe came
late. We didn't look further into that one node.

At 500 nodes (run 1), beside the v0.3.5 release run and 13 December:

| | v0.3.5 release | 13 Dec branch | Train with #2605 |
|---|---|---|---|
| Join | 23.9 s | 23.9 s | 22.6 s |
| Big apply → every replica running | 6.9 s | 4.5 s | 5.7 s |
| Small applies, p50 / p99 | 18 / 38 ms | 17 / 21 ms | 15 / 22 ms |
| Raft commit p50 / p99, steady | 18 / 69 ms | 16 / 31 ms | 17 / 56 ms |
| Council CPU / RSS, steady | 26% / 620 MB | 18% / 645 MB | 18% / 660 MB |
| Fleet CPU / RSS, steady | 103% / 3,064 MB | 70% / 3,186 MB | 73% / 3,684 MB |
| Council lists none of the 50 stopped alive | 6.8 s | 6.3 s | 4.8 s |
| Every lost replica running elsewhere | 12.5 s | 11.8 s | 11.3 s |
| Report admissions that failed / resets | 0 / 0 | 0 / 0 | 0 / 0 |
| Highest one-minute load | 3.19 | 7.17 | 12.05 |

## What we learnt

1. **Part 1 holds on the train.** With #2605 the council stopped listing
   the stopped tenth as alive in 6.7 s and 12.2 s; without it, the same
   train took 26.9 s, slower than v0.3.5's 20.8 s. Rescheduling followed:
   11.8 s and 13.7 s against 29.9 s.
2. **Part 2 holds on the train.** One connection per node, an empty listen
   queue and no failed report in every run, including run 1 at a load of
   11.7. The baseline shows what part 2 removes: 15,417 sockets in
   `TIME_WAIT` on the leader's reporting port, one for every recent report.
   Its queue stayed empty too at a load of 5, so, as on 13 December, the
   overflow itself (seen at loads of 12 to 21 on 1 December and on the
   busy laptop on 12 December) wasn't reproduced here; what this shows is
   its cause gone.
3. **No regression found.** Join, applies, Raft commit, council CPU and
   memory sit within the spread of the five runs. Fleet memory in run 1 was
   3.6 GB above the rest; run 2, on a quieter host, matched the baseline
   (8,025 MB against 8,181 MB), so that was the run, not the change. Our
   guess is that a fleet whose runtime falls behind on a loaded host holds
   more queued work, but we didn't measure that.

## What this doesn't prove

- **mTLS.** The harness runs plaintext.
- **The overflow under load.** The runs reached loads of 6 to 12, not the
  12 to 21 of the 1 December runs that first showed it.
- **Repeat runs.** Two runs with #2605 and one without at 1,000 nodes, one
  each at 500. Detection varied from 6.7 s to 12.2 s between two runs of
  the same binary, so one run against one run tells little beyond that.
- **Real hardware.** A thousand hollow nodes in one process on one
  machine; times are upper bounds.

## Raw files

[`2026-12-16-hollow-nodes-2605-studio/`](2026-12-16-hollow-nodes-2605-studio/):
`run-1/` (both sizes), `train-base/` and `run-2/` (1,000 nodes), each with
the harness JSON, `summary.md` (the script's table), `host-before.log`,
`runs.log` and the watcher's `listen-*.log`. The fleet and council logs
stayed out of the repository.
