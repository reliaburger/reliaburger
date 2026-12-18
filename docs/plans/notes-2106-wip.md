# #2106 cordon record: work-in-progress handoff (18 December 2026)

Branch `0-4-1/2106-cordon-record`, cut from `origin/release-0-4-1` (827c2b50e).
This note is removed before the PR.

## State

One WIP commit. **It has not been compiled or tested**: the laptop restart
stopped the work before the first build. The first step on resuming is
`cargo check --all-targets` and fixing what it finds. No target dir exists.
`src/compatibility.rs` is untouched: #3037 (the 65/81 bump) hasn't merged.

## Design decisions so far

- **The record:** `src/cluster/cordon.rs`. `Cordons` is a map from node to
  `BTreeMap<CordonReason, CordonMark { set_by }>`. A node with no reasons
  left is dropped. `DesiredState::cordons` holds it, with no serde default:
  a snapshot that lost it would put work back on every cordoned node.
- **Reasons:** `Operator`, `Upgrade`, `OsRollout`, `Fault`.
  - `CordonReason::moves_work()` is true only for `OsRollout`. Its reboot
    relies on the scheduler moving replicas away, as it does today.
  - `set_directly()` is true only for `Operator`.
  - **Seam for #656:** add a `Drain` variant with `moves_work = true` and
    `set_directly = true`, and the API and `relish cordon`, `drain` and
    `uncordon` on top of `RaftRequest::Cordon` and `Uncordon`.
- **Writers, each in the same Raft entry as its own state change, so a
  crash or leader change can't split them:**
  - The state machine calls `sync_upgrade_cordons` after `UpgradeStart`,
    `UpgradeUpdate` and `UpgradeClear`. The marks are the run's
    `cordoned_nodes()` (`Directed` or `Verifying`), set by `upgrade <id>`.
  - `sync_os_rollout_cordons` runs after `OsRolloutStart`, `Update` and
    `Clear`. The marks are `cordoned_nodes()` (a running rollout's
    `Draining` or `Updating` nodes), set by `OS rollout <id>`.
  - `sync_fault_cordons` runs after `ReserveNodeFault`, `ReleaseNodeFault`
    and `DecommissionNode`. The mark is the target of an active
    **NodeDrain** reservation only, set by `node-drain fault <sequence>`.
    NodeKill and NodePressure aren't cordons.
  - `RaftRequest::Cordon { node_id, reason, set_by }` and
    `Uncordon { node_id, reason }` are for directly set reasons only.
    `Cordon` refuses a subsystem's reason, an empty node, an empty
    `set_by` or one over `MAX_SET_BY_BYTES` (256), and a retired node.
    `Uncordon` of a reason the node doesn't hold is a no-op success.
- **Plan question 5, as recommended:** the bun upgrade writes the shared
  record and **doesn't drain**. Today the upgrade cordon sets
  `ready = false`, which also moves replicas off the node. After this
  change it only keeps new work off. Say this in the commit and in
  chapter 14.
- **The node-drain fault keeps its node-local readiness withdrawal**
  (`node:chaos-drain` in `src/bun/agent/faults.rs`). That withdrawal is
  what the fault simulates. The record adds the visible `fault` reason and
  the scheduler and grant exclusion. The mark lasts until the reaper
  releases the slot, about a second after the fault ends.
- **Retirement stays separate.** It's a permanent identity tombstone in
  the CRL, not a cordon.

## Every cordon-like flag found, and what happens to it

