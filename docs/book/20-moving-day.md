# Moving Day

Every node needs a day off sooner or later. A kernel wants patching, a disk
wants replacing, the whole box wants moving to another rack. The question
0.4.1 answers is how you take a node down without taking its apps down with
it. The answer has several parts (a cordon, a drain, apps that stop properly,
volumes that move), and this chapter builds them in the order they depend on
each other.

It starts with the smallest one: saying "this node takes no new work". You'd
think a cluster that has run upgrades and OS rollouts since 0.1.0 would have
that already. It did. It had three.

## Why three cordons became one

Here's what we found when we went looking (#2106).

The bun upgrade had a cordon. While a node swapped its binary, the leader's
scheduler asked `ClusterUpgradeState::is_node_cordoned` and, if the answer was
yes, marked the node not ready in its cache ([Chapter 14](14-changing-the-tyres.md)).

The OS rollout had another, built the same way from its own state, so the
scheduler asked `OsRollout::is_node_cordoned` too
([Chapter 15a](15a-becoming-the-os.md)).

Smoker's `node-drain` fault had a third, and it didn't live in the council at
all. The node withdrew its own readiness, so the leader saw an unready node
and had to guess why ([Chapter 8](08-breaking-things-on-purpose.md)).

And the operator had none. You couldn't say "keep new work off node-3" without
starting an upgrade you didn't want.

