# Moves: carrying a replica to another node

**Status:** Partly shipped: being built for 0.4.1 ([#657](https://github.com/reliaburger/reliaburger/issues/657)): step 1's record and fences are in the code; the orchestration, volume transfer (step 2) and the loop-ext4 and Btrfs backends (step 3) are not yet.
**Reconciled against:** not reconciled
**Sketches:** the `relish move` commands, volume transfer and everything under "Open seams"

Until step 2 lands, the council refuses to move an app with a managed volume,
by name.

The plan is [0.4.1, "Planned maintenance"](../plans/2026-12-06-plan-0.4.1.md),
group 4. The mechanisms come from the
[move plan](../plans/2026-10-09-plan-container-migration.md#cold-moves) and its
[research](../plans/2026-09-28-research-container-migration.md#56-activation-fencing-and-recovery);
where they disagree with the [0.4.x review](../plans/2026-11-19-review-0.4.x.md),
the review wins.

## What a move is

A move hands one **logical replica**, an app's ordinal, from a source node to
a target node. The replica keeps its ordinal, so its instance keeps its name
(`{app}-{ordinal}`), its service name and its DNS. Its host PIDs, owner records
and cgroups are new on the target. A cold move stops the replica on the source
and starts it fresh on the target, carrying its managed volumes (from step 2).
Checkpoint and live moves are Later ([#658](https://github.com/reliaburger/reliaburger/issues/658)).

```sh
relish move <namespace>/<app> --to <node> [--replica N]
relish move status [<move-id>]
relish move cancel <move-id>
```

The issue sketched `--mode cold`; while cold is the only mode the CLI has no
`--mode` flag (the record and the API carry the mode). `POST /v1/moves`
(admin), `GET /v1/moves` and `POST /v1/moves/{id}/cancel`
(admin) serve them. The API resolves which replica is meant (the app's only
one, or `--replica N`) and leaves admission to the council.

## The record

`src/moves/types.rs`. A `MoveRecord` lives in the council's
`DesiredState::moves` and walks the research's phases:

```text
Requested -> Prepared -> SourceFenced -> StateReady -> ActivationAuthorised
          -> Active -> SourceIndependent -> Completed
```

with `Cancelled` before activation and `RecoveryRequired` from any phase. Each
change (`RaftRequest::Move`) names the move and the epoch it was decided at.
It applies only from the phase just before the one it asks for; a repeat of a
change already applied changes nothing; anything else is refused. So a late or
duplicated message can't take a move backwards or skip a step.

| Phase | Who moves it there | On what evidence |
|---|---|---|
| Requested | an operator, or a drain | admission against desired state |
| Prepared | the leader | the target reports it holds the replica and its image |
| SourceFenced | the leader | the source reports its fence is on disk at the move's epoch and the replica has stopped |
| StateReady | the leader | the target holds the replica's state (nothing to carry without volumes) |
| ActivationAuthorised | the leader | the replica is still placed on the source; commits with its placement on the target |
| Active | the leader | the target reports it has tried to start the replica |
| SourceIndependent | the leader | nothing on the source is needed (always true for a cold move) |
| Completed | the leader | the target reports the replica healthy |

## Ownership epochs and the node fence

Every replica a move has touched has an **ownership epoch** in
`Moves::epochs`; one that never moved is at 0. Activation hands the target
`epoch + 1` in the same entry that places the replica there. A cancel before
activation hands the source `epoch + 1`: the source may already have fenced
the replica at the move's epoch, with its report lost on the way.

Each node keeps a **move fence** (`src/moves/fence.rs`, `move-fence.json` in
its state directory): for each replica it gave up, the highest epoch it gave
up. A node runs a replica only at an epoch above its fence for it. The source
writes the fence *before* it stops the replica, and stops the replica before
it reports. So:

- a Bun that crashes after writing the fence finds it on restart, and stops a
  container that kept running;
- an assignment from before the move, arriving late, names an epoch the fence
  covers, and starts nothing;
- the leader authorises activation only on the report, so the target can't
  start before the source has stopped.

The node's decision is pure (`src/moves/node.rs`): from its grants (replica
and epoch), its moves, its fence and what it runs, it returns the actions to
carry out in order (fence, stop, adopt, start, report), stopping at the first
that fails. A replica still running at an older epoch than the one granted
(a cancel that came before the fence) is the same execution, and takes the new
epoch rather than restarting.

## On a running node

The leader serves two more fields at `/v1/placements/{node}`: `epochs` (each
replica placed on the node that a move has touched, at its epoch) and `moves`
(the moves the node is source or target of). The placement reconciler passes
every poll through `MoveGuard::admit` (`src/cluster/move_guard.rs`) before it
acts: it writes and syncs the fences the moves ask for, then strips each
replica the fence doesn't allow at its granted epoch. A stripped ordinal is
scaled in; an app with none left on the node is retired. A fence that can't
be written skips the poll. After the pass, the guard reads the runtime's
inventory and posts `moves::node::reports` to the leader's `POST
/v1/moves/report` (system principal; every report must name the node whose
certificate sent it). The leader keeps reports in memory; nodes resend them
every pass, so a new leader learns them within one. `bun::moves::run_move_leader`
runs on every node and, on the leader, applies `plan::next` to each move in
flight once a second.

The target reports `Prepared` as soon as it sees the move; it pulls the image
when it starts the replica. Pulling ahead, while the move is prepared, comes
with the volume transfer in step 2.

## Activation is a one-way door

`ActivationAuthorised` commits before the target can start anything. After it,
nothing puts the source's older state back: a cancel is refused, a start that
reported an error still counts as possibly running (the runtime can resume a
process before it answers), and a target that never says it tried to start
holds the move as `RecoveryRequired` after `START_DEADLINE_MS`, never rolls it
back. Before activation, the leader cancels a move whose app got a new spec or
was deleted, or that waited longer than `PREPARE_DEADLINE_MS`; the source keeps
(or gets back) the replica, which is always safe there.

## What the council refuses

Admission runs in the state machine, against desired state, so every node
decides the same way. A move is refused, by name, when the app doesn't exist;
the ordinal isn't placed on the named source; source and target are one node;
the target is retired; the app is a daemon set; it reads a host path (its data
stays on its node, as for a drain); it has a managed volume (until step 2); it
has a rollout in flight; the replica is moving already or its last move needs
recovery; the app already has `max(1, max_unavailable)` replicas moving; or
`MAX_LIVE_MOVES` moves are in flight across the cluster.

While a move holds a replica, a placement pass may drop it (a stop or a
scale-in), but the state machine refuses a pass that puts it on another node,
and the leader's planner keeps it where it is whatever its node's state.
Activation is refused if the replica has left its source.

## How we know it's safe

Spike S12 is a property test, `src/moves/model_tests.rs`. It runs the real
`apply`, the leader's `plan::next`, the node's `decide` and its fence over a
three-node cluster with operators requesting and cancelling moves, new specs,
leader crashes and slow elections, partitions, assignments and reports
delayed, duplicated, reordered and lost, Buns crashing (before and after the
fence write) while their containers keep running, starts that fail, and the
clock jumping past every deadline. After every event it checks that at most
one node runs the replica, that no node starts it at an epoch someone else
has owned since (no stale replay), and that activation commits only once the
source's fence is on disk and the replica has stopped. Then the faults stop,
and every move must end: completed, cancelled or recovery-required.

## Open seams

- **The rollout budget** ([#1776](https://github.com/reliaburger/reliaburger/issues/1776)):
  a move is refused while the app has a rollout in flight
  (`AppRollouts::active`), and the leader cancels a move whose app gets a
  new spec before activation. A move doesn't yet hold a step of its own in
  the rollout's per-app budget; a drain (#656) that moves replicas will.
- **The cordon record** ([#2106](https://github.com/reliaburger/reliaburger/issues/2106)):
  a cordoned target will be refused once the record merges.
