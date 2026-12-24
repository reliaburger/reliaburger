<!--
DRAFT release notes for 0.4.1. First written 19 December 2026; rebuilt
20 December; rebuilt again 23 December 2026 (~11:30 GMT) from
release-0-4-1 at 5738fce1b (integration batches #3144 and #3183 merged, 76
PRs on the train) plus the six open PRs into it. Modelled on the v0.4.0
GitHub release body (docs/qualification/2026-12-18-v0.4.0-release-notes.md).
The PR-by-PR evidence and the Fixes list are in closes.md beside this file.

Markers:
  [OPEN #N]    an open PR into the train; cut or reword if it doesn't merge
  [DRAFT #N]   a draft PR; cut unless it lands
  [CHECK]      a fact to confirm before the gate (numbers, wording, links)
  [GATE]       filled in from the gate records
Anything without a marker has merged into release-0-4-1.

Not written yet: the "How it was tested" numbers, the known issues the gate
finds, the generated "What's Changed" list, and any figures from the Wyse lab
(the cold-move run included). No test counts, by the style rules.
-->

# 0.4.1: planned maintenance

Ever needed to take a node down for an afternoon, to swap a disk or update
its firmware, and found the cluster had no word for "not now"? Until 0.4.1
you could stop Bun and let the cluster notice a dead node, or hope an upgrade
cordon held. 0.4.1 gives maintenance its own verbs. `relish cordon` keeps new
work off a node, `relish drain` empties it of what can move and tells you
what can't, and `relish uncordon` puts it back. With `--move-volumes`, a
drain also carries apps with a managed volume to another node, data and all,
and never runs one on two nodes at once. An OS rollout now drains each node
before it reboots it. And every rollout, drain and move spends one
availability budget per app, held by the leader, so they can't all take the
last replica of an app at the same moment.

0.4.1 changes the cluster formats (protocol 65, state 81), so it needs a fresh
cluster. A 0.4.0 cluster can't roll onto it, node by node or otherwise, but it
can export its configuration and import it into the new one
([upgrading from 0.4.0](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-040)
[CHECK: the section as rewritten by DRAFT #3152]).

## Cordon and drain

```sh
relish cordon node-02
relish drain node-02 --timeout 30m
relish drain status node-02
relish uncordon node-02
```

**One cordon record.** A node used to be cordoned in three different ways: by
an upgrade, by an OS rollout, or by a node-drain fault, each with its own flag
and its own idea of what "cordoned" meant. Now there's one record per node,
in the council, with one mark per reason and who set it. The scheduler, job
grants, `relish status`, `relish nodes` and the timeline all read the same
record, so they can't disagree. A cordoned node gets no new work, not even a
new daemon copy, and keeps what it already runs. A cordon or drain you set
through the API says who set it by your token's name
([#2106](https://github.com/reliaburger/reliaburger/issues/2106)).

**Drain.** `relish drain` starts each restartable replica's replacement first
and stops the old one only once the app can spare it, so no app drops below
its availability budget. Batch chunks of a run that replays go back to the
queue; single-attempt chunks are waited for, and `relish drain status` names
each run still running chunks on the node. A node isn't drained until it has
stopped what the drain took back, and "drained" needs the node's own report
to agree. What can't move (an app with a managed volume, unless you pass
`--move-volumes`, or a host path) is listed with the reason and left running.
`--force` stops it, leaves its data on the node and reports it as stopped,
never as moved. A drain that times out leaves the node cordoned and lists
what's still there; it never tears anything down because a clock ran out.
Kill the leader mid-drain and the new one carries on from the record in Raft,
and a drained node stays drained while it does. `relish uncordon` ends a
drain in one step. A node name no node has is refused with the list of live
nodes.

We ran it on a three-node quickstart cluster before merging: restartable
replicas moved while the ingress answered 200 throughout, and the blocked
apps stayed put until `--force`
([the record](https://github.com/reliaburger/reliaburger/blob/main/docs/qualification/2026-12-19-drain-exit-test.md),
`scripts/release/qualify-drain.sh` repeats it).

`relish drain` isn't `relish fault node-drain`: the fault is a chaos
experiment with a time limit, the drain is maintenance you end with
`uncordon`.

[DRAFT #3120] `relish wtf` shows each cordon and drain, warns about a drain
that's blocked, timed out or holding forced stops, and names a forced drain
as the cause of the apps it stopped
([#656](https://github.com/reliaburger/reliaburger/issues/656) closes with it;
without it, #656 stays open).

[DRAFT #3131, OPEN #3169] Cordons, drains and moves show in `relish
timeline`, with new `drain` and `move` event kinds, and the scheduler's drain
decisions (where a drain's move went, and why a replica has no move yet) as
rules ([#659](https://github.com/reliaburger/reliaburger/issues/659) stays
open for policy-driven drain).

## Cold moves

```sh
relish move default/db --to node-03
relish move status
relish drain node-02 --move-volumes
```

`relish move NS/APP --to NODE [--replica N]` moves a replica to another node;
`relish move cancel ID` and `relish move resolve ID` handle the ones that
can't finish. Behind it is a move record in Raft, an ownership epoch per
replica, and a fence each node writes to disk before it gives a replica up.
Activation is a one-way door: after it there's no cancel, only a move back. A
property test over the real code drives moves through leader changes,
partitions, duplicated, late and lost messages and Bun crashes around the
fence write, and finds at most one node running the replica every time.

The leader checks at request time that the target can take the replica
(labels, runtime, host port, room) and answers 409 naming what doesn't fit. A
move waits for the app's rollout and refuses a cordoned target, and a stuck
move cancels even when leaders keep changing. Daemon sets and host-path apps
can't move.

**Volumes travel with the replica.** Plain-directory, loop-ext4 and Btrfs
volumes all move. The source serves its stopped copy to the target only, and
the target checks every file's SHA-256, syncs it and switches it in at
activation. The target makes the volume the way a deploy on that node would,
so a loop volume moved onto a Btrfs node becomes a subvolume with the same
quota; a target that can't enforce a sized volume's size (no root) refuses it
before anything stops. The source keeps its old copy as a tombstone for a
day, then removes it, and keeps it for as long as the move waits for an
operator's recovery.

**`relish drain --move-volumes`** moves apps with a managed volume cold
instead of leaving them to block the drain. The leader picks the target
(alive, not cordoned or draining, holding no replica of the app, the fewest
placements wins) and requests one move per replica, recorded as `requested_by:
drain <node>`. Each move spends the app's availability budget, so an app at
its budget moves one replica at a time. `--force` with `--move-volumes` stops
a replica in place and cancels its move only if the move hasn't activated; an
activated move is never interrupted. It's off by default: without the flag,
nothing changes. #657's exit test drains a node with `--move-volumes` while
an app keeps appending synced journal entries, and finds every acknowledged
entry on the new node, on plain directories, loop-ext4 and Btrfs.

[OPEN #3174] A copy that trickles is cancelled instead of holding the
replica down for good: the leader holds the copy to 64 KiB a second from its
first byte, and the source's hashing to 64 KiB or one file a second. Neither
depends on the volume's size. A copy whose bytes are all in is covered by
the ten-minute stall deadline, as before
([#3138](https://github.com/reliaburger/reliaburger/issues/3138)).

[CHECK: if the Wyse cold-move run happens before the gate, one sentence and
a link here.] [#657](https://github.com/reliaburger/reliaburger/issues/657)
[CHECK: open or closed, closes.md flag 7].

## OS rollouts drain first

An OS rollout used to clear a node's readiness and reboot it five minutes
later. Now it drains each node first, through the same drain record, so every
movable replica's replacement serves before the old one stops, and reboots
only once nothing that moves is left. Volume and host-path apps ride the
reboot as before; the OS rollout doesn't move volumes. While a rollout runs,
the scheduler prefers nodes already on the new OS, so most workloads move
once. A drain unfinished after 30 minutes pauses the rollout with the node
still cordoned, naming what's left; `relish os resume` gives it another 30
minutes, and `relish os resume --skip-drain NODE` reboots it without waiting.
An operator's own drain on the node is left alone and outlives the rollout,
and `relish drain status -o json` says whose drain it is
([#661](https://github.com/reliaburger/reliaburger/issues/661) stays open for
the Wyse exit test).

## One rollout budget for the whole cluster

Until now each node spent its own `[deploy]` surge and unavailable budget, so
a three-node app with `max_unavailable = 1` could, in the worst case, lose a
replica on each node at the same moment. The leader now runs every rollout
within one budget for the whole app, held in the council: it grants steps to
nodes in turn while the budget lasts, and a step ends only when its node
sends a fresh report of the new version healthy. A newer spec supersedes the
rollout in flight and carries its steps over, a rollback mid-rollout spends
the same budget, and a new leader reads the steps from Raft, so it never
grants the budget twice
([#1776](https://github.com/reliaburger/reliaburger/issues/1776),
[#3081](https://github.com/reliaburger/reliaburger/issues/3081)).

A drain, a cold move and a rolling deploy of the same app spend that one
budget, and `relish history` and `relish wtf` say when a rollout waits for a
drain ([#3098](https://github.com/reliaburger/reliaburger/issues/3098)). A
step held by a node that has left the cluster shows in `relish history` and
as a `relish wtf` warning, with the remedy
([#3082](https://github.com/reliaburger/reliaburger/issues/3082)). The leader
records rollout events from the committed record, so a slow write no longer
loses them, and the council keeps a short summary of each ended rollout
instead of every step
([#3076](https://github.com/reliaburger/reliaburger/issues/3076),
[#3077](https://github.com/reliaburger/reliaburger/issues/3077)).

So `max_surge` and `max_unavailable` now count across the whole app, not per
node. With the defaults (1 and 0) a one-replica-per-node app still rolls one
node at a time; larger numbers now roll several nodes at once.

A retried first deploy also stops needing room for two: when every replica on
a node has never become ready, the retry replaces them in place instead of
starting the new one beside the old
([#2951](https://github.com/reliaburger/reliaburger/issues/2951)).

## Also new

- **Removing a volume on purpose.** `relish stop` and `relish delete` keep an
  app's managed volumes, on purpose. `relish volumes` lists every managed
  volume on every node with its size and whether an app still claims it, and
  `relish volumes delete APP PATH` removes one after asking (a deployer token
  with `deploy`; `--yes` without a terminal). A node refuses while the app is
  placed or running there, and `relish wtf` warns about each copy no app
  claims, such as the ones a scale-down leaves behind
  ([#2121](https://github.com/reliaburger/reliaburger/issues/2121)
  [CHECK: open or closed, closes.md flag 8]).
- **Agents can run a game day.** An agent token can carry a fault grant:
  `relish token create --agent --faults`. The grant has rails: one namespace,
  workload faults only, 5 to 15 minutes each, never past the token's expiry,
  and only while the agent holds a live lease. `relish agent fault inject`
  and `clear`, and `relish mcp --chaos`, let the agent run the experiment
  itself, `token list` shows the grant, and revoking the token clears every
  fault it made on every node. A refused fault names a lapsed lease and says
  how to take it again
  ([#2846](https://github.com/reliaburger/reliaburger/issues/2846);
  [#2845](https://github.com/reliaburger/reliaburger/issues/2845) stays open
  until the game day runs live on the lab).
- **Sidecars grown up.** Sidecars get their app's egress allowlist from the
  moment they start, keep the network until they've exited (so a log
  shipper's last flush gets out), and take their own `stop_signal`,
  `stop_grace` and `pre_stop`. A sidecar can have its own health check
  (`[app.NAME.sidecar.health]`): the app waits for it at start, and a failing
  one restarts alone. A sidecar that's down makes `relish status` read
  DEGRADED, and `relish wtf` names it
  ([#1315](https://github.com/reliaburger/reliaburger/issues/1315),
  [#3089](https://github.com/reliaburger/reliaburger/issues/3089)).
- **`relish logs-search` reads `s3://` and `gs://` archives.** In 0.4.0 it
  failed with "No suitable object store found"
  ([#3069](https://github.com/reliaburger/reliaburger/issues/3069)).
- **Health lint.** `relish lint` and `apply` warn when a check that can
  restart an app looks like a dependency check, the database blip that 0.4.0's
  health lifecycle was built for
  ([#2971](https://github.com/reliaburger/reliaburger/issues/2971)).
- **Taking Reliaburger off a server.** `bun retire` removes a stopped node's
  pinned eBPF hooks, and `bun cleanup --orphans` finds and removes the ones a
  deleted data directory left behind, which until now stayed hooked into every
  connection until a reboot. `relish setup --ssh --remove` runs it, and the
  Linux servers guide gains a removal section
  ([#3033](https://github.com/reliaburger/reliaburger/issues/3033),
  [#3055](https://github.com/reliaburger/reliaburger/issues/3055)).
- **Orphaned host workloads are events.** When Bun kills a host workload
  whose owner died, or refuses to, `relish events` and `relish timeline` show
  an `orphaned-workload` event, and `relish wtf` turns a refusal into a
  critical finding with the commands to kill it by hand
  ([#3102](https://github.com/reliaburger/reliaburger/issues/3102)).
- **The audit log records a forwarded call once.** A call a follower forwards
  to the leader used to be recorded by both, so `relish audit --cluster`
  showed it twice. The leader now records it once, with the caller's own
  token, the client's address and `forwarded by node-2 to node-1`. On a
  plaintext dev cluster both nodes still record it, since nothing proves
  which node forwarded it
  ([#3143](https://github.com/reliaburger/reliaburger/issues/3143)).
- **Fewer eMMC writes, faster container networking.** A short runc job made
  13 full Btrfs commits; now it makes none. Container network setup runs 7
  owned commands instead of 21, about three times faster: 187 ms instead of
  633 ms for setup plus one published port on two idle CPUs
  ([#2628](https://github.com/reliaburger/reliaburger/issues/2628),
  [#925](https://github.com/reliaburger/reliaburger/issues/925);
  [#2621](https://github.com/reliaburger/reliaburger/issues/2621) stays open
  for the cost of each command's owner). [CHECK: a per-day eMMC figure from
  the Wyse lab, if one exists; the commit measured fsyncs 383 → 277 but bytes
  written didn't fall]
- **A firewall that closes less.** The perimeter now drops only the host
  ports Reliaburger has published inside `port_range`, not the whole range,
  so another service listening inside it keeps answering
  ([#2537](https://github.com/reliaburger/reliaburger/issues/2537)).
- **The appliance's keyboard.** No spare consoles, Ctrl-Alt-Del masked and
  SysRq limited to the recovery keys, and every boot logs its network link,
  or says why it has none
  ([#2279](https://github.com/reliaburger/reliaburger/issues/2279);
  [#2583](https://github.com/reliaburger/reliaburger/issues/2583) stays open).

## Fixed

- **Bun's code stays in memory.** 0.4.0's known issue: the kernel's memory
  compaction could split Bun's locked code and drop its mappings, so a
  runtime worker faulted on code and stalled an agent-loop turn. The appliance
  and the quickstart guest set `vm.compact_unevictable_allowed=0`, Bun's code
  is aligned to 2 MiB, and Bun warns at start on a host that leaves the
  setting at 1. Over 15 minutes in a throwaway VM, 0.4.0 lost 56 MB of locked
  code with 611 major faults; 0.4.1 lost 32 to 180 kB with none
  ([#3012](https://github.com/reliaburger/reliaburger/issues/3012) [CHECK:
  stays open until the gate's soak shows no stall; close it from the gate
  record if it does]).
- **`relish scale` leaves running replicas alone.** Since 0.3.2, scaling an
  app whose file named no namespace (and `relish set env` with no real
  change) rolled every replica it already ran, about 40 s each
  ([#3114](https://github.com/reliaburger/reliaburger/issues/3114)).
- **netboot never wipes a node's disk without asking.** A disk that holds a
  node's data is labelled `reliaburger-node`, and `relish netboot --wipe` asks
  at the terminal before wiping it, or refuses if there's no terminal. A node
  whose wipe you decline boots its own disk instead of powering off
  ([#3023](https://github.com/reliaburger/reliaburger/issues/3023)).
- **Machines added later keep the cluster's operator key.** A machine added
  with `relish machines claim` (no `--create`) or `relish image seed` got no
  `[upgrades] external_signing_key`, so it refused every cluster Bun upgrade
  ([#3101](https://github.com/reliaburger/reliaburger/issues/3101)).
- **Ingress keep-alive.** A backend that answers before the request body has
  finished (a 401 on an upload, say) now reaches the client instead of a 502,
  and that connection is retired instead of going back to the pool, where the
  next streamed request got a 502
  ([#2980](https://github.com/reliaburger/reliaburger/issues/2980),
  [#3053](https://github.com/reliaburger/reliaburger/issues/3053)).
- **Permissions.** The fault list and the cluster summary honour a token's
  `[permission]` app list, as `fault clear` already did
  ([#2986](https://github.com/reliaburger/reliaburger/issues/2986),
  [#3019](https://github.com/reliaburger/reliaburger/issues/3019)).
- **A host workload whose owner died** no longer makes Bun crash-loop at
  start: Bun stops it through its own cgroup leaf, gracefully first, and
  starts it again
  ([#3070](https://github.com/reliaburger/reliaburger/issues/3070),
  [#3086](https://github.com/reliaburger/reliaburger/issues/3086)).
- **The process runtime** releases the service a failed scale-up leaves
  empty, and counts a stop of an instance it never started as stopped, where
  it used to retry the stop until a deadline
  ([#3162](https://github.com/reliaburger/reliaburger/issues/3162)).
- **`relish timeline`** keeps the order a node recorded its events in within
  one second, instead of sorting them by the node they're about
  ([#3170](https://github.com/reliaburger/reliaburger/issues/3170)).
- **`relish test`'s test apps** listen on ports 2000–4999, outside every
  ephemeral range and the node's `port_range`, so an outbound connection can
  no longer hold an app's port as it starts
  ([#3165](https://github.com/reliaburger/reliaburger/issues/3165)).
- **`relish wtf`** no longer calls crash-loop evidence unknown on a busy
  node whose event ring is full, and names an API listener that misses the
  node's advertise address, the cause of every image pull failing in the
  Linux servers guide before §3.5
  ([#3004](https://github.com/reliaburger/reliaburger/issues/3004),
  [#3032](https://github.com/reliaburger/reliaburger/issues/3032)).
- **A job's unknown outcome says why**, on the node and, while the node
  waits for a replay, in `relish batch status` and `relish jobs`
  ([#3025](https://github.com/reliaburger/reliaburger/issues/3025) stays
  open: the outcome itself was never reproduced).
- **`relish dev create`** no longer hangs at "starting bun agents"
  ([#2975](https://github.com/reliaburger/reliaburger/issues/2975)).
- **`relish agent source`** sees code below a file's first `#[cfg(test)]`
  ([#3024](https://github.com/reliaburger/reliaburger/issues/3024)).
- **`relish test` cleanup** no longer fails with a 500 "unknown job
  definition" when the lease reaper cleans the same lease
  ([#3117](https://github.com/reliaburger/reliaburger/issues/3117)).
- **On macOS, a one-shot exec of a missing program** reports the start
  failure, not exit 1, under load
  ([#3074](https://github.com/reliaburger/reliaburger/issues/3074)).
- **An OS update saves its state before it reports it**, so a failed update
  isn't reported before its record exists.
- **A rootless image pull that would have broken.** tar 0.4.47 sets a
  directory's time by opening it, which a non-root Bun can't do on a
  directory without read permission. We caught it in CI before it shipped.
  [CHECK: keep? It's a dependency regression caught on the train, not a 0.4.0
  bug]

The [changelog](https://github.com/reliaburger/reliaburger/blob/main/CHANGELOG.md)
has the rest.

## Tests and the gate

Most of this section is for contributors.

- **New gate lanes**: syncing from Git, Parquet export with SQL search over
  S3, your own controller following the event stream, a cluster built by
  hand from the Linux servers guide, recovering a lost council and retiring a
  dead node, and a drain lane in the soak, on probation. The nightly runs the
  operations, by-hand and SSH lanes on probation. The Wyse run sheet is now
  the gate's hardware lane, `image/lab/run-lab.sh`
  ([#2656](https://github.com/reliaburger/reliaburger/issues/2656)). Lab runs
  sign with one stable key, so the Wyses update across nightlies
  ([#2967](https://github.com/reliaburger/reliaburger/issues/2967) stays open
  until the maintainer adds the secret), and the lab's claim makes an operator
  key, so `image/lab/countersign-bun.sh` lets the Wyses take Bun upgrades.
  `relish test --profile move` has its conformance manifest; its cases wait
  for #661's Wyse run.
- **Tests clean up after themselves.** `make ci` and every gated suite fail
  if a test leaves anything in `$TMPDIR` (they'd left 45 GB), and every gated
  suite checks for processes that outlive it. The leaks the guard found in
  `test-cluster` and `test-linux` are fixed
  ([#3145](https://github.com/reliaburger/reliaburger/issues/3145),
  [#3150](https://github.com/reliaburger/reliaburger/issues/3150),
  [#3151](https://github.com/reliaburger/reliaburger/issues/3151);
  [#3039](https://github.com/reliaburger/reliaburger/issues/3039) and
  [#3017](https://github.com/reliaburger/reliaburger/issues/3017) stay open).
- **Ports and clocks.** Tests lease their ports from 27000–30000 instead of
  racing for free ones, every cluster-test app port is leased and listened on,
  and the wall-clock sweep's tiers 2 and 3 make tests wait on conditions, not
  seconds ([#3030](https://github.com/reliaburger/reliaburger/issues/3030),
  [#3078](https://github.com/reliaburger/reliaburger/issues/3078);
  [#2955](https://github.com/reliaburger/reliaburger/issues/2955) stays open
  for test-apple [CHECK: closes.md flag 1, a commit message closes it]).
  [OPEN #3146] Leases live in one directory per user whatever `$TMPDIR`
  says, so two runs side by side see each other's. `make test` and the
  cluster and upgrade targets warn about a Lima VM that forwards the test
  ports onto the Mac.
- **Job throughput.** The homepage's 0.3.1 recording ran 22–28% slower than
  0.2.8's; on one guest the two match, so the drop was the guest, not the
  code ([#2209](https://github.com/reliaburger/reliaburger/issues/2209)).
- **Flakes fixed**:
  [#2690](https://github.com/reliaburger/reliaburger/issues/2690) [CHECK:
  closes.md flag 3, an open flakes row still links it],
  [#3026](https://github.com/reliaburger/reliaburger/issues/3026),
  [#3028](https://github.com/reliaburger/reliaburger/issues/3028),
  [#3029](https://github.com/reliaburger/reliaburger/issues/3029),
  [#3042](https://github.com/reliaburger/reliaburger/issues/3042),
  [#3046](https://github.com/reliaburger/reliaburger/issues/3046),
  [#3062](https://github.com/reliaburger/reliaburger/issues/3062),
  [#3065](https://github.com/reliaburger/reliaburger/issues/3065),
  [#3073](https://github.com/reliaburger/reliaburger/issues/3073),
  [#3079](https://github.com/reliaburger/reliaburger/issues/3079),
  [#3080](https://github.com/reliaburger/reliaburger/issues/3080),
  [#3087](https://github.com/reliaburger/reliaburger/issues/3087),
  [#3110](https://github.com/reliaburger/reliaburger/issues/3110),
  [#3118](https://github.com/reliaburger/reliaburger/issues/3118),
  [#3119](https://github.com/reliaburger/reliaburger/issues/3119),
  [#3126](https://github.com/reliaburger/reliaburger/issues/3126) (macOS
  loses a SIGSTOP that lands mid-`exec`; Linux doesn't),
  [#3128](https://github.com/reliaburger/reliaburger/issues/3128),
  [#3135](https://github.com/reliaburger/reliaburger/issues/3135),
  [#3139](https://github.com/reliaburger/reliaburger/issues/3139),
  [#3159](https://github.com/reliaburger/reliaburger/issues/3159),
  [#3166](https://github.com/reliaburger/reliaburger/issues/3166),
  [#3168](https://github.com/reliaburger/reliaburger/issues/3168),
  [#3177](https://github.com/reliaburger/reliaburger/issues/3177), and
  #3137 and #3141 [OPEN #3146].
- **Staged install**: two harness bugs in the agent-wiring and
  failover-address steps
  ([#3021](https://github.com/reliaburger/reliaburger/issues/3021),
  [#3022](https://github.com/reliaburger/reliaburger/issues/3022)).
- **Dependencies**: December's Cargo and Actions batches. rustls 0.23.49
  deprecates the builders that read a process-wide provider; ours now name
  ring explicitly, with the same handshakes.

## Upgrading

- **A fresh cluster, not a node-by-node upgrade.** 0.4.1 moves the protocol
  from 64 to 65 and the state format from 80 to 81, one bump for every wire
  and state change in the release. Nodes refuse 64/80 peers and data
  directories, and a 0.4.0 leader refuses `relish upgrade start v0.4.1`.
  Export from 0.4.0 with `relish cluster export`, start the new cluster and
  `relish cluster import`
  ([upgrading from 0.4.0](https://github.com/reliaburger/reliaburger/blob/main/docs/releasing.md#upgrading-from-040)).
  Tokens (with any agent's fault grant), cordons, drains and moves don't
  cross; the new cluster's nodes start uncordoned. [GATE: one sentence and a
  link from the gate's crossing record,
  `2026-12-XX-v0.4.1-export-import-crossing.md`, as 0.4.0's was
  `2026-12-18-v0.4.0-export-import-crossing.md`]
- **Clusters on a `release-0-4-1` nightly** (soak, lab, staging) need a fresh
  cluster too. The train changed formats under the one 65/81 bump many times:
  the rollout history record (#3127), the task sync answer's `live_chunks`
  (#3125, then per run in #3134; a leader can't read an answer without it,
  so every node changes together), the move fence (#3130), sized-volume
  moves and the tombstone ledger (#3148), drain records (#3106, #3164), event
  recorders (#3173) [and the move reports, OPEN #3174]. Old records don't
  decode.
- **`--move-volumes` is opt-in.** `relish drain` without it moves only
  restartable replicas, as before, and an app with a managed volume blocks
  the drain until `--force` or `uncordon`. Pass `--move-volumes` to move
  volume apps cold: each such replica is stopped for the length of its copy.
  OS rollouts don't move volumes. A per-app policy comes later with #659.
- **Moving a volume needs node certificates.** The council refuses a volume
  app's move on a cluster without node certificates, and a source without a
  peer certificate answers 403. For development only, `[security]
  allow_insecure_volume_transfer = true`, set on every node, lets volumes
  travel without TLS. It's off by default; never set it on a cluster whose
  network you don't trust. A target that runs Bun without root can't take a
  loop-ext4 or Btrfs volume, and refuses the move before the source stops.
- **What a volume move carries.** File contents, verified by SHA-256, and
  modes, except setuid and setgid, which are dropped. Extended attributes,
  ACLs and modification times aren't carried. The source's old copy stays
  as a tombstone for a day; don't wipe a node that holds a released move's
  tombstone until the replica runs healthy elsewhere (`relish drain status`
  lists those under `released`).
- **[OPEN #3174] A floor on a move's pace.** A copy slower than 64 KiB a
  second over a whole window, or a source hashing slower than 64 KiB or one
  file a second, is cancelled before activation, and the source runs the
  replica again. The cancel message names the node, the bytes and the floor.
  The floor doesn't scale with the volume's size.
- **OS rollouts take longer, and can pause.** Each node drains before its
  reboot, and a drain unfinished after 30 minutes pauses the rollout. On a
  tight cluster an app with nowhere to go pauses the update: `relish os
  resume --skip-drain NODE` reboots that node anyway. `relish uncordon` of
  your own drain on a node the rollout holds leaves the rollout's drain in
  place; `relish os abort` ends it.
- **A Bun upgrade no longer drains.** Its cordon keeps new work off the node
  and leaves running work alone. Use `relish drain` first if you want the
  node empty.
- **Rollout budgets are cluster-wide.** `[deploy] max_surge` and
  `max_unavailable` now count across the whole app, not one node's share, and
  drains and cold moves spend the same `max_unavailable`. With the defaults
  nothing changes for rollouts; with larger numbers several nodes roll at
  once.
- **Drain and cordon names are exact.** `relish cordon`, `drain`, `drain
  status` and `uncordon` take the node's name as `relish nodes` shows it
  (`rb-<id>-2` on a quickstart cluster, not `relish local`'s `node-2`), and
  the writes need an unscoped admin token; a read-only token gets 403.
- **`relish drain status -o json` and `GET /v1/nodes/{node}/drain`** answer
  with `node`, `phase` (`draining`, `drained` or `timed_out`), `set_by`,
  `owner` (`{"kind": "operator"}` or `{"kind": "os_rollout", "rollout_id":
  "..."}`), `started_at_unix_secs`, `deadline_unix_secs`, `force`,
  `move_volumes`, and the lists:
  - `moving`: replicas with a replacement starting, or waiting for room or
    budget;
  - `moving_cold`: replicas a move carries off the node, each `{app,
    ordinal, move_id, phase, target, since_unix_ms, requested_by, cause,
    waiting}`; the move fields are empty and `waiting` says why while no
    move is requested yet. A replica stays listed until its move completes,
    after activation and while the move waits for recovery, and the drain
    doesn't finish until then;
  - `released`: moves off the node that were released after activating
    (left out when empty); they don't hold the drain;
  - `blocked` (each with its `blocker`), `stopped` (forced stops), `stays`
    (daemon copies), `jobs` (chunks held, each with `requeued`), `stopping`;
  - `job_chunks_running`: one entry per run the node still runs chunks of,
    `{"batch_id", "job", "chunks"}`.

  `awaiting_report` is true while the leader can't vouch for the node's
  report or chunk count, and `job_chunks_running` is then empty: unknown is
  never zero. [CHECK: field names against `src/cluster/drain.rs` at the
  gate's commit]
- **`GET /v1/deploys/history` and `relish history -o json` have new shapes.**
  In 0.4.0 `relish history -o json` printed a list. Now it prints an object:
  `history` (every node's deploys, as before), `rollouts` (the last ten ended
  rollouts per app, one summary each: id, version, kind, budget, start, end,
  outcome, and how many steps on how many nodes), `in_flight` (the rollout in
  flight with every step) and `waiting_on` (steps held by nodes that have
  left the cluster). The API answer carries the same as `history`,
  `rollouts`, `rollout_in_flight` and `rollout_waiting_on`. The last two, and
  the API's `rollouts`, are left out when empty. [CHECK: docs/releasing.md
  on the train still describes the old shape until DRAFT #3152 lands]
- **`GET /v1/moves`** says who asked for each move: `requested_by` is a
  token name, or `drain <node>` for a drain's move.
- **New event kinds** for controllers that read `GET /v1/events`: `cordon`,
  `orphaned-workload`, and [DRAFT #3131, OPEN #3169] `drain` and `move`.
  Events may carry a `recorder` (the node that recorded them), left out when
  empty.
- **Audit records of forwarded calls** gain `forwarded_from` and
  `forwarded_to`, and `source_address` is the original client's. Only a
  cluster with node certificates gets the single record; a plaintext dev
  cluster keeps one on each node, unmarked.
- **A sidecar that's down reads DEGRADED** in `relish status`, even one
  crash in normal backoff, until it's back.
- **The perimeter fails closed.** If a node's firewall perimeter never
  loads, a launch that publishes a port inside `port_range` fails after
  30 seconds, where 0.4.0 ran it with a warning. Ports inside the range that
  Reliaburger hasn't published now answer outsiders.
- **An app already scaled by an affected version** holds `namespace =
  "default"` in its stored spec, so the next apply of its file rolls it once
  more. Adding or removing `namespace = "default"` in a file still rolls the
  app.
- **Appliances** reinstall from the 0.4.1 OS image with `relish netboot` and
  `relish machines claim`; 0.4.0's `relish os upgrade` refuses an image with
  other formats. `--wipe` no longer covers a disk that holds a node's data:
  say yes at the terminal. A lab claimed before #3108 has no operator key on
  its nodes: reclaim it, or set `[upgrades] external_signing_key` by hand.
- **Agents**: `relish agent schema status` may now be up to 48 KiB, up from
  40 KiB, to fit the sidecar counts. [CHECK: the MCP `tools/list` ceiling
  rises to 102 KiB with DRAFT #3120]
- **Servers you set up yourself**: set `vm.compact_unevictable_allowed=0`;
  Bun warns at start when it's 1. Removing Reliaburger from a server now
  has a procedure: `bun retire`, then delete the data.

## Known issues

[GATE: add what the gate's records find. Candidates today:]

- **Big volumes.** A cold move copies the whole volume while the replica is
  stopped: there's no pre-copy while it runs, so a large volume means a long
  outage for that replica. No limit scales with the volume's size. Btrfs
  send/receive and a pre-sync are later
  ([#3149](https://github.com/reliaburger/reliaburger/issues/3149)), as is
  pulling the image while the move is prepared
  ([#3142](https://github.com/reliaburger/reliaburger/issues/3142)).
  [CHECK: without OPEN #3174, add "a copy that trickles keeps a fenced
  replica down indefinitely (#3138)"]
- **A retried import can be cancelled as stalled.** It counts from zero
  while the leader remembers the furthest count
  ([#3175](https://github.com/reliaburger/reliaburger/issues/3175)).
- **Progress counts bytes only**, so a volume of many empty or tiny files can
  read as stalled
  ([#3176](https://github.com/reliaburger/reliaburger/issues/3176)), and
  `relish move status` shows no progress while the source hashes
  ([#3178](https://github.com/reliaburger/reliaburger/issues/3178)) [CHECK:
  whether OPEN #3174's hashing reports change either].
- **After a long hash, the record's imported bytes lag**, because progress is
  timed from the fence
  ([#3179](https://github.com/reliaburger/reliaburger/issues/3179)) [CHECK:
  OPEN #3174 starts the copy's clocks at its first byte; it may fix this].
- **The "still hashing" (202) manifest loop over mTLS** has no cluster test
  yet ([#3181](https://github.com/reliaburger/reliaburger/issues/3181)).
- **Restoring a council from a backup taken before a move** runs two copies
  of the replica for about one poll plus the old target's stop (documented
  in the manual).
- **A live node that couldn't start a replica** can start it from a stale
  poll after it's re-placed, so two copies run for about one poll; this is
  ordinary scheduling, not moves
  ([#3129](https://github.com/reliaburger/reliaburger/issues/3129)).
- **#3012** if the soak shows a stall; **#2967** until the lab key secret
  exists; **#3034** (host apps' own ports outside `port_range` stay open, by
  design for now); Smoker on macOS can lose a pause that lands mid-`exec`
  (#3126, an XNU limit).

## How it was tested

[GATE: the gate's lanes, the 8-hour jobs final, the Wyse lab run with the
hardware lane and the cold-move run, the candidate count and what each
failed candidate found. Link the release closure,
`docs/qualification/2026-12-XX-v0.4.1-release-closure.md`.]
