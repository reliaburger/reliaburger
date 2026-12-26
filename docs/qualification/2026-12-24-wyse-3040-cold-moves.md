# Wyse 3040 lab: cold moves of volume apps

24 December 2026, 21:35 to 21:44 UTC. The cold-move run sheet on three
Dell Wyse 3040s: `relish move` of an app with a managed volume, twice, and
`relish drain --move-volumes` of a node that holds one. Part of #657.
Part of #659.

> **Status: three cold moves completed, and no acknowledged write was
> lost.** `relish move` took a sized volume and an unsized one to another
> node in 16 s and 17 s, and a drain with `--move-volumes` moved a volume
> app off its node in 14 s and finished, exit 0, in 20 s. Each app wrote
> nothing for 10 to 12 s, then went on from the count it had stopped at.
>
> **The main caveat: "never two copies" was not measured.** The sheet's
> check samples `runc list` on each node, and on the appliance that reads
> nothing. The claim rests on indirect evidence, set out
> [below](#never-two-copies-what-the-evidence-is). Two smaller gaps: the
> first move's sampler started 10 s late, and the target's volume kind was
> checked on disk after the first move only.
>
> One finding with an issue:
> [#3214](https://github.com/reliaburger/reliaburger/issues/3214).

Every number below comes from a file in
[`2026-12-24-wyse-3040-cold-moves/`](2026-12-24-wyse-3040-cold-moves), and
the text names which. Those files are the lab's
`~/wyse-lab/lab-v0.4.1c/results/70-moves/`, with long hex identifiers and
the home directory replaced by placeholders. All times are UTC.

## Setup

- **Software.** `release-0-4-1` at `c674a95b1`, the 0.4.1 train before its
  version bump: `relish 0.4.0 (c674a95)`, and `bun` the same on every
  node. The appliance image is Appliance image run 51612491776, built from
  that commit.
- **The cluster.** The one the
  [OS rollout record](2026-12-24-wyse-3040-os-rollout-drain.md) installed
  and claimed the same evening, starting two minutes after that run's last
  step. So the three nodes, `wyse-1` to `wyse-3` at 10.77.0.11 to
  10.77.0.13, were on OS 2026.52.860, with `wyse-3` the leader
  ([`00-before.txt`](2026-12-24-wyse-3040-cold-moves/00-before.txt)). The
  rollout run's apps were deleted first, which left `xt-ledger`'s volume
  on `wyse-1` as an orphan: `relish wtf` carries one warning for it all
  through this record.
- **Hardware and network.** Three Wyse 3040 thin clients on an isolated
  switch, with a Mac as the DHCP server, the netboot server and the NAT.
  Each node's data partition is Btrfs on its eMMC.
- **Who was there.** Nobody. The maintainer was at the bench for the
  install only; this run ran from the laptop.
- **Workloads**
  ([`mv.toml`](2026-12-24-wyse-3040-cold-moves/mv.toml)). `mv-sized`: one
  replica on a 100 MiB managed volume, appending a numbered line each
  second, syncing, and only then printing `ack N`. `mv-plain`: the same
  on a volume with no size. `mv-web`: three stateless replicas behind the
  ingress. Each logs `start`, `pre_stop` (from its stop hook) and
  `signal`; the two ledger apps add their line count to `start` and
  `signal`, and append each start to `/data/starts`.

## What ran

| UTC | Step | File |
|---|---|---|
| 21:35:33 | The rollout run's apps deleted | `00-delete-xt.txt` |
| 21:35:55 | Starting state: three nodes alive, `wtf` 0 critical | `00-before.txt` |
| 21:35:57 | `relish apply`: three apps ready in 13 s. `mv-sized` on `wyse-2`, `mv-plain` on `wyse-1` | `01-apply.txt` |
| 21:38 | The backend check | `10-volumes.txt`, `10-volumes.json`, `11-backend.txt` |
| 21:38:36 | **m1:** `relish move default/mv-sized --to wyse-3` | `21-move.txt` to `27-backend-after.txt` |
| 21:40:35 | **m2:** `relish move default/mv-plain --to wyse-2` | `31-move.txt` to `36-post-*` |
| 21:41:57 | Two moves that must be refused | `37-refused.txt` |
| 21:42:04 | **m3:** `relish drain wyse-3 --move-volumes --timeout 10m` | `41-apps-before.txt` to `48-post-*` |
| 21:43:34 | `relish timeline`, `relish wtf`, then `relish uncordon wyse-3` | `60-timeline.txt` to `63-after-uncordon.txt` |

The steps after m1 are in
[`run-rest.sh`](2026-12-24-wyse-3040-cold-moves/run-rest.sh), as run.

## What backend the appliance gives a volume

Every managed volume is a Btrfs subvolume, and a `size` is a quota.
`relish volumes -o json` reports `btrfs_subvolume` for each, with
`size_limit_bytes` 104857600 for `mv-sized`. On the nodes, `btrfs
subvolume list` shows each volume as a subvolume, and `btrfs qgroup show`
gives `mv-sized`'s a 100.00 MiB limit on referenced bytes and `mv-plain`'s
none. `losetup -a` printed nothing: no loop device
([`11-backend.txt`](2026-12-24-wyse-3040-cold-moves/11-backend.txt)).

## The three moves

| | m1 | m2 | m3 |
|---|---|---|---|
| App | `mv-sized` (100 MiB quota) | `mv-plain` (no size) | `mv-sized` again |
| Asked for by | `relish move` | `relish move` | the drain of `wyse-3` |
| From, to | `wyse-2` to `wyse-3` | `wyse-1` to `wyse-2` | `wyse-3` to `wyse-1` |
| Requested | 21:38:36.6 | 21:40:35.3 | 21:42:08 |
| Source's `pre_stop`, `signal` | 21:38:41, 21:38:41 at 145 | 21:40:39, 21:40:40 at 254 | 21:42:09, 21:42:09 at 326 |
| Target's `start` | 21:38:50, have 145 | 21:40:50, have 254 | 21:42:18, have 326 |
| `signal` to `start` | 9 s | 10 s | 9 s |
| Gap between ledger lines | 10 s (145, 146) | 12 s (254, 255) | 10 s (326, 327) |
| Completed | 21:38:53.0 | 21:40:53.1 | 21:42:22 |
| Request to completed | 16.3 s | 17.8 s | 14 s |
| The timeline's own figure | "after 16s" | "after 17s" | "after 14s" |
| Ledger after | 232 lines, 231 acked | 314 lines, 313 acked | 391 lines, 390 acked |

Times to the tenth of a second are the move's own `requested_at` and
`changed_at` (`23-move-final.json`, `33-move-final.json`). m3's are the
timeline's, to the second. The `pre_stop`, `signal` and `start` lines are
the apps' own, to the second (`48-post-mv-sized-log.txt`,
`48-post-mv-plain-log.txt`). The ledger gap is between the stamps of the
last line written on the source and the first on the target.

## `relish move`: the criteria

Step 3 of the sheet, for m1 and for m2.

| # | Claim | Read from | m1, `mv-sized` | m2, `mv-plain` |
|---|---|---|---|---|
| 3a | The move goes through its phases and completes | `22-move-watch.txt`, `32-move-watch.txt`, `23-`, `33-move-final.*` | **Pass, phases partly seen.** Completed, `wyse-2` to `wyse-3`. The sampler started 10 s after the request, so its four samples have only `source-fenced`, `activation-authorised` and `completed`; `21-move.txt` has `requested`. | **Pass.** 14 samples, 2 to 3 s apart: `requested`, `prepared`, `source-fenced`, `activation-authorised`, `source-independent`, `completed`, in that order. Completed, `wyse-1` to `wyse-2`. |
| 3b | Never two copies | `22-`, `32-move-watch.txt` | **Not measured.** All 12 `runc list` samples read 0, on every node, including while the app ran. | **Not measured.** All 42 samples read 0. |
| 3c | Data intact, every acked write present | `26-post-mv-sized-verdict.json`, `36-post-mv-plain-verdict.json` | **Pass.** Lines 1 to 232, each once, in order; 231 acks seen, all present; exit 0. Stopped at 145, started with 145. Two starts: `wyse-2`, `wyse-3`. | **Pass.** Lines 1 to 314; 313 acks, all present; exit 0. Stopped at 254, started with 254. Two starts: `wyse-1`, `wyse-2`. |
| 3d | The source's tombstone is listed | `24-`, `34-volumes-after.txt`, `25-source-disk.txt` | **Pass.** `relish volumes` lists `/data.move-tombstone-m1-e0` on `wyse-2`; the directory and its `.volume.json` are on `wyse-2`'s disk. | **Pass, by `relish volumes`.** `/data.move-tombstone-m2-e0` listed on `wyse-1`. The disk wasn't listed. |
| 3e | The target's volume is the kind a new one would be | `27-backend-after.txt` | **Pass.** On `wyse-3`: a subvolume with the 100.00 MiB limit. The tombstone on `wyse-2` keeps its limit too. | **Not checked.** The backend check ran before m2, not after. |
| 3f | The app says it stopped cleanly | `26-post-mv-sized-log.txt`, `36-post-mv-plain-log.txt` | **Pass.** `pre_stop`, then `signal … at 145` on `wyse-2`; `start … have 145` on `wyse-3` 9 s later. | **Pass.** `pre_stop`, then `signal … at 254` on `wyse-1`; `start … have 254` on `wyse-2` 10 s later. |

The old instance's log survives its move: `relish logs` after the move
returns the source's lines, tagged with its node, ahead of the target's.
The sheet had that as an open point.

**The two refusals**
([`37-refused.txt`](2026-12-24-wyse-3040-cold-moves/37-refused.txt)).
`relish move default/mv-sized --to wyse-3`, the node it was on: 409,
"default/mv-sized-0 is already on wyse-3". With `wyse-1` cordoned,
`--to wyse-1`: 409, "node wyse-1 can't take a replica of
default/mv-sized: it's cordoned, so it takes no new work". Each exited 1,
and `relish apps` afterwards has all three apps running where they were.

## `relish drain wyse-3 --move-volumes`: the criteria

Step 4. `wyse-3` held `mv-sized` and one `mv-web` replica, and was the
leader. `mv-plain` was on `wyse-2`, so this drain moved one volume app.

| # | Claim | Read from | Result | Numbers |
|---|---|---|---|---|
| 4a | The drain lists the volume replica as moving cold | `42-drain-watch.txt`, `42c-drain-status-during.json` | **Pass** | `cold default/mv-sized replica 0: move m3 to wyse-1 is requested`, then `prepared`, `source-fenced`, `activation-authorised`. The JSON's `moving_cold` has `move_id` 3, phase, target `wyse-1` and `requested_by` "drain wyse-3". |
| 4b | The stateless app moves the ordinary way and holds its budget | `42-drain-watch.txt`, `45-nodes.txt` | **Pass, as sampled** | `mv-web` in the ten samples, 2 to 3 s apart: 3/3 or 4/3, never below 3. It ends 3/3 on `wyse-1` and `wyse-2`. |
| 4c | The drain finishes | `43-drain.txt`, `44-drain-status.*`, `45-nodes.txt` | **Pass, but for the `runc` check** | Exit 0; phase `drained`; nothing moving, moving cold, blocked, stopping or stopped; `wyse-3` reads `alive,cordoned`. The sheet's `runc list` on the drained node failed ("open /run/runc: no such file or directory"), so "no instance left on it" rests on `relish apps`, which lists none there. |
| 4d | Data intact on the target, every acked write present | `48-post-mv-sized-verdict.json`, `48-post-mv-plain-verdict.json` | **Pass** | `mv-sized`: lines 1 to 391, 390 acks, all present, exit 0; starts on `wyse-2`, `wyse-3`, `wyse-1`. `mv-plain`, which this drain didn't touch: lines 1 to 402, 401 acks, exit 0. |
| 4e | The tombstone is on the drained node | `46-volumes.txt` | **Pass, by `relish volumes`** | `/data.move-tombstone-m3-e1` listed on `wyse-3`. |
| 4f | `drained` doesn't come before the move completes | `42-drain-watch.txt`, `60-timeline.txt` | **Pass** | The 21:42:21 sample has m3 `completed` and the drain still `draining`; the 21:42:23 sample has `drained`. The timeline has `completed` at 21:42:22 and `drained` at 21:42:24. |

The drain took 20 s: `node.drain_started` at 21:42:04, "drained after 20s"
at 21:42:24. `relish drain` printed four progress lines and exited 0.

## The timeline and `relish wtf`: the criteria

Step 6, read before the uncordon.

| # | Claim | Read from | Result | Numbers |
|---|---|---|---|---|
| 6a | Every move left its lines | `60-timeline.txt` | **Pass** | For each of m1, m2 and m3: `requested` ("by bare-metal-admin" for m1 and m2, "by the drain of wyse-3" for m3), `activated`, and `completed after Ns`, under the source node, with the move's id. |
| 6b | The drain's choice is recorded | `60-timeline.txt` | **Pass** | One `placement.move_target`: "default__mv-sized-0 goes to wyse-1, which holds the fewest placements of the 2 nodes that can take it (move m3)". |
| 6c | Order | `60-timeline.txt` | **Pass** | For `wyse-3`: cordoned and drain started (21:42:06), `move_target`, m3 requested (:08), `mv-sized` stopped (:10), m3 activated (:16), `drain_moved` for `mv-web`, m3 completed (:22), drained (:24). No two lines look swapped. |
| 6d | `wtf` during the drain | `42b-wtf-during.txt` | **Pass, with a finding** | 0 critical. `cordons` names the drain: "1 replica still moving, 1 replica moving cold to wyse-1 (source-fenced)". But `replicas` warns "app mv-sized/default runs 0 of 1 replicas" without naming the move ([#3214](https://github.com/reliaburger/reliaburger/issues/3214)). |
| 6e | `wtf` after | `62-wtf.txt`, `63-after-uncordon.txt` | **Pass** | 0 critical. `cordons` says `wyse-3` "is drained and stays cordoned" until the uncordon, and nothing about a move is left. The one warning, before and after the uncordon, is the orphaned `xt-ledger` volume. |

## Never two copies: what the evidence is

The sheet meant to show this directly, by counting the app's `runc`
instances on every node every 2 s through each move. That didn't work.
`runc list` reads `/run/runc`, which doesn't exist on the appliance, so
every sample said 0 on every node, including the samples where `relish
apps` had the app running. The 54 samples of m1 and m2 show nothing, and
the drain's watcher didn't sample `runc` at all.

What there is instead, none of it a direct observation of the processes:

- **The app's own lines.** On each move the source logged `signal … at
  N`, and the target logged `start … have N`, 9 or 10 s later, with the
  same N. A target that started while the source still wrote would have
  found a different count, or the source would have acknowledged writes
  past N. Neither happened: the last `ack` on each source is N.
- **The volume's list of starts.** One line per node, in the order of the
  moves.
- **The ledger on the target.** No number repeated, none missing, all in
  order. This shows one writer on the target's copy. It can't show that
  nothing still ran on the source, because a copy left there would write
  to the source's volume, which the move had set aside.
- **`relish apps`.** In every sample it lists the app on the source, on no
  node, or on the target, never on two. That's the cluster's view, sampled
  every 2 to 3 s.
- **The timeline.** For each move, `stopped app` on the source comes 6 or
  7 s before `activated`, whose text is "… stopped and fenced it". That's
  Bun's own account.

So the run is consistent with one copy at a time and has no sign of two,
but it didn't test it. The fence itself is tested by the suites; the
sheet calls its sampling a spot check. Before the next run, the sampler
needs the runtime root Bun gives `runc` on the appliance, or a count of
the workload's processes on each node.

## Findings

1. **`relish wtf` during a cold move warns of a missing replica without
   naming the move**
   ([#3214](https://github.com/reliaburger/reliaburger/issues/3214), for
   0.4.2). Its `cordons` line, further down, does name the cold move.
2. **A cold move stops the app for about ten seconds, even for a few
   kilobytes.** 9 to 10 s between the source's `signal` and the target's
   `start`, 10 to 12 s between writes, on volumes of 8 to 16 KiB. That's
   what a cold move is. It's here so the number is on record for this
   hardware; no issue.
3. **m3's tombstone is `e1`, the first two `e0`.** `mv-sized` had moved
   once already. Noted because the sheet's examples only show `e0`.

## What happened on the way

- **The evening's first claim failed, before either run.** It failed because dnsmasq had been started from the
  header comment of `image/lab/mac/dnsmasq.conf`, which lacked the address
  reservations, and not from the lab's README, which has them. The
  [OS rollout record](2026-12-24-wyse-3040-os-rollout-drain.md#what-happened-on-the-way)
  has the whole of it. Nothing in this run depended on it.
- **m1's sampler started late.** It began 10 s after the move was
  requested and missed `requested` and `prepared`. For m2 it started 4 s
  before the request.
- **The `runc` samples read nothing,** as above. Nobody noticed until
  the reading: a count of 0 while the app ran looked like a result.
- **The backend check wasn't repeated after m2 or m3.** The steps as run
  have it once, after m1.
- **`relish timeline --limit` takes at most 500.** The sheet's commands
  were run with that.
- **The clean-up wasn't run.** The three apps, the three tombstones and
  the orphaned `xt-ledger` volume were left on the cluster.

## What was measured, and what wasn't

- **Measured:** each move's phases as sampled every 2 to 3 s (m1 from
  10 s in); the apps' own stop and start lines, to the second; the ledger
  and the list of starts read back from the volume after each move; the
  volume kind on disk before the moves and after m1; `relish volumes`
  after each move; the drain's status as text and JSON.
- **Inferred:** that one copy ran at a time, as the section above says.
  That nothing of `mv-sized` or `mv-web` was left on the drained node,
  from `relish apps`.
- **Not measured:** processes on any node; the target's volume kind after
  m2 and m3; the tombstones on disk after m2 and m3; the bytes the import
  sent, or its rate.

## What was not tested

- **The sheet's two optional steps:** a sized volume that is nearly full
  (does the quota travel and still refuse a write over it?), and a drain
  without `--move-volumes`, which must name the volume app as blocked.
- **What the sheet says it doesn't test:** large volumes; a slow or cut
  link during the import; a node dying mid-move; `recovery-required` and
  released moves; `relish move cancel` and `resolve`; loop-ext4 volumes
  and rootless nodes; more than one replica of a volume app; the import
  floor and the hashing progress.
- **A drain that moves two volume apps.** `mv-plain` wasn't on the
  drained node.
- **A volume with real data in it.** These held 8 to 16 KiB.
- **A cold move during an OS rollout.** The
  [rollout record](2026-12-24-wyse-3040-os-rollout-drain.md) has the
  volume app riding its node's reboot.
- **The #2583 run sheet** wasn't run.

## Files

In [`2026-12-24-wyse-3040-cold-moves/`](2026-12-24-wyse-3040-cold-moves):

| File | What it is |
|---|---|
| `mv.toml` | The workloads |
| `run-rest.sh`, `run-rest.out` | The steps after m1, as run, and the script's output |
| `00-delete-xt.txt`, `00-before.txt` | The earlier run's apps deleted; nodes, council, `wtf`, volumes and each node's OS and filesystem |
| `01-apply.txt` | `relish apply`, and `relish apps` after it |
| `10-volumes.txt`, `10-volumes.json`, `11-backend.txt` | `relish volumes`, and Btrfs's view of each node |
| `20-pre-mv-sized-*` | `mv-sized`'s log, ledger and starts before m1 |
| `21-move.txt`, `22-move-watch.txt` | m1: the request, and the sampler |
| `23-move-final.txt`, `23-move-final.json` | m1 at the end |
| `24-volumes-after.txt`, `25-source-disk.txt`, `27-backend-after.txt` | After m1: `relish volumes`, the source's volume directory, Btrfs's view |
| `26-post-mv-sized-*` | After m1: log, ledger, starts and the checker's verdict |
| `30-pre-mv-plain-*`, `31-move.txt`, `32-move-watch.txt`, `33-move-final.*`, `34-volumes-after.txt`, `36-post-mv-plain-*` | The same for m2 |
| `37-refused.txt` | The two refused moves |
| `40-pre-mv-*`, `41-apps-before.txt` | Both ledger apps before the drain |
| `42-drain-watch.txt` | The drain's sampler: drain status, move status and apps |
| `42b-wtf-during.txt`, `42c-drain-status-during.json` | `relish wtf` and the drain's JSON status, 7 s into the drain |
| `43-drain.txt` | `relish drain`'s own output and exit code |
| `44-drain-status.txt`, `44-drain-status.json`, `45-nodes.txt`, `46-volumes.txt` | After the drain |
| `47-runc-on-drained.txt` | The `runc list` that read nothing |
| `48-post-mv-*` | After the drain: logs, ledgers, starts and verdicts for both ledger apps |
| `49-uncordon.txt`, `63-after-uncordon.txt` | The uncordon, and the cluster after it |
| `60-timeline.txt`, `60-timeline.json`, `61-timeline-app.txt` | `relish timeline --since 1h`, and the same for `mv-sized` |
| `62-wtf.txt`, `62-wtf.json` | `relish wtf` after the drain, before the uncordon |

The lab session's first reading of this evidence isn't here. This record
differs from it in three places: its row for the clean stop pointed at
the logs without reading them, it has the target's volume kind for m2,
which nothing in the evidence shows, and its row for the drain finishing
doesn't say that `runc list` on the drained node had failed.
