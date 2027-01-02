# From one edit to a verdict: first, provisional numbers

31 December 2026, 23:04 to 23:35 UTC. How long it takes from changing one
environment variable to knowing whether it worked, and where the time goes.
Part of [#3373](https://github.com/reliaburger/reliaburger/issues/3373).

> **Replaced by the [quiet run](2027-01-01-edit-to-verdict.md) of 1 January 2027.**
>
> **Status: provisional.** Other builds ran on the host throughout (load
> average 8 to 24 on 18 cores), our own measurements
> [overlapped](#the-runs-overlapped), and runc and k3s ran on one node only.
> The final record needs a quiet host and three runc nodes.
>
> - On runc, the default runtime, one edit took a median of **10.2 s** on one
>   node (p95 12.2 s). Our own work was 0.4 s of it. The rest is waiting.
> - The same edit on **k3s took 0.55 s**. k3s is faster, though its verdict
>   [proves less](#what-each-verdict-proves).
> - **The state reports set the pace.** Every runc edit needs two, and they are
>   5.00 s apart. About 7.7 s of the median edit waits for one or the other.
>   [#3374](https://github.com/reliaburger/reliaburger/issues/3374) should take
>   the report first.
> - **Each boot is different.** On one runc node, four boots gave medians from
>   9.2 to 17.3 s ([below](#one-boot-measures-one-alignment)).
> - A health check that always fails is only explained **a minute** after its
>   first failed probe.
> - The proposed 0.4.3 target is the working one, measured on runc
>   ([below](#the-target)). The maintainer confirms or changes it.

## The loop

`relish apply --wait` (or `kubectl apply`, then `kubectl rollout status`), 20
edits a cell, in seconds:

| Cell | Median | p95 | Range | Host load |
|---|---|---|---|---|
| Process runtime, one node | 4.55 | 8.06 | 2.04 to 10.06 | 9 to 24 |
| Process runtime, three nodes | 7.07 | 10.08 | 5.06 to 10.11 | 11 to 18 |
| runc, one node | 10.22 | 12.24 | 7.20 to 12.25 | 9 to 23 |
| runc, one node, `relish build` first | 15.17 | 18.34 | 11.14 to 21.55 | 8 to 11 |
| k3s, one node | 0.55 | 0.62 | 0.52 to 0.63 | 11 to 15 |
| runc and k3s, three nodes | not measured | | | |

`relish build` was a median of 5.0 s of its row: a two-line Dockerfile that
adds one page to BusyBox, for both of the default platforms
([#3376](https://github.com/reliaburger/reliaburger/issues/3376)). The process
runtime runs no images, so it has no build cells.

### What each verdict proves

| One edit, one node | Median | p95 | What it proves |
|---|---|---|---|
| runc: the node first routes to the new instance | 4.46 | 7.35 | The new version can be reached through the service |
| runc: `relish apply --wait` | 10.22 | 12.24 | That, and the old instance has stopped and every node routes to the new one |
| k3s: `kubectl rollout status` | 0.55 | 0.62 | The new pod is available. Not that the Service has switched to it, or that the old pod has stopped |

We don't give a ratio, because no two rows time the same thing. The script now
times one that does: it asks the app's service from every node, and records the
first answer with the new value and the last with the old. The runs above were
made before it could. A first try on 1 January, on one node:

| From the edit to... (median, s) | runc, four boots of 5 edits | k3s, 10 edits |
|---|---|---|
| The verdict | 9.2 to 17.3 | 0.62 |
| The first answer from the new version | 3.8 to 8.3 | 1.80 |
| The last answer from the old version | 4.0 to 8.3 | 0.59 |
| Requests that got no answer | none | 7 to 10 in every edit |

k3s is still faster, by this measure too. But `rollout status` answered about
1.2 s before the Service led to the new pod, and in between every connection was
refused or timed out. On runc no request failed. This was a try of the script
on a busy host (load 23 for k3s, 11 to 19 for runc), with one replica on one
node: the final run has to repeat it before anyone quotes it.

## Where the time goes

A stage starts where the last one ended, so an edit's stages add up to its
total. Median seconds, and the share of all the cell's time in brackets:

| Stage | Waits | runc, one node | Process, one node | Process, three nodes |
|---|---|---|---|---|
| Sending the edit, and the council's commit | | 0.18 (2%) | 0.02 (0%) | 0.05 (1%) |
| The leader's tick starts the rollout | 2 | 0.92 (9%) | 1.06 (17%) | 1.15 (15%) |
| The node's poll finds its placement | 3 | 0.01 (0%) | 0.02 (2%) | 2.02 (28%) |
| The old instance stops (stop-first) | 6 | | 0.02 (0%) | 0.02 (0%) |
| The new instance starts | | 0.20 (2%) | 0.16 (3%) | 0.17 (2%) |
| It passes its check, and the next report names it | 1, 4 | 2.68 (27%) | | |
| The tick and the poll that route to it | 2, 3, 4 | 1.07 (9%) | | |
| Every node confirms it dropped the old one, which drains and stops | 5, 6 | 2.10 (21%) | | |
| The old address is released, and the deploy ends | 7 | 0.08 (1%) | 0.00 (0%) | 0.00 (0%) |
| The next report reaches the leader | 1, 8 | 1.75 (20%) | 2.30 (51%) | 2.77 (38%) |
| The leader's tick finishes the rollout | 2 | 0.05 (4%) | 1.02 (13%) | 1.05 (8%) |
| `apply --wait` asks again | 9 | 0.69 (6%) | 0.70 (13%) | 0.58 (7%) |

The shares add up to 100%, give or take rounding. The medians don't add up to
the median of the whole, because each row's median comes from a different edit.
Two stages that took no time in any cell are left out.

### Two reports, one period apart

On runc the leader needs two reports from the node: one that names the new
instance, and one that says the step is finished. In all 40 runc edits, with
and without a build, they arrived 5.00 s apart, give or take 0.01. Routing,
the drop, the drain and the address release all fit inside that one period.

So a wait can't be subtracted from the loop. Make the drop instant, and here
the second report still comes 5 s after the first. From the new instance's
start to that second report is a median of 7.7 s out of 10.2, so the reports
set the pace for three quarters of the loop, not the 47% that wait 1 has in the
table below.

Nor is a wait in between always free. On a slower boot
([below](#one-boot-measures-one-alignment)) the same stages seem to have missed
the next report and waited for the one after, which costs 5 s at once. So each
change to the path needs measuring again, whole.

### The nine waits

The [issue](https://github.com/reliaburger/reliaburger/issues/3373) lists nine
waits. **They overlap: don't add them up.** A stage counts in every wait it's
part of, so on runc they come to 126% of the loop even without 4 and 8, which
are made of other waits.

| Wait | runc, one node | Process, one node | Process, three nodes |
|---|---|---|---|
| 1. The node's state report (every 5 s) | 4.45 (47%), at most | 2.30 (51%) | 2.77 (38%) |
| 2. The leader's tick (every 2 s) | 2.13 (21%), at most | 1.51 (30%) | 1.61 (23%) |
| 3. The node's placement poll (every 2 s) | 1.08 (9%), at most | 0.02 (2%) | 2.05 (29%) |
| 4. The replacement routed first (made of 1, 2 and 3) | 3.80 (35%), at most | n/a | n/a |
| 5. Every node confirming it dropped the old instance | 2.10 (21%), at most | n/a | n/a |
| 6. The old instance draining and stopping | 2.10 (21%), at most | 0.02 (0%) | 0.02 (0%) |
| 7. The leader releasing the old address | 0.08 (1%) | n/a | n/a |
| 8. One more report before the step is finished (part of 1) | 1.75 (20%) | 2.30 (51%) | 2.77 (38%) |
| 9. `apply --wait` polling (every 1 s) | 0.69 (6%) | 0.70 (13%) | 0.58 (7%) |

"At most", because on runc we couldn't separate:

- **5 from 6.** Nothing shows the moment the last node confirms, so one stage
  holds both. The process runtime stops its (different) app in 0.02 s, which
  suggests that nearly all of the 2.1 s is the confirmation. A node confirms on
  its next placement poll, so even a one-node cluster waits for it.
- **2 from 3 while the replacement is being routed.** The tick commits the
  route and the poll fetches it; we see only the second.
- **The check passing, from the report that says so.** The status says
  "starting" until the whole deploy ends, so wait 1, and with it 4, includes
  the time from the container's start to its first good probe.

**The process runtime can't stand in for runc.** An app with a port stops its
old instance before it starts the new one there, because two processes can't
share a host port. Waits 4, 5 and 7 never happen, and those are over half of
runc's loop. The 29 December numbers in the
[plan](../plans/2026-12-29-plan-after-0.4.2.md#where-our-loop-stands-today)
had the same blind spot.

## A health check that never passes

The app is healthy, but its health path answers 404. Seconds from its first
failed probe until the command says why:

| Cell | Runs | Told why after | Whole command |
|---|---|---|---|
| Process runtime, one node | 3 | 60.3 to 61.0 | 62.3 to 64.3 |
| Process runtime, three nodes | 3 | 60.8 to 61.1 | 63.3 to 64.4 |
| runc, one node | 2 | 62.5 and 62.8 | 64.5 and 64.6 |
| k3s, one node | 1 | never | 601.0 |

Ours is `health_timeout`'s default of 60 s. Until it ends, `--wait` says only
"1 starting" ([#3375](https://github.com/reliaburger/reliaburger/issues/3375)).
`kubectl rollout status` gave up at the Deployment's default progress deadline
of ten minutes, and never mentioned the probe. That's the only command we asked:
`kubectl get pods` or `kubectl describe` would have shown the pod not ready, and
why, much sooner.

We take the moment the instance starts as its first failed probe, because the
rollout probes at once and its probes aren't in the status.

## The target

We propose to keep the working target and to name the runtime:

> A three-node quickstart cluster **on runc**, the image already pulled, one
> environment change to a one-replica app with a port that's ready at once and
> exits on SIGTERM: a verdict in under 1 s median and 2 s p95, over 100 edits.

Our own work is 0.4 s on runc, so it's within reach, but every wait on the path
has to go. While the step needs two reports on a 5 s timer, nothing else will
get the median under 5 s.

## How it was measured

- **Software.** `bun` and `relish` 0.4.2 at `e5845aacc`, release builds
  (Rust 1.98.0): 0.4.2's product code, plus the one field below. Script at
  `3757d056a`; two of the files say `-dirty` because this record was being
  written beside it. k3s is v1.37.3+k3s1, the gym's pinned version.
- **Host.** Apple M5 Max, 18 cores, macOS 27.3. runc and k3s ran in turn in
  the same Lima VM: 4 CPUs, 20 GiB, Ubuntu 24.04. Three local nodes share one
  machine and one disk, so those rows aren't a cluster's numbers.
- **The edit.** One value in `env`. On runc and k3s the app is
  `busybox:1.37.0`'s `httpd`, already pulled, with the same HTTP check on
  both. On the process runtime it's `testapp`.
- **The clock.** This machine's, when the answer to a poll arrived; each poll
  runs every 20 ms. k3s is timed by its VM's clock, around `kubectl`, so
  neither side pays for the SSH hop.
- **Watching it.** Five edits a cell ran with no watchers: medians of 6.05 s
  and 6.07 s (process, one and three nodes) and 12.23 s (runc), against 4.55,
  7.07 and 10.22 s with them. Five edits are too few to tell whether watching
  changes the loop.
- **Settings changed from the defaults.** Process runtime: `require_mtls =
  false`, `mount_isolation = false` with an `allowed_binaries` list,
  `registry_port = 0`, and workload faults allowed (none was injected). runc:
  what `relish setup --ssh` writes, with other host ports. k3s: none.
- **One addition to the product.** Nothing said when a node's report reached
  the leader, so `GET /v1/cluster/capacity` now gives the age of each node's
  report, `report_age_ms`. The binaries measured here had an earlier form of it,
  the time left before the report counts as stale, which the script turned into
  the same arrival time.

### The runs overlapped

Every cell shared the Mac with another, besides the other builds (UTC):

| Cell | From | To | Ran beside it |
|---|---|---|---|
| runc with a build | 23:04 | 23:11 | An earlier process-runtime run, since discarded |
| runc | 23:11 | 23:20 | The process runtime: all of the one-node cell and the start of the three-node one |
| Process runtime, one node then three | 23:11 | 23:29 | runc until 23:20, then k3s from 23:24 |
| k3s | 23:24 | 23:35 | The process runtime, during all twenty edits |

Reliaburger had been removed from the VM before k3s went in, so no Bun ran
beside k3s there. Three ran on the Mac, outside the VM.

With `--quiet-host` the script now takes a lock that lets one measurement run
on a host at a time.

### One boot measures one alignment

The placement poll and the leader's tick both take 2 s, so a node's boot fixes
how far apart they fall. On three process-runtime nodes all twenty edits waited
2.0 s for the poll; on one node, nineteen of twenty didn't wait at all. Don't
read those two columns as the cost of three nodes.

On runc the boots differ by several seconds. On 1 January we ran the published
0.4.2 on a new one-node cluster (a VM with 4 CPUs and 6 GiB), and restarted Bun
between runs:

| Boot | Edits | Median (s) | Range (s) | Host load |
|---|---|---|---|---|
| 1 | 11 | 17.26 | 12.24 to 19.29 | 10 to 17 |
| 2 | 5 | 9.21 | 7.22 to 12.26 | 11 to 13 |
| 3 | 5 | 9.30 | 7.27 to 12.25 | 12 to 17 |
| 4 | 5 | 10.45 | 9.27 to 14.24 | 14 to 19 |

The load doesn't explain the first row. The timers' alignment probably does,
but we haven't shown it: the first boot was also the cluster's first minutes.

On the first boot, seven of eleven edits took over 12 s from the new instance's
start to the finished step. Two reports and the tick after them come to 12 s at
most, so those edits probably waited for a third. (The published binary doesn't
give a report's age, so we couldn't see the reports themselves.)

So twenty edits on one boot are a sample of one. The final run needs several
fresh clusters a cell.

## Still to do

1. A quiet host, with `--quiet-host`: five fresh clusters of 20 edits a cell,
   put together with `report --merge`, for the process runtime, runc and k3s
   on one and three nodes, and runc with a build. One run at a time.
2. In the same runs, the first new and the last old answer through the service,
   from every node, on both runc and k3s.
3. The share of an agent's session spent waiting, from the 0.4.2 gym rerun's
   transcripts ([#3379](https://github.com/reliaburger/reliaburger/issues/3379)).

```sh
python3 scripts/release/edit_to_verdict.py process --out DIR --quiet-host
python3 scripts/release/edit_to_verdict.py runc --nodes 3 --out DIR --quiet-host
python3 scripts/release/edit_to_verdict.py k3s --nodes 3 --out DIR --quiet-host
python3 scripts/release/edit_to_verdict.py report --merge DIR/runc-*.json
```

`runc` and `k3s` use the gym's labs (`scripts/gym/rb-lab/lab.sh`,
`scripts/gym/k8s/lab.sh`), which need creating first. On a cluster that's
already there, `--node-shell` names a command for each node, to ask the service
from it.

## Raw data

Every edit, with each boundary's time in milliseconds and the load, is in
[`2026-12-31-edit-to-verdict-provisional/`](2026-12-31-edit-to-verdict-provisional).
`edit_to_verdict.py report FILE` prints a file's full tables. The runs of 1
January are in its `2027-01-01/`, made with the script as it was being changed;
none of the other tables uses them.
