# From one edit to a verdict: the quiet run

1 January 2027, 18:49 to 23:26 UTC, and 2 January, 00:56 to 01:26. How long it
takes from changing one environment variable to knowing whether it worked,
before and after 0.4.3's work, with k3s beside it. Part of
[#3373](https://github.com/reliaburger/reliaburger/issues/3373) and
[#3374](https://github.com/reliaburger/reliaburger/issues/3374). It replaces the
[provisional numbers](2026-12-31-edit-to-verdict-provisional.md) of 31 December,
which were measured on a busy host.

> - On three runc nodes, one edit now takes a median of **6.2 s, down from
>   15.3 s** (p95 7.3 s, down from 20.3 s).
> - **k3s is much faster: 0.53 s.** Its verdict [proves
>   less](#through-the-service), but by any of our measures it's ahead.
> - **Reliaburger lost no request in 700 edits**, 250 of them on the older
>   version. k3s with its default settings lost some in 193 of 200. With one
>   extra setting, a `preStop` wait, it lost none in 100 edits on three nodes.
>   Reliaburger needs no setting for it.
> - At 1,000 nodes, one app was running everywhere in 8.8 and 9.2 s. The three
>   other versions took 9.6 to 10.9 s. That's a small gain at most, and it has
>   [a cost](#a-thousand-nodes).
> - The [target](#the-target) of 1 s isn't met. It moves to a later release.

**Neither commit is a release.** "Before" is `c3cbffd80`, an early commit on the
way to 0.4.3, before the changes measured here. It's not 0.4.2: 87 commits
separate the two, so these numbers don't compare 0.4.3 with 0.4.2. "After" is
`9b481a14f`, not 0.4.3's release commit, and what was merged after it isn't in
them either.

## The loop

`relish apply --wait`, or `kubectl apply` and then `kubectl rollout status`.
Five fresh clusters a row with 20 edits each; with a build, 10 edits each.
Seconds, median with the 95th percentile in brackets:

| Version | Three nodes | One node | One node, with a build first |
|---|---|---|---|
| Before (`c3cbffd80`) | 15.30 (20.31) | 11.25 (13.30) | 15.17 (18.20) |
| `9b481a14f` with its early wake turned off | 8.23 (10.25) | 7.77 (8.28) | not measured |
| `9b481a14f` | 6.23 (7.27) | 6.22 (7.23) | 8.13 (40.18) |
| The same, without the cluster that [hit Docker Hub's limit](#a-slow-build) | | | 8.11 (10.10) |
| k3s, default settings | 0.53 (0.60) | 0.53 (0.59) | not measured |
| k3s, with a 5 s `preStop` wait | 0.53 (0.63) | not measured | not measured |

"Early wake" means that the leader tells a node about new work at once. With it
off, the node finds the work when it next asks, every 2 s. We made that build
only to see what the early wake adds.

The one-node medians of the five clusters were the same to 0.01 s. On three
nodes they ranged from 6.22 to 7.23 s, so which cluster you get still matters.

### Through the service

The two verdicts don't prove the same thing. `relish apply --wait` waits until
the old instance has stopped and every node routes to the new one. `kubectl
rollout status` says that the new pod is available, not that the Service leads
to it. So we also asked the app's service, from every node, all through each
edit. Median seconds from the edit:

| Version | The new version has answered on every node: three nodes | One node | Edits with an unanswered request |
|---|---|---|---|
| Before (`c3cbffd80`) | 8.32 (p95 11.54) | 5.67 (8.76) | 0 of 250 |
| `9b481a14f`, early wake off | 4.78 (5.94) | 3.29 (4.07) | 0 of 200 |
| `9b481a14f` | 3.27 (4.07) | 3.23 (4.15) | 0 of 250 |
| k3s, default settings | 1.68 (1.77) | 1.67 | 193 of 200 |
| k3s, with a 5 s `preStop` wait | 1.53 (1.58) | not measured | 0 of 100 |

Reliaburger answered all 620,842 requests in its 700 edits. With its defaults
k3s left 2,516 of 16,992 unanswered (15%): 1,889 of 12,749 on three nodes and
627 of 4,243 on one. (Ours got more requests mainly because its edits took
longer.) Kubernetes stops the old pod and
updates the routes at the same time, so for a moment requests go to a pod that's
gone. The usual cure is a `preStop` hook that keeps the old pod up a little
longer. We repeated the three-node row with `sleep 5` there, and all 35,975
requests were answered, without a slower verdict. Anyone who runs Kubernetes
with care sets this. The requests were sent as fast as they were answered, to an
app with one replica. A real app with more replicas would lose a smaller share.

### Where the time goes now

Three nodes, median seconds and the share of all the time, for the stages that
took 5% or more in either version. The share is of all the time over all 100
edits, so a stage that's slow only now and then has a bigger share than its
median suggests:

| Stage | Before | `9b481a14f` |
|---|---|---|
| The leader's next tick starts the rollout | 0.92 (6%) | 0.05 (1%) |
| The node finds its placement | 1.77 (12%) | 1.03 (16%) |
| The new instance passes its check, and the node reports it | 2.79 (18%) | 0.06 (8%) |
| The leader and the node route to it | 3.03 (18%) | 1.97 (22%) |
| Every node confirms the drop, then the old instance drains and stops | 2.53 (16%) | 2.10 (35%) |
| The node's next report reaches the leader | 4.08 (16%) | 0.03 (0%) |
| The leader's next tick calls the rollout done | 1.27 (8%) | 0.06 (1%) |
| `apply --wait` asks again | 0.46 (3%) | 0.52 (8%) |

The longest wait used to be the node's report, every 5 s. Now it's the node's
question for new placements, every 2 s: up to 2.65 s of a median edit. Part of
that is the leader's tick, which we can't separate. After that comes the old
instance's end, 2.10 s.

### A slow build

On the fifth cluster with builds, `relish build` took 34 s instead of 2 from the
fourth edit on. That isn't 0.4.3's doing. Buildah asks Docker Hub about the base
image at every build, even when it has a copy. Docker Hub limits how often one
address may ask, and we had used up our share. Buildah then tries four more
times, waiting 2, 4, 8 and 16 s, before it uses its copy. We repeated that
afterwards on its own: 32.0 s, and 1.0 s with `--pull=false`. Both rows are in
the table. Judge 0.4.3 by either, but not by the 40.18 alone.

## A thousand nodes

One machine runs 1,000 hollow nodes (real gossip, reports and placement, no
containers) and a council of three. Two runs a version:

| | Before (`c3cbffd80`) | The leader's share only (`4ec3a72d4`) | `9b481a14f`, early wake off | `9b481a14f` |
|---|---|---|---|---|
| One app running on every node (s) | 10.7, 9.8 | 9.8, 10.0 | 10.9, 9.6 | 8.8, 9.2 |
| Its first instance running (s) | 2.1, 0.8 | 1.2, 1.5 | 2.3, 1.0 | 0.3, 0.5 |
| 100 nodes die: their work runs elsewhere (s) | 12.2, 13.2 | 12.3, 12.2 | 12.3, 13.3 | 10.7, 12.8 |
| Plans refused and made again | 4, 4 | 5, 4 | 3, 5 | 12, 13 |
| Scheduling passes given up | 2, 2 | 2, 2 | 1, 2 | 6, 6 |
| Council ticks more than 100 ms late | 0, 0 | 0, 0 | 0, 0 | 1, 2 |
| The latest tick (ms) | 3, 3 | 3, 3 | 3, 13 | 200, 704 |

No deploy or recovery time got longer, which is what
[#3374](https://github.com/reliaburger/reliaburger/issues/3374) asks. With two
runs a version, don't read more than that into the first row. But the early wake
has a cost. It makes the leader plan more often while nodes are still reporting, so more plans
are refused and made again, and a few ticks came late. No report was refused in
any run.

**These runs needed help to start.** macOS refuses to start a program when the
file numbers it's given are 10,240 or higher, and 1,000 nodes in one process
have that many files open. The first eight runs therefore stopped before they
deployed anything, yet the test passed. We repeated them with the same programs
and a small library that hands over low numbers
([`lowfd.c`](2027-01-01-edit-to-verdict/fleets/lowfd.c)). The test now gets
round the limit itself, and a run that never deploys fails.

## The target

The [plan](../plans/2026-12-29-plan-after-0.4.2.md) asked for a median under 1 s
and a p95 under 2 s, on three runc nodes. We're at 6.2 and 7.3. The target stays
and moves to a later release. Three things are in the way: the node's 2 s
question, the old instance's 2.1 s, and the client's 1 s.

## How it was measured

- **Software.** `bun` and `relish`, release builds with Rust 1.98.0. All four
  versions of the fleet test were built the same way. k3s v1.37.3+k3s1.
- **Host.** Apple M5 Max, 18 cores, macOS 27.3, with nothing else running (load
  average 0.6 to 4.7). The nodes are Lima VMs, each with 2 CPUs and 3 GiB,
  Ubuntu 24.04, all on one machine and one disk. Ours and k3s's are separate VMs
  of the same size, and only one cluster ran at a time.
- **The edit.** One value in `env` of `busybox:1.37.0`'s `httpd`, one replica,
  already pulled, with the same HTTP check on both.
- **Order.** The versions took turns, so a slow hour couldn't hit only one.
- **Settings.** Ours: what `relish setup --ssh` writes, with other ports and
  workload faults allowed (none was injected). k3s: its defaults, except in the
  `preStop` row. That row's files name no commit: it ran from a copy of the
  script at `9b481a14f` with one change, the `preStop` line.
- **Not measured.** The process runtime on a quiet host; k3s with a build; what
  share of an agent's session is spent waiting
  ([#3379](https://github.com/reliaburger/reliaburger/issues/3379)).

## Raw data

[`2027-01-01-edit-to-verdict/`](2027-01-01-edit-to-verdict) has one file a
cluster, with every edit, and the fleets' reports. In the fleets' names, `base`
is before, `step1` is the leader's share only, and `step2` is `9b481a14f`.

```sh
python3 scripts/release/edit_to_verdict.py report --merge \
  docs/qualification/2027-01-01-edit-to-verdict/runc3-leader/*.json
```