Three mechanisms meant every reader had to ask each of them, and every reader
that forgot one got it wrong. `relish status` knew about the upgrade's cordon
and not the rollout's until #2119. Job grants knew about neither until #2754.
Each fix taught one more reader about one more cordon, and the next cordon
(an operator's, a drain's, the GPU health check's in #1208) would have needed
the same lesson taught again everywhere.

So we made one record. Every reader reads it, and every cordon writes it.

## The record

A node can be cordoned for more than one reason at once. An operator cordons
node-3 for a disk swap, and while it's cordoned a bun upgrade reaches it. The
upgrade finishes and clears its reason. The node must stay cordoned, because
the operator's reason is still there. That's the whole design in one example:
the record holds one mark per reason, and the node is cordoned while any mark
remains.

In Rust that's a map of maps. Here are the reasons:

```rust
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum CordonReason {
    Operator,
    Upgrade,
    OsRollout,
    Fault,
}
```

And here's the record, in `src/cluster/cordon.rs`:

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Cordons {
    nodes: BTreeMap<String, BTreeMap<CordonReason, CordonMark>>,
}
```

A few things here are Rust-specific.

**Why `BTreeMap` and not `HashMap`?** The council's state is replicated, and
every replica serialises it into snapshots. A `HashMap` iterates in an order
that depends on a random seed per process, so two replicas holding the same
cordons would write different bytes. A `BTreeMap` iterates in key order, so
they write the same ones. The project's rule (CLAUDE.md) is `BTreeMap` for
anything with deterministic serialisation, and the council's state is the
clearest case there is.

**Why does an enum need `Ord`?** A `BTreeMap` keeps its keys sorted, so the key
type has to say how two keys compare. `#[derive(PartialOrd, Ord)]` on an enum
orders variants by the order you declared them: `Operator` before `Upgrade`
before `OsRollout` before `Fault`. That's also the order `relish nodes` lists
them in, for free. In Go you'd sort a slice by hand each time; in Python you'd
reach for an `IntEnum`. Here the compiler writes the comparison.

**What does `#[serde(transparent)]` do?** A struct with one field normally
serialises as an object with that field's name: `{"nodes": {...}}`. The
attribute tells serde to serialise the struct as if it were the field inside,
so the snapshot holds `"cordons": {"node-3": {"operator": {...}}}` with no
extra layer. The field stays private, though, so nothing outside the module
can put an empty inner map in it. `clear` removes a node whose last mark goes,
which is what keeps "the node is in the map" and "the node is cordoned" the
same statement.

Each mark carries one fact besides its reason: who set it.

```rust
pub struct CordonMark {
    pub set_by: String,
}
```

For an operator that's their principal. For the subsystems it's the run that
holds the node (`upgrade up-1`, `OS rollout os-3`, `node-drain fault 7`), so
`relish nodes` can say not just "the OS rollout" but which one.

## Two questions every reason answers

The reasons aren't interchangeable. Two methods on `CordonReason` say how they
differ:

```rust
pub fn moves_work(self) -> bool {
    match self {
        CordonReason::OsRollout => true,
        CordonReason::Operator | CordonReason::Upgrade | CordonReason::Fault => false,
    }
}

pub fn set_directly(self) -> bool {
    match self {
        CordonReason::Operator => true,
        CordonReason::Upgrade | CordonReason::OsRollout | CordonReason::Fault => false,
    }
}
```

Notice there's no `_ =>` arm. With a wildcard, adding a variant compiles
silently and inherits whatever the wildcard said. Without one, the compiler
refuses to build until every `match` names the new variant. #656 will add a
`Drain` reason (it moves work, and an operator sets it), and the build will
stop at each of these two functions and ask. That's the seam we left for it,
and it costs nothing but spelling the variants out.

`moves_work` is the difference between a cordon and a drain. A cordon keeps
new work off a node; what it already runs stays. A drain also moves that work
away. Only the OS rollout drains today, because it's about to reboot the
node. The upgrade doesn't need to: a bun upgrade `exec`s the new binary and
keeps its workloads running across the swap (Chapter 14).

`set_directly` says who may write the mark. The upgrade, the OS rollout and
the fault each decide which nodes they hold from their own state. If an
operator could clear the upgrade's mark by hand, the upgrade's next step would
write it straight back, and the operator would wonder what they did wrong. So
a direct write may only touch the operator's reason, and the council refuses
anything else with a message naming the owner and the command to use:

```text
the os_rollout cordon belongs to the OS rollout, which sets and clears it (relish os status)
```

## Writing the marks in the same entry

How does each subsystem write its marks? The obvious answer is "the leader
writes a `Cordon` entry when the upgrade moves to the next node". Think about
what happens if the leader dies between the two writes. The upgrade's state
says node-3 is swapping its binary, and the record says it isn't cordoned. A
new leader reads both and schedules new work onto a node that's about to
restart. Two writes that must agree are two writes that can disagree.

So we don't do that. The state machine writes the marks itself, in the same
Raft entry that changes the subsystem's state. After it applies
`UpgradeStart`, `UpgradeUpdate` or `UpgradeClear`, it calls
`sync_upgrade_cordons`, which makes the record's upgrade marks match the run's
`cordoned_nodes()` exactly. The OS rollout does the same after its three
entries, and the node-drain fault after `ReserveNodeFault`,
`ReleaseNodeFault` and `DecommissionNode`. A Raft entry is applied whole or
not at all, on every replica, in the same order. There's no moment when one is
true and the other isn't.

The helper that does the matching is `Cordons::sync_reason`: given a reason,
the set of nodes that should hold it and who set it, it clears the reason from
every other node and sets it on each holder. It never touches another reason,
so the operator's mark on node-3 survives every upgrade step.

The operator's own writes go through two new Raft requests,
`RaftRequest::Cordon { node_id, reason, set_by }` and `RaftRequest::Uncordon`.
`Cordon` refuses an empty node, an empty setter, a setter longer than 256
bytes and a retired node. `Uncordon` of a reason the node doesn't hold is a
quiet success, so a retried command doesn't fail the second time. There's no
`relish cordon` yet: #656 builds the command and the API on top of these two
requests, alongside `drain`.

## The scheduler reads one bit

The scheduler's cache now carries `SchedulerNodeState::cordoned`, next to
`ready`. Why a second bit, when the old cordons simply cleared `ready`?
Because `ready` means two things at once in the scheduler. `filter_nodes`
reads it to decide where new work may go, and `placement_holds` reads it to
decide whether existing work may stay. "Not ready" moves replicas away. That's
right for a node that's broken, and right for the OS rollout's reboot, but
wrong for an operator who only wants to stop new work landing.

So `apply_cordons` sets `cordoned` on every node the record holds, and clears
`ready` as well only when one of its reasons `moves_work`. `passes_filter`
skips a cordoned node, so `filter_nodes` and `daemon_candidates` never pick it.
`node_can_run`, which `placement_holds` uses, ignores the bit, so a replica
already there stays. `unplaced_reason` counts a cordoned node as not ready, so
an app with nowhere to go says "no ready node", which is true.

Two cases needed thought.

A **daemon set** places one copy on every eligible node. A cordoned node isn't
eligible, so would its copy go? No: the pass keeps a daemon's copy on any node
where the placement still holds, eligible or not (#2458's `held_daemons`), and
a cordon doesn't stop a placement holding. Its log shipper keeps running. A
node cordoned before the daemon set existed gets no copy, because that would
be new work.

A **volume app** started again (after `relish stop`, say) wants its old node,
because its data is there. If that node is cordoned, starting the app there
is new work, and starting it anywhere else starts it on an empty volume. It
waits, and says why: `HomeWait::Cordoned`, "it is cordoned".

`a_cordon_keeps_what_the_node_runs_unless_its_reason_moves_work` in
`src/cluster/orchestrate.rs` runs a pass for every reason: the replica stays
for three of them and moves for the OS rollout's.
`scheduler_places_nothing_on_a_node_cordoned_for_any_reason` in
`src/meat/filter.rs` checks the other half.

## Job grants, status, nodes and the timeline

Job grants read the same record. `council_cause` in `src/bun/withheld.rs`
names a cordoned node's cause from its first mark, and two causes joined the
enum: `CordonedByOperator` and `CordonedByFault`. A node-drain fault used to
show as `not ready`, which was true but unhelpful; now it says
`cordoned by a node-drain fault`.

`relish status` counts each reason apart:

```text
nodes      3 alive, 0 suspect, 0 dead, 1 cordoned by an operator, 1 cordoned by a node-drain fault
```

A node held for two reasons counts under both, so each owner sees what it
holds. The old "unattributed" count, which covered a leader that predated
#2119, is gone: before 1.0 there are no mixed versions to cover.

`relish nodes` prints one line under its table for each cordoned node, with
every reason and who set it:

```text
node-2 is cordoned by an operator (set by alice) and by a node-drain fault (set by node-drain fault 3): it takes no new work (relish nodes, relish fault list)
```

The timeline gets a new event kind, `cordon`. The leader's scheduling loop
keeps the last record it saw and, each tick, records one event per mark set or
cleared, from `Cordons::changes_since`. A leader that has just been elected
seeds its copy without recording anything, because the previous leader
already told that story. The price is that a mark set and cleared within one
tick (a second) leaves no event. We think that's the right trade: the
alternative is an event per Raft entry from the state machine, which every
replica would apply, and events are a leader's job.

## What we didn't do

**The bun upgrade no longer drains.** Before this change its cordon cleared
`ready`, which also moved replicas off the node. Nobody chose that: it fell out
of reusing `ready` as the cordon bit. A bun upgrade keeps its workloads across
the `exec`, so moving them was a restart for nothing. The maintainer's plan
(decision 5 in the 0.4.1 plan) settled it: the upgrade writes the shared
record and doesn't drain.

**The node-drain fault keeps its node-local withdrawal.** The fault simulates
a node going unready, and the leader seeing that is the point of the
experiment. The record adds the visible reason and the scheduler and grant
exclusion on top. The mark lasts until the leader's reaper releases the fault's
slot, about a second after the fault ends.

**Retirement isn't a cordon.** A retired node is gone for good: its identity is
in the certificate revocation list, and it will never take work again.
Decommissioning a node clears its operator mark (it says nothing more), and
`Cordon` refuses a retired node.

**Format.** `DesiredState::cordons` has no `#[serde(default)]`. A snapshot that
somehow lost the field would otherwise load as "nothing is cordoned" and put
work straight back on every cordoned node. Failing to load is the safer
outcome. An older node can't read the new entries or the snapshot, which is
what 0.4.1's compatibility bump (`src/compatibility.rs`) already says.

## Tests

The record's own tests in `src/cluster/cordon.rs` cover setting, clearing, who
set it and `sync_reason`. Two proptests check the property the whole design
rests on: for any set of reasons, clearing any one leaves the node cordoned
while another remains, and clearing them in any order uncordons the node only
with the last.

The state machine's tests (`src/council/state_machine.rs`, the section "the
cordon record (#2106)") drive the real Raft requests: an operator cordon
records its setter; a direct write can't set or clear a subsystem's reason;
the upgrade and the OS rollout write their marks per entry and hand them over
when a run is superseded; a node-drain fault cordons its target until it's
released and a kill doesn't; and the record survives a snapshot.

The cluster tests in `tests/cluster_failover.rs` run against three real
nodes: an operator cordon written through the leader survives a leader change,
and nothing new is placed on the node by either leader; and a node with two
reasons stays cordoned when one is cleared.