| Flag | Where | Plan |
|------|-------|------|
| `apply_upgrade_cordon` (sets `ready = false`) | `src/meat/filter.rs`, called in `src/cluster/orchestrate.rs` (~l.511) | Replace both with `apply_cordons(cache, &desired.cordons)`. Add `SchedulerNodeState::cordoned: bool` (35 struct literals to update). `passes_filter`, and so `filter_nodes` and `daemon_candidates`, skip cordoned nodes. `unplaced_reason` counts them as not ready. `VolumeHome::reserve` waits on a cordoned home (new `HomeWait::Cordoned`). `placement_holds` ignores `cordoned`, so existing work stays. A `moves_work` reason also sets `ready = false`. |
| `apply_os_rollout_cordon` | same | as above |
| `Liveness::os_rollout_cordoned` (host-path apps stay, #2120) | orchestrate.rs ~l.1267 | build it from `desired.cordons.holding(OsRollout)` |
| `summary::Cordon` enum and `Cordon::of_node` | `src/bun/summary.rs` ~l.873 | Replace with the record. `NodeCapacity::cordoned_by` becomes `Vec<NodeCordon>` (reason and `set_by`). `NodesSection` gains `cordoned_by_operator` and `cordoned_by_fault`. Drop the "unattributed" count in `verdict.rs`, since there's no compatibility before 1.0. |
| `capacity_from_reports(.., upgrade, os_rollout)` | `src/bun/api/summary.rs` ~l.606 | take `&Cordons` |
| `relish nodes` cordon line | `src/relish/nodes_cmd.rs` | one line per node, listing every reason with who set it |
| `relish status` counts | `src/relish/status_cmd.rs`, `verdict.rs` | per reason; update the snapshots |
| `WithheldCause::CordonedByUpgrade` and `CordonedByOsRollout` (#2754/#2763 job grants) | `src/bun/withheld.rs::council_cause` | Read the record. Add `CordonedByOperator` and `CordonedByFault`. Keep `withheld_nodes_are_the_unready_the_retired_and_the_cordoned` and the other tests, and set `desired.cordons` in their fixtures. |
| wtf texts | `src/relish/wtf/{findings,checks,diagnose}.rs` | name every reason |
| Dashboard | `src/brioche` | The summary fragment gets the cordon counts from the verdict. Optionally show `alive,cordoned` in the nodes table (`src/bun/api/ui.rs` ~l.296). |
| Timeline | none yet | Add `EventKind::Cordon`. The leader's orchestration loop keeps the last `Cordons` it saw, seeds it without events on gaining leadership, and records one event per `changes_since` entry. Update `contract_tests.rs` and `why.rs`. |
| `undrained` / `DRAIN_TIMEOUT` | `src/os/rollout.rs` | unchanged (#661 replaces it) |
| `is_node_cordoned` on upgrade and rollout | types | Kept, but only as the source the state machine writes from; no reader uses it. |

## Tests

Written, not yet run:

- **The record's unit tests** (`src/cluster/cordon.rs`): set and clear,
  who set it, two reasons with one cleared, sync, serialisation, and
  `changes_since`.
- **Two proptests:** any set of reasons with any one cleared, the node
  stays cordoned while one remains; clearing in any order uncordons only
  with the last.
- **State-machine tests** (`src/council/state_machine.rs`, section
  "the cordon record (#2106)"):
  - an operator cordon records its setter;
  - a direct write can't set or clear a subsystem's reason;
  - refusals for an empty node or setter, a setter that's too long, and a
    retired node;
  - the upgrade writes its marks per entry;
  - a superseded upgrade hands over its marks;
  - the OS rollout writes its marks, and a pause or clear releases them;
  - two reasons with one cleared, through Raft;
  - a node-drain fault cordons until it's released, and a kill doesn't;
  - the record survives a snapshot.

To write:

- filter and scheduler tests (nothing placed on a node cordoned for each
  reason; existing work stays unless the reason moves work; a daemon
  stays);
- orchestrate `plan_pass` tests, from the record;
- withheld fixtures;
- summary, nodes and status snapshots;
- cluster tests in `tests/cluster_failover.rs`: an operator cordon
  survives a leader change and nothing is placed on the node; two
  reasons, clear one, still cordoned. These write `RaftRequest::Cordon`
  through `write_through_leader`.

## Remaining steps, in order

1. `cargo check --all-targets` with
   `CARGO_TARGET_DIR=../target-2106 CARGO_INCREMENTAL=0 RUSTUP_TOOLCHAIN=1.98.0`.
   Fix compile errors, run the new tests, then
   `a_fixed_state_serialises_to_the_same_snapshot_bytes`
   (`cargo insta review`) and `make fuzz-corpus-seed`.
2. Scheduler: `SchedulerNodeState::cordoned`, `apply_cordons`, the
   `Liveness` set, and `HomeWait::Cordoned`. Tests first.
3. Job grants: `withheld.rs`.
4. The summary, `relish nodes`, `relish status`, wtf and the dashboard,
   with their snapshots and the manual pages (02, 13, 14, 17,
   `docs/design/cli-relish.md`).
5. Timeline events.
6. Cluster tests.
7. The book:
   - start chapter 20, "Moving Day" (`20-moving-day.md`), with "why three
     cordons became one", and add its row to the chapter table in
     `CLAUDE.md`;
   - chapter 14: the upgrade writes the shared record and doesn't drain;
   - chapter 15a: the rollout's cordon is now a mark;
   - chapter 17: the withheld causes;
   - `docs/design/scheduler-meat.md` and `docs/design/appliance.md`.
8. Compatibility: under the 0.4.1 heading once #3037 lands, add this
   line: "The cordon record (#2106): `DesiredState::cordons` (no serde
   default) and `RaftRequest::Cordon` and `Uncordon`. An older node can't
   read the entry or the snapshot; this bump already keeps it out." Until
   then, add `// TODO(#2106)`.
9. `make ci`, `make test-cluster`, `make test-upgrade-cluster`. Draft the
   PR body ending "Part of #2106". Delete this note.
