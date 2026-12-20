# `relish drain` on the quickstart cluster: the exit test of #656

19 December 2026, 21:27 to 21:53 UTC. The last acceptance criterion of
[#656](https://github.com/reliaburger/reliaburger/issues/656): "on the
quickstart cluster, `relish drain` empties a node of restartable workloads and
names the rest."

**Verdict: the exit test passes.** On a three-node laptop cluster running the
drain branch, a drain moved every replica that can restart elsewhere, each
replacement serving before the old replica stopped, and the ingress answered
200 to every request. It named the managed-volume app and the host-path app as
blocked and left them running, waited for a single-attempt job, sent a
`replay_unknown` job back to the queue and left the daemon set's copy alone.
A timeout left the node cordoned and stopped nothing. `--force` stopped the two
blocked apps, left their data and reported them as stopped. Uncordon put them
back on their data. The run found no bug in the drain itself and four things
worth knowing, listed under [Findings](#findings).

## What ran

- **The build.** `8f8f8d4a5`, the head of `0-4-1/656-drain`
  ([#3090](https://github.com/reliaburger/reliaburger/pull/3090)), on
  `release-0-4-1`. The macOS `relish` is a debug build from the laptop
  (`cargo +1.98.0 build --locked --bin relish`). The Linux `bun` and `relish`
  are debug builds from the shared `reliaburger-test` Lima VM (`cargo +1.98.0
  build --locked -j4 --features ebpf --bin bun --bin relish`), passed as
  `--development-binaries`. Both report `0.4.0 (8f8f8d4)`.
- **The cluster.** `relish setup --quickstart --nodes 3
  --development-binaries DIR` in a `RELIABURGER_HOME` of its own, booting the
  0.4.0 release's guest image (`reliaburger-guest-ubuntu-26.04-20260927-aarch64.qcow2`,
  SHA-256 `79fc2e53…597bbc`, as its `SHA256SUMS` has it) through
  `RELIABURGER_DEV_GUEST_IMAGE`. Ready in 69 s
  ([`setup.txt`](2026-12-19-drain-exit-test/setup.txt)). Three VMs with runc
  1.4.0, 1.5 cores and 1.4 GiB allocatable each, on macOS 26.3.1, Apple
  silicon (12 cores, 32 GB), under the quickstart's own Lima 2.2.1.
- **One change to a node.** A host-path app needs a node that allows the
  path, and a quickstart node allows none. The run added
  `allowed_host_paths` to node 3's `[storage]` table and restarted its Bun,
  before any workload ran.
- **Two passes.** First by hand, 21:27 to 21:38 UTC, with transcripts in
  [`by-hand/`](2026-12-19-drain-exit-test/by-hand). Then
  [`scripts/release/qualify-drain.sh`](../../scripts/release/qualify-drain.sh),
  written from that pass, on the same cluster with the by-hand apps deleted
  and node 3's host-path setting removed, so the script made its own. Its
  record is [below](#the-scripts-record-pass), and its transcripts are in
  [`2026-12-19-drain-exit-test/`](2026-12-19-drain-exit-test). The cluster was
  destroyed afterwards.

## The workloads

| Workload | What it is | What a drain should do |
|---|---|---|
| `web` | 3 replicas behind the ingress | move, replacement first |
| `solo` | 1 replica behind the ingress | move, replacement first |
| `db` | 1 replica with a managed volume | block, named |
| `files` | 1 replica with a host path | block, named |
| `ship` | a daemon set (`replicas = "*"`) | stay |
| `once` | a job with `max_attempts = 1` | be waited for |
| `again` | a job with `replay_unknown = true` | go back to the queue |

The script gives each a `dq-` prefix. To get `solo`, `db`, `files` and both
jobs onto node 3, the run cordoned nodes 1 and 2 with `relish cordon`, applied
them, and uncordoned. That is the cordon check too: all five landed on node 3.

## What the by-hand pass showed

Every row of the script's record held by hand first. The transcripts add
detail the table doesn't carry:

- **Replacement before stop.** Polled every 2 s
  ([`drain1-poll.log`](2026-12-19-drain-exit-test/by-hand/drain1-poll.log)):
  2 s after the drain started `web` had four ready replicas (the new one on
  node 2), and 4 s after it `solo` had two (the new one on node 1). Only then
  did node 3's replicas go to `stopping`. Across the pass's four drains the
  ingress answered 2,479 requests for each app, all 200.
- **The timeout.** `relish drain NODE --timeout 45s` printed a progress line
  per change, then `timed out` 46 s after it started, and exited 1
  ([`drain1.txt`](2026-12-19-drain-exit-test/by-hand/drain1.txt)). `db` and
  `files` kept their pids.
- **The forced drain.** `relish drain NODE --force` stopped `db` and `files`
  within 16 s, waited 70 s more for `once` to finish, and exited 0
  ([`drain2-force.txt`](2026-12-19-drain-exit-test/by-hand/drain2-force.txt)).
  `relish apps` showed both `down` with no node. On node 3 the only workload
  process left was the daemon set's `httpd`, and both marker files were on
  its disk unchanged
  ([`forced-node3.txt`](2026-12-19-drain-exit-test/by-hand/forced-node3.txt)).
  `relish scale web --replicas 5` then placed both new replicas on nodes 1
  and 2.
- **Uncordon.** Both apps were ready on node 3 within 15 s and read the same
  markers through `relish exec`. A scale-up then put two `web` replicas on
  node 3.
- **Only blocked work left.** A third drain of node 3 moved its two `web`
  replicas and exited 1 after 34 s, still `draining`, naming `--force` and
  `uncordon` ([`drain3.err`](2026-12-19-drain-exit-test/by-hand/drain3.err)).
- **The leader.** Node 1 was the council's leader and carries the laptop's
  API and ingress forwards. With nothing blocked on it, `relish drain` moved
  five replicas in 70 s and exited 0
  ([`drain4-leader.txt`](2026-12-19-drain-exit-test/by-hand/drain4-leader.txt)).
- **Authorisation.** With a read-only token, cordon, drain and uncordon each
  answered 403 "requires admin role", and `relish drain status` answered.

## Findings

None of these fails the exit test. The first is an open item of #656's own.

1. **`relish wtf` says nothing about a drain.** During the timed-out drain it
   reported `0 critical, 0 warning, 0 unknown, 18 OK`, with `nodes ok` and no
   word of the cordon, the drain or the two blocked apps
   ([`drain1-wtf.txt`](2026-12-19-drain-exit-test/by-hand/drain1-wtf.txt)).
   After the forced drain it reported `services critical: service db/default
   has no healthy backends (+1 more)` and `replicas warning: app db/default
   runs 0 of 1 replicas`, without saying a forced drain had stopped them
   ([`forced-wtf.txt`](2026-12-19-drain-exit-test/by-hand/forced-wtf.txt)).
   `relish status` and `relish nodes` do name the cordon ("1 cordoned by a
   drain"). #656 asks for the cordon, the progress and each blocked workload
   in `relish wtf`; #3090 lists that as not resolved. The script records what
   `wtf` said as an `INFO` row, so the row changes when `wtf` does.
2. **A forced drain's first answer lists a replica as both blocked and
   stopped.** The first progress line of `relish drain NODE --force` was
   `0 moving, 0 stopping, 2 blocked, … 2 stopped`; two seconds later it was
   `2 stopping, 0 blocked, … 2 stopped`. The state machine writes the forced
   stops into the drain's record when it applies the request, and
   `drain::status` still builds `blocked` from the placements, which the
   leader's next scheduling pass removes. So `relish drain NODE --force
   --no-wait -o json` can return the same replica in `blocked` and in
   `stopped`. Dropping it from `blocked` alone would be wrong: with its
   placement still there it isn't `stopping` either, and the status would say
   `drained` before anything stopped. It needs to count as work left until
   the node reports it gone.
3. **`relish scale` restarts replicas that were already running.** Not a
   drain problem: a new app with three replicas and no drain anywhere does
   the same
   ([`scale-control.txt`](2026-12-19-drain-exit-test/by-hand/scale-control.txt)).
   After `relish scale ctl --replicas 5`, node 1 started `ctl-g2-0` and
   stopped `ctl-0`, then node 2 replaced `ctl-1`, one at a time, about 40 s
   each. `web`, scaled the same way during the pass, kept answering 200. The
   script checks placement with new apps instead of scaling, to stay clear of
   it.
4. **The verbs take a node's name only.** `relish cordon node-1` answers 404
   "no live node named node-1 (relish nodes lists them)". `relish local stop`
   takes `node-1` or `1` on the same cluster, and the manual's drain examples
   say `node-2`, which is a name no quickstart node has.

## What was not tested

- **A Linux host.** The quickstart ran on macOS with Lima VMs. The same
  nodes on a Linux laptop, or built with `relish setup --ssh`, weren't run.
- **Release binaries.** These are debug builds passed as development
  binaries, so this doesn't qualify a signed release.
- **x86-64.**
- **Checkpoint and live move policies.** No app can set one until #659, so
  nothing can block on one.
- **Hooks.** #656 names single-attempt hooks beside jobs. The run used a
  single-attempt job; a `run_before` hook wasn't on the node during a drain.
- **A bulk task array.** The requeue was shown with a `replay_unknown` job,
  not with `relish run`.
- **A leader change during a drain.** The cluster suite covers it
  (`make test-cluster`); here the leader was drained but never lost.
- **A drain with no room elsewhere,** a drain during a rolling deploy
  (#1776), and a drain of a node that then dies.
- **A node held by an upgrade or an OS rollout as well,** which uncordon
  should leave cordoned.

## The script's record: PASS

2026-12-19T21:48:05Z to 2026-12-19T21:52:38Z. A three-node quickstart cluster, drained by `scripts/release/qualify-drain.sh`.

| | |
|---|---|
| relish | `relish 0.4.0 (8f8f8d4)` |
| Nodes | rb-b61af60035e1-1 (bun v0.4.0), rb-b61af60035e1-2 (bun v0.4.0), rb-b61af60035e1-3 (bun v0.4.0) |
| Host | macOS 26.3.1, arm64 |
| Drained | rb-b61af60035e1-3, then rb-b61af60035e1-1 |
| Jobs | dq-once and dq-again sleep 150 s; the first drain's timeout is 45 s |

| Step | Result | Detail |
|---|---|---|
| cordon | PASS | `relish cordon` on rb-b61af60035e1-1 rb-b61af60035e1-2: each answers cordoned by `operator`, and `relish nodes` agrees |
| a cordoned node takes no new work | PASS | three apps and two jobs submitted with rb-b61af60035e1-1 rb-b61af60035e1-2 cordoned all run on rb-b61af60035e1-3 |
| uncordon | PASS | rb-b61af60035e1-1 rb-b61af60035e1-2 uncordoned; a three-replica app then has one ready replica on each node, and a daemon set one each |
| drain, timed out | PASS | `relish drain rb-b61af60035e1-3 --timeout 45s` exits 1 and says its timeout passed; the status's phase is `timed_out` |
| restartable replicas moved | PASS | nothing left `moving` or `stopping`; dq-web has 3 ready replicas and dq-solo 1, none on rb-b61af60035e1-3 |
| blocked workloads named | PASS | the status names dq-db (`managed_volume`) and dq-files (`host_path`) as blocked |
| the daemon set stays | PASS | the status lists dq-ship under `stays`, and its copy on rb-b61af60035e1-3 is ready |
| a single-attempt job is waited for | PASS | the status's only job is dq-once, with `requeued` false, and it still runs on rb-b61af60035e1-3 |
| a replay_unknown job is requeued | PASS | dq-again no longer runs on rb-b61af60035e1-3; it runs on: rb-b61af60035e1-1 |
| a timeout stops nothing blocked | PASS | dq-db and dq-files are ready on rb-b61af60035e1-3 with the pids they had before the drain |
| a timeout leaves the node cordoned | PASS | `relish nodes` shows rb-b61af60035e1-3 cordoned by `drain` |
| nothing new lands on the drained node | PASS | a two-replica app applied now has both replicas ready, none on rb-b61af60035e1-3 |
| `relish wtf` during the drain | INFO | says nothing of the drain or the cordon: Summary: 0 critical, 3 warning, 0 unknown, 17 OK (`drain-1-wtf.txt`) |
| drain --force | PASS | `relish drain rb-b61af60035e1-3 --force` exits 0 once dq-once has finished; the phase is `drained` |
| forced stops are reported as stops | PASS | the status lists dq-db and dq-files under `stopped` with their blockers, and nothing under `moving` or `blocked` |
| a forced stop isn't a move | PASS | dq-db and dq-files have no instance on any node |
| the drained node holds nothing that restarts | PASS | all rb-b61af60035e1-3 still runs: dq-ship |
| forced stops leave data in place | PASS | both markers are still on rb-b61af60035e1-3's disk, unchanged |
| both jobs finish | PASS | batch 12: 2 succeeded, 0 failed (dq-once on rb-b61af60035e1-3, dq-again after its requeue) |
| uncordon puts stopped apps back on their data | PASS | dq-db and dq-files are ready on rb-b61af60035e1-3 again and read the markers they wrote before the drain |
| uncordon ends the drain | PASS | `relish drain status rb-b61af60035e1-3` exits 1 (it isn't being drained), and `relish nodes` shows no cordon |
| the node schedules again | PASS | a three-replica app applied now gets a ready replica on rb-b61af60035e1-3 |
| drain, only blocked work left | PASS | `relish drain rb-b61af60035e1-3` moves dq-back's replica and exits 1 while still `draining`, with 2 blocked and nothing moving; it names `--force` and `uncordon` |
| a node with nothing blocked drains | PASS | `relish drain rb-b61af60035e1-1` (the node with the ingress forward) exits 0, phase `drained`; it still runs only: dq-ship |
| a read-only token is refused | PASS | cordon, drain and uncordon each answer 403 with a read-only token; rb-b61af60035e1-1 stays cordoned by `drain` |
| dq-web kept serving | PASS | 1177 requests through the ingress over every drain, 0 not 200 (`probe-web.log`) |
| dq-solo kept serving | PASS | 1177 requests through the ingress over every drain, 0 not 200 (`probe-solo.log`) |
| replacements before stops | PASS | sampled each second, dq-web never had fewer than 3 ready replicas (of 3) and dq-solo never fewer than 1 (of 1) (`ready.log`) |
