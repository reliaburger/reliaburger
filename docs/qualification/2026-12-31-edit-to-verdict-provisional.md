# From one edit to a verdict: first, provisional numbers

31 December 2026, 23:04 to 23:35 UTC. How long it takes from changing one
environment variable to knowing whether it worked, and where the time goes.
Part of [#3373](https://github.com/reliaburger/reliaburger/issues/3373).

> **Status: provisional.** Other builds ran on the host throughout (load
> average 8 to 24 on 18 cores), and runc and k3s ran on one node only. The
> final record needs a quiet host and three runc nodes.
>
> - On runc, the default runtime, one edit took a median of **10.2 s** on one
>   node (p95 12.2 s). Our own work was 0.4 s of it. The rest is waiting.
> - The same edit on **k3s took 0.55 s**. k3s is faster, by about eighteen
>   times.
> - The longest wait is **the node's state report**, every 5 s: 47% of the
>   loop on runc. [#3374](https://github.com/reliaburger/reliaburger/issues/3374)
>   should take it first.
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

The two verdicts don't promise the same thing. Ours waits until the old
instance has stopped and every node routes to the new one; `kubectl rollout
status` answers once the new pod is available. That accounts for part of the
gap.

`relish build` was a median of 5.0 s of its row: a two-line Dockerfile that
adds one page to BusyBox, for both of the default platforms
([#3376](https://github.com/reliaburger/reliaburger/issues/3376)). The process
runtime runs no images, so it has no build cells.

## Where the time goes

Median seconds of each wait, and its share of the whole loop in brackets. A
stage starts where the last one ended, so an edit's stages add up to its
total.

| Wait | Process, one node | Process, three nodes | runc, one node |
|---|---|---|---|
| 1. The node's state report (every 5 s) | 2.30 (51%) | 2.77 (38%) | 4.45 (47%) |
| 2. The leader's tick (every 2 s) | 1.51 (30%) | 1.61 (23%) | 2.13 (21%), at most |
| 3. The node's placement poll (every 2 s) | 0.02 (2%) | 2.05 (29%) | 1.08 (9%), at most |
| 4. The replacement routed first (made of 1, 2 and 3) | n/a | n/a | 3.80 (35%) |
| 5. Every node confirming it dropped the old instance | n/a | n/a | 2.10 (21%), at most |
| 6. The old instance draining and stopping | 0.02 (0%) | 0.02 (0%) | in 5 |
| 7. The leader releasing the old address | n/a | n/a | 0.08 (1%) |
| 8. One more report before the step is finished (part of 1) | 2.30 (51%) | 2.77 (38%) | 1.75 (20%) |
| 9. `apply --wait` polling (every 1 s) | 0.70 (13%) | 0.58 (7%) | 0.69 (6%) |

What we couldn't separate, all on runc:

- **5 from 6.** Nothing shows the moment the last node confirms, so the stage
  that follows the drop holds both. The process runtime stops its (different)
  app in 0.02 s, which suggests that nearly all of the 2.1 s is the
  confirmation. A node confirms on its next placement poll, so even a
  one-node cluster waits for it.
- **2 from 3 while the replacement is being routed.** The tick commits the
  route and the poll fetches it; we see only the second.
- **The check passing, from the report that says so.** The status says
  "starting" until the whole deploy ends, so wait 1 includes the time from the
  container's start to its first good probe.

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
k3s does worse here: `kubectl rollout status` gave up at the Deployment's
default progress deadline of ten minutes, and never mentioned the probe.

We take the moment the instance starts as its first failed probe, because the
rollout probes at once and its probes aren't in the status.

## The target

We propose to keep the working target and to name the runtime:

> A three-node quickstart cluster **on runc**, the image already pulled, one
> environment change to a one-replica app with a port that's ready at once and
> exits on SIGTERM: a verdict in under 1 s median and 2 s p95, over 100 edits.

These numbers say it's within reach but leave no slack: our own work is 0.4 s
on runc, so the waits that are now nearly 10 s have to fit in about half a
second. Taking the state report alone off the loop leaves about 5 s.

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
  and 6.07 s (process, one and three nodes) and 12.23 s (runc). Five is too few
  to call that a difference, but the watchers don't make the loop look slower
  than it is.
- **Settings changed from the defaults.** Process runtime: `require_mtls =
  false`, `mount_isolation = false` with an `allowed_binaries` list,
  `registry_port = 0`, and workload faults allowed (none was injected). runc:
  what `relish setup --ssh` writes, with other host ports. k3s: none.
- **One addition to the product.** Nothing said when a node's report reached
  the leader, so `GET /v1/cluster/capacity` now gives each node's
  `report_stale_in_ms`.

**One cluster measures one alignment.** The placement poll and the leader's
tick both take 2 s, so a cluster's boot fixes how far apart they fall. On
three nodes all twenty edits waited 2.0 s for the poll; on one node, nineteen
of twenty didn't wait at all. Don't read those two columns as the cost of
three nodes. The final run needs several fresh clusters a cell.

## Still to do

1. A quiet host, with `--quiet-host`: five fresh clusters of 20 edits a cell,
   put together with `report --merge`, for the process runtime, runc and k3s
   on one and three nodes, and runc with a build.
2. The share of an agent's session spent waiting, from the 0.4.2 gym rerun's
   transcripts ([#3379](https://github.com/reliaburger/reliaburger/issues/3379)).

```sh
python3 scripts/release/edit_to_verdict.py process --out DIR --quiet-host
python3 scripts/release/edit_to_verdict.py runc --nodes 3 --out DIR --quiet-host
python3 scripts/release/edit_to_verdict.py k3s --nodes 3 --out DIR --quiet-host
python3 scripts/release/edit_to_verdict.py report --merge DIR/runc-*.json
```

`runc` and `k3s` use the gym's labs (`scripts/gym/rb-lab/lab.sh`,
`scripts/gym/k8s/lab.sh`), which need creating first.

## Raw data

Every edit, with each boundary's time in milliseconds and the load, is in
[`2026-12-31-edit-to-verdict-provisional/`](2026-12-31-edit-to-verdict-provisional).
`edit_to_verdict.py report FILE` prints a file's full tables.
