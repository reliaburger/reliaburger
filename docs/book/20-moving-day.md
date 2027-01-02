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
    Drain,
    Upgrade,
    OsRollout,
    Fault,
}
```

(`Drain` arrived with the drain itself, later in this chapter.)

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
orders variants by the order you declared them: `Operator` before `Drain`
before `Upgrade` before `OsRollout` before `Fault`. That's also the order `relish nodes` lists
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

Each mark carries two facts besides its reason: who set it, and when.

```rust
pub struct CordonMark {
    pub set_by: String,
    pub set_at_unix_ms: u64,
}
```

For an operator, `set_by` is the name of their token, the one the audit trail
prints as "by alice". Our first version stored the principal id instead,
`token:` and the SHA-256 of the token. That's the right thing for an audit
record and the wrong thing for a line people read: `relish nodes` printed 64
hex digits, and the timeline, which passes every message through the secret
redactor, saw `token:` followed by something random and printed `set by
token:[redacted]`. The redactor was doing its job. So the record holds the
name (`cordon::operator_setter`, which also drops control characters and cuts
a very long name, since a token's name is whatever its creator typed), and
the audit record of the request keeps the id beside the same name. For the
subsystems it's the run that holds the node (`upgrade up-1`, `OS rollout os-3`, `node-drain fault 7`),
so `relish nodes` can say not just "the OS rollout" but which one.

The time needs more care than it looks. The obvious code reads the clock when
the state machine applies the entry. But every replica applies every entry,
at a different moment, and a replica that restarts applies old entries again
from its log. Each would store a different time, and their snapshots would
stop agreeing. So the time travels inside the Raft entry, as
`DecommissionNode`'s `retired_at_unix_ms` already does: the writer reads its
clock once, and every replica stores that number. The subsystems already
carry one. A bun upgrade stamps each node's record with when it entered its
phase, an OS rollout does the same, and a fault grant carries when it ends,
which less its duration is when it started. `sync_reason` keeps a mark whose
setter hasn't changed, time included, so the mark says when the run first held
the node, not when it last moved it.

There's one mark per reason, so a node holds one operator mark however many
operators cordon it. We could have kept a list, one entry per operator, and
uncordoned the node only when every one of them had let go. That's a lock
with several owners, and it needs an answer for an owner who leaves the
company. We kept the simpler model, which the 0.4.1 plan asked for: the last
operator to cordon a node replaces who set the mark and when, and any
operator's uncordon clears it. A cordon says "this node takes no new work",
not "until I say so". The other reasons still each hold the node on their own.

## Two questions every reason answers

The reasons aren't interchangeable. Two methods on `CordonReason` say how they
differ:

```rust
pub fn moves_work(self) -> bool {
    match self {
        CordonReason::Drain | CordonReason::OsRollout | CordonReason::Fault => true,
        CordonReason::Operator | CordonReason::Upgrade => false,
    }
}

pub fn set_directly(self) -> bool {
    match self {
        CordonReason::Operator => true,
        CordonReason::Drain
        | CordonReason::Upgrade
        | CordonReason::OsRollout
        | CordonReason::Fault => false,
    }
}
```

Notice there's no `_ =>` arm. With a wildcard, adding a variant compiles
silently and inherits whatever the wildcard said. Without one, the compiler
refuses to build until every `match` names the new variant. When #656 added
`Drain`, the build stopped at each of these two functions, and at the job
grants' `council_cause` in `src/bun/withheld.rs`, and asked. That was the seam
we left for it, and it cost nothing but spelling the variants out.

`moves_work` is the difference between a cordon and a drain. A cordon keeps
new work off a node; what it already runs stays. A drain also moves that work
away. Three reasons move work. A drain does, since that's what it's for. The
OS rollout does, because it's about to reboot the node. So does the node-drain
fault, though not through the record: the fault withdraws the node's own
readiness, and the leader moves the replicas of a node that isn't ready.
That's what the fault is for. Our first version said the fault's reason didn't
move work, and the review caught it: the record said one thing and the
scheduler did another, and a test passed only because its node stayed ready,
which the real fault never lets it do. Now `moves_work` says what happens.
The upgrade doesn't need to drain: a bun upgrade `exec`s the new binary and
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
`Cordon` refuses a node name that isn't one DNS label (the same check
`RegisterEndpointConsumer` makes), a retired node, an empty setter, a setter
longer than 256 bytes or with a control character in it, and a time of zero.
`Uncordon` of a reason the node doesn't hold is a quiet success, so a retried
command doesn't fail the second time.

Two of those refusals deserve a word. The setter is printed in `relish nodes`
and the timeline, so an escape sequence in it would reach an operator's
terminal; refusing it at the write means no reader has to remember to clean
it. And what stops someone cordoning a node that doesn't exist? The council
can't tell: membership lives in gossip, which the state machine can't consult
while it applies an entry, since every replica must reach the same answer
from the log alone. So the state machine does what it does for endpoint
consumers. It checks the name's shape and refuses a new node once the record
holds 65,536, never evicting one, so the record can't grow without bound. The
membership check belongs to whoever writes the entry. `relish cordon` and
`relish uncordon`, which came with the drain, sit on top of these two
requests: the route checks the node is a gossip member, stamps the time from
the leader's clock and takes `set_by` from the name of the caller's
authenticated principal, never from the request body. A drain's mark gets the same checks
(`refuse_mark` in the state machine), with its start time as the mark's.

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
already there stays. `unplaced_reason` counts a cordoned node as not ready,
and when every node is cordoned it says so (`every node is cordoned; relish
nodes says why`), because "no node is ready" would send you looking at
healthy machines.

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
waits, and says why: `HomeProblemCode::Cordoned`, "it is cordoned".

`a_cordon_keeps_what_the_node_runs_unless_its_reason_moves_work` in
`src/cluster/orchestrate.rs` runs a pass for every reason: the replica stays
for the operator's and the upgrade's, and moves for the OS rollout's and the
fault's. `a_node_drain_fault_moves_what_its_unready_node_runs` runs the case as
the fault really makes it, with the node reporting itself not ready.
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
every reason, who set it and when:

```text
node-2 is cordoned by an operator (set by alice at 2026-12-19T10:00:00Z) and by a node-drain fault (set by node-drain fault 3 at 2026-12-19T10:00:00Z): it takes no new work (relish nodes, relish fault list)
```

Both read the marks from the capacity view, `GET /v1/cluster/capacity`,
and that view lists only nodes with a fresh state report: the others go in
`not_reporting`, so they're never counted as having nothing allocated. The
0.4.1 Wyse lab found the hole in that. A node back from its OS update's
reboot, still `updating` in the rollout and still cordoned in the record,
hadn't reported yet. For one poll, `relish nodes` showed it as a plain
`alive` node while `relish drain status` said it was draining (#3215). The
scheduler was never fooled: it applies the council's record to its own view
on every pass, and the test
`a_node_the_os_rollout_is_updating_takes_no_new_work_once_it_is_back` places
both of an app's replicas on the other node while the rollout holds this
one. Only the label was wrong. So the view now carries
`not_reporting_cordons`, every mark of each node in `not_reporting`, and
`ClusterCapacity::cordons_of` and `cordoned_nodes` read both halves for
`relish nodes`, `relish status` and `wtf`.

The timeline gets a new event kind, `cordon`. The leader's scheduling loop
keeps the last record it saw and, each tick, records one event per mark set or
cleared, from `Cordons::changes_since`. A leader that has just been elected
seeds its copy without recording anything, because the previous leader
already told that story. The price is that a mark set and cleared within one
tick (a second) leaves no event. We think that's the right trade: the
alternative is an event per Raft entry from the state machine, which every
replica would apply, and events are a leader's job.

## Draining a node

With one record in place, the operator's verbs are short to say (#656):

```bash
relish cordon node-2
relish drain node-2 --timeout 30m
relish drain status node-2
relish uncordon node-2
```

`cordon` writes the operator's mark. `uncordon` clears it and ends any drain.
`drain` is the interesting one, and it's worth saying first what it must not
do. The Wyse lab measured 0.3.5's OS rollout, the only drain the cluster had:
six nginx replicas, two per node, and the app dropped to three of six for
about 17 seconds per node. The rollout cleared the node's readiness, the
scheduler saw replicas on an unready node, and it moved them the way it moves
replicas off a node that has died: stop here, start there, at the same time.
That's right for a dead node, which has already stopped them. It's wrong for a
healthy one we're emptying on purpose.

So a drain has three rules. Replicas that can restart elsewhere **move**, and
the new one starts before the old one stops. Workloads that can't move are
**named**, not broken. And a clock running out **tears nothing down**.

### The drain record

A drain carries more than a mark. It has a timeout, it may be forced, and a
forced drain must remember what it stopped. That's `DrainRecord`, in
`src/cluster/drain.rs`:

```rust
pub struct DrainRecord {
    pub set_by: String,
    pub started_at_unix_secs: u64,
    pub timeout_secs: u64,
    pub force: bool,
    pub forced_stops: Vec<ForcedStop>,
}
```

The council holds one per draining node, in `DesiredState::drains`.
`DrainStart` writes it, and the operator's `Uncordon` removes it (more on
that below). We could have written
the drain's mark with `RaftRequest::Cordon` and kept the record somewhere
else, and #2106 left room for that. But then the leader would make two writes
that must agree, which is exactly what the record was built to avoid. So the
drain follows the subsystems' pattern instead: `Drain` isn't `set_directly`,
and the state machine's `sync_drain_cordons` makes the record's drain marks
match `drains` in the same entry that changes it. A direct `Cordon` with
reason `drain` is refused, naming `relish drain status`.

The mark's time is the record's start, with one exception we learnt from the
timeline (#3206). `relish drain --force` on a draining node replaces the
record, start included. Our first `sync_drain_cordons` copied the new start
into the mark, and the leader, which records a cordon line whenever a mark
changes, wrote "node-2 cordoned by a drain" a second time for a node that had
never stopped being cordoned. We could have taught the leader's comparison
to ignore a drain mark that only moved in time. But then the mark itself
would still say the node was cordoned ten minutes later than it was, and
`relish nodes` prints that time. So the fix is in the state machine, and
it's the rule `sync_reason` already had: a node that holds the mark from the
same setter keeps it, time included.

```rust
for (node, record) in &self.state.drains {
    let held = self
        .state
        .cordons
        .of_node(node)
        .iter()
        .any(|mark| mark.reason == CordonReason::Drain && mark.set_by == record.set_by);
    if !held {
        self.state.cordons.set(
            node,
            CordonReason::Drain,
            &record.set_by,
            record.started_at_unix_secs.saturating_mul(1000),
        );
    }
}
```

`.iter().any(...)` runs its closure over the marks and stops at the first
one it's true for. "The same setter" is a name, and a name isn't an owner:
later in this chapter an OS rollout drains nodes too, and its drain and an
operator's can carry the same `set_by`. So the two places where a drain
changes hands, `DrainStart` over a rollout's record and the `Uncordon` that
ends an operator's drain, clear the mark before the sync, and the drain that
follows gets a new one. If bob starts alice's drain again, the mark becomes
bob's, with bob's time, and the timeline says so. That one is a change.

`DrainStart` also computes `forced_stops` when it's forced: every replica on
the node whose app can't move. Doing it in the state machine, from the state
the entry applies to, means every replica records the same list. A leader
that computed it and sent it along would be sending its own view, which might
be a tick stale.

### Ending a drain in one entry

Ending a drain took us two tries. The first version had a `DrainEnd` request
that removed the record and the drain mark and left the operator's own cordon
alone, so `relish uncordon` wrote two entries: `DrainEnd`, then `Uncordon`.
Both were idempotent, and a crash between them left the node cordoned, which
is the safe side. The review let it through with a note.

But look at what it was: two writes that must agree, in the chapter that
opened by getting rid of them. A leader that died after the first left a node
with its drain ended and the operator's cordon still on, a state no command
asks for, until somebody ran `uncordon` again. And nothing but `uncordon`
ever wrote `DrainEnd`. So we deleted it, and the operator's `Uncordon` ends
the drain itself:

```rust
RaftRequest::Uncordon { node_id, reason } => {
    if let Some(refusal) = self.refuse_cordon_write(node_id, *reason) {
        return Some(CouncilResponse::Refused { reason: refusal });
    }
    self.state.cordons.clear(node_id, *reason);
    if *reason == CordonReason::Operator && self.state.drains.remove(node_id).is_some() {
        self.sync_drain_cordons();
    }
}
```

`BTreeMap::remove` hands back what it removed as an `Option`, so `is_some()`
says whether there was a drain to end, and we only resync the marks when
there was. `Operator` is the only reason `refuse_cordon_write` lets through
today, so the comparison is always true. It's there for the day another
reason can be cleared directly, which shouldn't quietly start ending drains.

One thing is lost. You can't end a drain and keep your cordon in a single
step: you'd uncordon and cordon again, and for a moment in between the node
could take work. Nobody has asked for that, and a request nobody writes is a
request nobody tests.

Removing a variant from `RaftRequest` changes the log's format, like adding
one. The 0.4.1 compatibility bump already covers it, and the note in
`src/compatibility.rs` says a cluster staged from an earlier 0.4.1 nightly
starts fresh.

### Moving without a dip

The moving happens in the leader's scheduling pass, `plan_pass` in
`src/cluster/orchestrate.rs`. A drained node is marked not ready (that's what
`moves_work` does), so its replicas no longer "hold", and the pass places
replacements elsewhere. That part already worked. What changed is what
happens to the old replicas: before, the pass dropped them from the decision
there and then. Now a replica of a moving app on a drained node is *leaving*,
and the pass keeps it in the decision until it's safe to stop.

Safe means the app keeps its availability budget without it. The budget is
the app's replica count less its deploy's `max_unavailable` (0 by default), so
a three-replica app with the defaults may not drop below three serving
replicas, even for a moment. "Serving" comes from the nodes' reports: a
replica the agent reports `Running` is `Healthy`, and the leader's cache now
remembers which `(node, app, ordinal)` triples are (`record_serving_instance`).

Our first version read that the same way for every replica, and a review
caught what it missed. The cache holds only nodes with a fresh report, so a
leader elected a moment ago, or one whose report from the drained node had
gone stale, saw the leaving replica as "not serving" and released it at once,
while its replacement was still starting. A one-replica app went dark for
exactly the moment the drain exists to avoid. Absence of evidence isn't
evidence of absence, so `retained_leaving` now asks the question the other
way round: a leaving replica serves *unless* its node's fresh report says it
doesn't.

```rust
serving: cache.get_node(&p.node_id).is_none()
    || cache.is_serving(&p.node_id, app_id, p.ordinal),
```

That alone would trap a replica on a drained node that dies: no report ever
comes, so it would "serve" forever. So a node that has gone (gossip no longer
lists it alive, or its reports lapsed past the grace; `Liveness::lost`)
isn't drained at all as far as the pass is concerned. Its replicas take the
dead-node path, which replaces them at once, because a dead node has already
stopped them.

The budget comes from the app's own `[deploy]` table, through
`DeployConfig::from_spec` (`drain::drain_budget`), not from
`DeployConfig::for_app`, which the rest of the scheduler uses. `for_app` gives a host app with a port a
`max_unavailable` of at least 1: its new instance can't bind the port beside
the old one on the same node, so its rollout must stop first. A drain's
replacement starts on another node, where the port is free, so that reason
doesn't apply, and borrowing the floor would let a one-replica host app go
dark during a drain.

The rule itself is a small pure function, `drain::releasable`. The
scheduling pass reaches it through `retained_leaving` and `drain::stoppable`,
which the next section explains:

```rust
pub fn releasable(
    leaving: &[Leaving],
    serving_staying: usize,
    floor: usize,
    must_keep: usize,
) -> BTreeSet<u32> {
    let may_stop = leaving.len().saturating_sub(must_keep);
    release_order(leaving, serving_staying, floor, may_stop)
        .into_iter()
        .map(|leaving| leaving.ordinal)
        .collect()
}

fn release_order(
    candidates: &[Leaving],
    serving_other: usize,
    floor: usize,
    may_stop: usize,
) -> Vec<Leaving> {
    let mut order: Vec<Leaving> = candidates.to_vec();
    order.sort_by_key(|leaving| (leaving.serving, std::cmp::Reverse(leaving.ordinal)));
    let mut serving =
        serving_other + candidates.iter().filter(|leaving| leaving.serving).count();
    let mut released = Vec::new();
    for candidate in order {
        if released.len() >= may_stop {
            break;
        }
        if candidate.serving {
            if serving <= floor {
                break;
            }
            serving -= 1;
        }
        released.push(candidate);
    }
    released
}
```

Two bits of Rust are new here. `sort_by_key` sorts by whatever the closure
returns, and a tuple compares field by field, so `(serving, Reverse(ordinal))`
sorts the replicas that serve nothing first (`false` sorts before `true`), and
within each group the highest ordinal first. `std::cmp::Reverse` is the
wrapper from Chapter 1's health-check heap: it flips its contents' ordering.
In Python you'd write `key=lambda l: (l.serving, -l.ordinal)`; Rust has no
negative for an unsigned number, so it wraps it instead.

`saturating_sub` is subtraction that stops at zero instead of wrapping round
(or panicking, in a debug build). `must_keep` can be larger than the number
leaving, and `0usize - 1` is the bug saturating arithmetic exists to prevent.

`must_keep` is how many leaving replicas have no replacement at all, because
no other node had room. Those stay whatever the budget says, the same way the
scheduler already keeps a stranded replica: an app short of room is better
off running where it is than not running.

Here's how one replica moves, tick by tick, with `max_unavailable = 0`:

1. The drain starts. The pass keeps the replica on node-2, places its
   replacement on node-3, and commits both. The app has two placements for a
   moment, one more than it asked for.
2. Node-3 starts the replacement. Until it reports `Healthy`, releasing the
   old one would leave nothing serving, so the leader grants no step, and
   the pass changes nothing and commits nothing (it doesn't grow the Raft
   log with the same placements).
3. The replacement serves. The leader's next tick commits a step for the old
   replica, and the pass that follows in the same tick drops it. Node-2's
   agent stops it the usual way, with its stop hook.
4. The tick after that sees the replica gone from the placements and
   releases the step.

What's a step? That's the next section.

### One ledger, two spenders

Our first drain kept its own books. It read `max_unavailable` from the app's
`[deploy]` table and checked it against the serving replicas it could see. A
rolling deploy does the same sum for the same app: Chapter 7's leader grants
a node a step only while the replicas down stay within `max_unavailable`.
Each was right alone. Can you see where two honest bookkeepers go wrong?

Take a two-replica app with `max_unavailable = 1`, mid-drain, and apply a new
version. In one tick the leader grants node-2 a rollout step that may take a
replica down. Node-2 hasn't acted yet, so both replicas still serve. The pass
in that same tick looks at the drain, counts two serving replicas against a
floor of one, and stops the replica on the draining node. A second later
node-2 stops its own. Nothing serves, and each side can show it stayed within
budget. The reviews of the drain called this out, and it's #3098's first
item.

#1776 had already put the rollout's steps in the council (Chapter 7's "One
budget for the whole cluster"), so the fix is to put the drain's there too.
One ledger, read by both planners:

```rust
pub struct AppRollouts {
    // ...the released specs, the rollout in flight, its history...
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relocating: Vec<ReplicaStep>,
}

pub struct ReplicaStep {
    pub ordinal: u32,
    pub from: String,
    pub holder: StepHolder,
    pub unavailable: u32,
    pub surge: u32,
    pub granted_at_unix_ms: u64,
}

#[serde(rename_all = "kebab-case")]
pub enum StepHolder {
    Drain,
    Move { id: u64 },
}
```

A rollout's `NodeStep` says "this node may roll its share to this version". A
`ReplicaStep` says "this one replica may leave this node", which is what a
drain needs: it moves replicas, not versions. `unavailable` is what the stop
costs: 1 when the replica stops before its replacement serves, 0 when the
replacement serves first. `surge` is recorded for whoever reads the record,
and nothing counts it yet (more on that below).

`StepHolder` is an enum whose variants carry different data, which Rust
allows and C's enums don't: `Drain` carries nothing, and `Move` carries the
id of the cold move that holds the step (#657, the next piece of this
chapter's work, which will adopt the same ledger). In Go you'd reach for a
struct with a `Kind` string and an `ID` that's only sometimes meaningful. Here
a `Drain` step can't have a move id by mistake, and a `match` on the holder
must handle both. serde writes it as `"drain"` or `{"move": {"id": 7}}`.

The steps live beside the rollout, not inside it. A rollout exists only
while a deploy is in flight, and most drains run with none, so
`AppRollouts::advance` now applies a change to the replica steps with no
rollout active, and a newer spec that supersedes the rollout leaves them
where they are. A step isn't marked finished: it's removed. The drain's own
record already says what the drain did.

#### One sum, two ceilings

Both planners read one number:

```rust
pub fn unavailable_in_flight(&self) -> u32 {
    self.relocating
        .iter()
        .fold(self.roll_unavailable_in_flight(), |sum, step| {
            sum.saturating_add(step.unavailable)
        })
}
```

`fold` is Rust's reduce: it starts from the first argument (what the
rollout's steps spend) and runs the closure over every item with the running
total. `plan_advance` in `src/cluster/rollout.rs` counts the replica steps as
replicas down before it considers any node, so a drain that has spent the 1
leaves the rollout waiting. The drain goes the other way: its floor is the
app's count less what's *left* of `max_unavailable` once the rollout's steps
and any move's steps have spent theirs.

```rust
fn floor(want: usize, max_unavailable: u32, spent: u32) -> usize {
    let left = max_unavailable.saturating_sub(spent);
    want.saturating_sub(usize::try_from(left).unwrap_or(usize::MAX))
}
```

Notice what's shared and what isn't. The ledger is one: every step either
planner grants is in it, and both read all of it. The ceiling each checks the
sum against is its own. The rollout's is the table the node rolls with
(`DeployConfig::for_app`), the drain's is the app's own
(`DeployConfig::from_spec`, for the host-app reason earlier in this chapter).
For most apps the two are the same number. For a host app with a port, the
rollout may spend 1 where the drain may spend 0, and the rollout's step
simply lifts the drain's floor back to the full count. So it's one ledger
with two ceilings, not one definition of the budget.

The drain's own steps aren't in `spent`. A replica that holds a drain's step
counts as stopped from the moment the step commits, whether its node has
stopped it or not, so the serving count the drain plans from already has it
missing. Counting it twice would be safe, and would stall a drain of two
replicas behind its own first step.

#### Granting and releasing

`drain::plan_app_steps` is the drain's planner, pure like the rollout's. For
an app with replicas on a draining node it asks `release_order` (the rule
above) which of them may stop now, and grants each a step. It prices the
step as it goes: every serving replica it lets go lowers the serving count
by one, and if that count is then below what the app wants, the step costs 1.

Releasing is where we had to think. The plan said "release the step once
enough replicas serve off the node", which works for one replica and
overcharges for two. Take four replicas, two of them leaving, with
`max_unavailable = 1`. The first stops early and its step costs 1. Its
replacement serves, so the second may stop early too, for another 1. If the
first step were still held because not all four serve off the node yet, the
ledger would say 2 against a budget of 1, while only one replica was ever
missing. So the rule became: the steps still spending never number more
than the replicas the app is short of. A step that cost nothing goes as
soon as the pass has dropped its replica. One that cost 1 is held while the
app is still short by it, oldest released first, and the release and the
next grant travel in one advance.

The property test (it's in the Tests section) then found the mirror image,
after sixteen thousand cases. A step keeps the price it was granted at. Say
a replica's step costs 1, and before the pass gets to stop that replica,
another replica that had failed comes back. By the serving count there's
room again for a second early stop. Grant it, and the ledger holds two steps
at 1 each against a budget of 1. So a grant has to pass two checks: the
floor, and the ledger. A step that spends is granted only while every step
in the ledger, with it, stays within `max_unavailable`. The second replica
waits one tick for the pass to use the first step.

One kind of step the budget can't bound at all: a replica its node reports
not serving costs nothing to stop. That's right for one broken replica, and
wrong for a health check that flaps on a whole node, where every replica
would read "not serving" in the same report and get a step in the same tick.
Chapter 7's rollout has the same hole and plugs it with "only alone", and the
drain now does too. When the app is already down by its budget or more, a
replica reported not serving gets its step only while no other drain step is
held, so they go one at a time.

A drain's steps also go when the drain ends, when the app is stopped or
deleted, and when the app no longer moves (someone gave it a volume). No
clock releases one. A drain past its timeout keeps its steps, for the same
reason it keeps its replicas: nothing is torn down because a clock ran out.

#### One write per app per tick

The leader commits the drain's steps in the entry that already carries the
rollout's, `RaftRequest::RolloutsAdvanced`. `RolloutAdvance` grew two fields:
`relocate`, the steps to grant, and `relocated`, the ordinals to release
(applied first, so one advance can release a replica's step and grant the
next). Why not a request of its own? Every advance names the record
`generation` it was planned from, and the council refuses one planned from an
older record as stale. Two writes for one app in one tick would each be
planned from the same generation, and the second would be refused every
time.

`rollout_advances` plans the rollout first and the drain second, and hands
the drain what the rollout will spend *after* this tick's advance
(`roll_unavailable_after`). That ordering is what closes the race we started
with: the rollout's new step is counted before the drain decides anything.
An app with a replica on a draining node is now planned even when no rollout
gates it (`drain::apps_in_motion`); with no drain and no step held, the
leader still reads no reports for it.

Building the advance uses the struct update syntax from Chapter 1:

```rust
let mut advance = roll
    .unwrap_or_else(|| RolloutAdvance::new(app_id.clone(), generation, now_unix_ms));
advance.relocate = steps.relocate;
advance.relocated = steps.relocated;
```

`unwrap_or_else` takes a closure and only runs it when the `Option` is
`None`, so the empty advance is built only when the rollout had nothing to
say.

The state machine does little with a step, on purpose. It refuses a second
step for an ordinal (so a move can't take a replica a drain is moving), holds
at most 256 per app, and checks that a drain's step names a replica that is
committed on a node that is being drained, since the leader planned from a
state that may have moved on. When a drain ends, `sync_drain_cordons`, which
already runs whenever the drain records change, drops that drain's steps in
the same entry (decommissioning a draining node ends its drain too, and does
the same):

```rust
pub fn drop_ended_drains(&mut self, still_draining: impl Fn(&str) -> bool) -> bool {
    let before = self.relocating.len();
    self.relocating
        .retain(|step| step.holder != StepHolder::Drain || still_draining(&step.from));
    let dropped = self.relocating.len() != before;
    if dropped {
        self.generation += 1;
    }
    dropped
}
```

`impl Fn(&str) -> bool` in argument position means "any closure or function
that takes a `&str` and returns a `bool`". The compiler generates a copy of
`drop_ended_drains` for each closure type it's called with, so there's no
function pointer and no allocation, where Go would take a `func(string) bool`
value. The generation moves, so an advance the leader planned while the
drain was still running is refused as stale.

And the pass? `retained_leaving` now calls `drain::stoppable`, which stops
only a replica that holds a committed drain step from its own node, and asks
`release_order` again with the pass's fresher view. The step is the leader's
leave; the rule is still checked at the moment of stopping. A stopped app
(one that wants no replica at all) has nothing to keep serving, so its
replicas leave a draining node with no step.

A leader change needs no code. The steps are in the council, a new leader
reads them like any other state, and the one-step-per-ordinal rule means it
can't grant one twice.

#### What the two do to each other

A few behaviours fall out of sharing, and it's better you hear them from us.

A node a drain is emptying gets no rollout step for an app that moves off
it (`NodeProgress::leaving`). Rolling a replica in place on a node it's about
to leave is wasted work. Its replacement starts the current version on its
new node as a first placement, which has never been gated, because it costs
no running capacity.

Our first version said "draining" where it should have said "emptying", and
a review caught the difference. A replica with nowhere to go (no other node
has room) isn't moving, however long its node has been draining. Passing its
node over left the rollout waiting on a move that wasn't happening: mixed
versions until someone uncordoned the node, and nothing said why. So
`drain::emptying` asks whether the move is under way: a replica holds a
drain's step, or at least one replacement is placed off the draining nodes.
And a drain past its deadline has stopped promising to finish, so nothing
waits for it (`nodes_being_emptied`). A draining node that fails either test
rolls its replica where it is, like any other node.

While the rollout does wait, it says so. #3082 had already given an app's
evidence a `rollout_waiting_on` list for steps held by nodes out of the
cluster. A `RolloutWait` now carries a reason, and `rollout_waits` adds the
nodes a drain is emptying. `relish history` prints "rollout 4 waits for the
drain of node-3", and `relish wtf` raises it as a warning that points at
`relish drain status`.

That deadline is the one place the rollout's planner reads a wall clock. It
compares the leader's clock with a drain's deadline, to the second. Two
leaders whose clocks disagree differ only around that second, and the worst
either does is grant a step a moment sooner or later.

That replacement, starting the new version outside any step, counts as a
replica down on its new node until it serves, so the rollout takes nothing
else down past the budget while it starts. If the new version is broken, the
replacement never serves, the drain never stops the old replica, and the
app keeps its capacity. We left that as it is and pinned it with a test.

The accounting errs on the careful side. A rollout step that has already
taken its replica down is counted by the drain twice, once as a step and
once as a missing replica, so a drain may wait a tick or two longer than a
perfect ledger would make it. It never stops one early.

### What doesn't move

`drain::classify` sorts an app into one of three:

```rust
pub enum AppDrain {
    Moves,
    Stays,
    Blocked(Blocker),
}
```

A daemon set's copy **stays**: it runs on every node by design, and its log
shipper should keep shipping. An app with a managed volume or a host path is
**blocked**, with a `Blocker` saying which: its data is on the node, and
starting it elsewhere would start it on an empty disk. Moving a volume app
cold is the next piece of this chapter's work (#657). Everything else
**moves**. `Liveness::keeps`, which decides whether a committed placement
stays where it is, gained one rule: a placement on a drained node stays if
its app doesn't move, unless the node has gone, when it's lost like any
other dead node's.

With cold moves (#657), a volume app needn't wait. `relish drain NODE
--move-volumes` adds a fourth answer, `AppDrain::ColdMoves`, and the leader's
scheduler asks the council for a cold move of each such replica, one per
app at a time, to the emptiest node that can run it. "Can run it" is the
same question an operator's `relish move` gets asked (the fit check from
the review's loose ends, below): the leader builds the cluster's view once,
reserves every committed placement and every move moving in, and asks
`node_refusal` about each candidate in turn, reserving each move it
requests before judging the next. A target that's full would take the
move all the way to activation and then fail to start the replica, which
ends `recovery-required` and needs an operator. A drain is meant to finish
on its own, so with no node that fits, the replica waits, and the leader
logs why, once each time the reason changes. It's an opt-in,
not the default: a cold move stops the app while its volume travels, and
that's a choice the operator makes, not one a drain makes for them. The
move holds a step in the same per-app ledger a drain's and a rollout's
steps spend, so a drain never moves more of an app at once than its
`max_unavailable`. And the drain isn't done until each move has completed,
because a move that activated and then failed leaves the replica somewhere
the operator needs to look.

Which moves does a drain wait on? Our first answer compared clocks: a move
requested since the drain began. Two machines' clocks never agree, so the
answer became the move's source. Every activated move off the node that
hasn't completed holds the drain, whoever asked for it, with or without
`--move-volumes`. One that waits for recovery holds it until someone
resolves it. A released one doesn't: its source copy is set aside and the
replica is back with ordinary scheduling, so the node isn't needed for it.
But that copy, the tombstone, may be the replica's last good one, so the
status lists the move under `released` and `relish drain status` prints it
first: don't wipe the node yet. Before it writes a request, the leader also
asks the council's own admission question (`cold_move_plan`), so a move the
council would refuse costs no Raft entry, and the replica is returned as
waiting, with the reason in words.

`--force` changes that for the blocked ones. A forced replica fails `keeps`,
and the app's replica target drops by one for every forced stop recorded
against it (`forced_stop_count`). Without that second part, the pass would
see a volume app short of a replica and start one on another node, on an
empty volume, which is the opposite of "leaves its data in place". When the
drain ends, the target comes back, and a volume app's replica goes home
through the same `VolumeHome` path a stopped app takes. (For an app with two
replicas it didn't, until #3488: see "The home a drain forgot" below.)

Job work doesn't move either. Grants already skip a cordoned node (#2754). A
chunk of a run that replays at least once (a task array, or a job with
`replay_unknown`) goes back to the queue: the task-array leader's tick treats
a holder on a drained node like a lost one and writes `Requeue`. A chunk of a
single-attempt run is waited for until it finishes, because running it twice
is exactly what its owner said not to do.

### What the timeline keeps

`relish drain` prints what's happening while you watch. An hour later, when
somebody asks why `db` was down at ten past eight, you want the same story
from `relish timeline` (chapter 19). So what does a drain leave behind?

The requests were already there. The API's audit layer records every audited
route, so `node.drain_started` and `node.uncordoned` reached the audit log
the day the routes were written. They read badly, though: `node.drain_started
by alice` doesn't say which node, and nothing said how long she gave it or
whether she forced it. The layer builds its message from the app and the
namespace, and a node action has neither. Now it names the node from the
`target_node` detail, and a handler can add a few words under a `summary`
detail, which the layer moves into the message:

```text
node.drain_started node-2 by alice (timeout 10m, forced)
```

That's all the audit can say, because it's written when the request is
answered, before anything has moved. Everything after that is news the
request doesn't have: what the drain found on the node, which replicas block
it, that the timeout passed, that the node is drained. We didn't add a store
for it. The chapter's cordon events already showed the pattern: the leader's
loop keeps what it saw last tick, compares, and records the difference in its
events ring. `src/cluster/drain_events.rs` does the same for drains.

What does it compare? Not the `DrainRecord`. "Drained" and "timed out" aren't
in the record, or anywhere else in the council: they're worked out by
`drain::status`, from the record, the placements, the node's report and the
clock (the next section). So the observer keeps each node's last
`DrainStatus`, and the leader's tick hands it a fresh one per draining node:

```rust
pub fn observe(
    &mut self,
    now: &BTreeMap<String, DrainStatus>,
    now_unix_secs: u64,
) -> Vec<DrainEvent> {
    let Some(seen) = self.seen.as_mut() else {
        // The first look as leader: the previous leader recorded how
        // things got here.
        self.seen = Some(/* every status, marked as already announced */);
        return Vec::new();
    };
    // ...
}
```

`self.seen` is an `Option<BTreeMap<..>>`, and `None` means "this leader
hasn't looked yet". `as_mut()` turns `&mut Option<T>` into `Option<&mut T>`,
so the `let ... else` can borrow the map inside for the rest of the function
without taking it out of `self`. A node that stops leading calls `forget()`,
which puts `None` back.

A node that's in `now` and wasn't in `seen` has a drain that **started**. One
that's gone from `now` has a drain that **ended**. In between, the phase
turning to `TimedOut` or `Drained` is recorded once each. That "once" needs a
flag per drain, and a real cluster taught us why. A status with no fresh
report from the node is `Draining`, whatever else is true, so a drained node
whose report arrives a second late goes `Drained`, `Draining`, `Drained`.
Comparing phases alone would announce "drained" twice. The observer keeps
`said_drained` and `said_timed_out` beside each status and clears them only
when the drain itself is new: `relish drain --force` on a draining node
writes a new record with a new start, and that reads as "started again,
forced".

Where does the loop get each status? `drain::status` needs to know what the
node itself says it runs, and by now that's two things: the replicas in its
state report and the job chunks it still runs, which only the task-array
service knows, from each node's answer to its last sync. The API's status
route had both to hand. The loop had the reports and nothing else, and our
first version passed "no chunks", so the timeline could say "drained" while
`relish drain status` was still counting a run's last chunks. Two readers of
one fact, with two answers.

The fix is to have one builder, `drain::node_activity`, and make both call
it. That left a wiring problem. `bun` spawns the scheduling loop early and
builds the task-array service and the API's member table some 1,500 lines
later, each with a dozen dependencies of its own. Moving either would have
been a refactor of `main`. So the loop takes an empty handle, and `bun`
fills it when the pieces exist:

```rust
#[derive(Clone, Default)]
pub struct DrainView(Arc<std::sync::OnceLock<DrainViewParts>>);

impl DrainView {
    pub fn set(&self, known: KnownMembers, task_arrays: Option<Arc<TaskArrayService>>) {
        let _ = self.0.set(DrainViewParts { known, task_arrays });
    }
}
```

`OnceLock` is the standard library's write-once cell: `set` stores a value
the first time and refuses afterwards, and `get` hands back `Option<&T>`
without locking once it's set. Wrapped in an `Arc`, every clone sees the same
cell, so the copy `bun` kept can fill the one the loop is already reading.
It's the tool for "this arrives later, once, and never changes", and it
saves an `RwLock` that would only ever be written at startup.

What the loop does before the handle is filled matters more than the handle.
It can't vouch for the node's chunks, so it says so: the activity is `None`,
the status is `awaiting_report`, and nothing is called drained. Unknown is
never read as zero. The test for it feeds the three cases in order, an
unknown count, a run still running three chunks past the timeout, and then
none, and checks the ring holds `started`, a `timed_out` that names run 12,
and one `drained`.

An observer that looks once a second and remembers in one process has
blind spots, and the module's doc comment lists them rather than leave them
to be found. A drain that starts and ends inside one tick leaves only its
requests. A leader change loses whatever happened between the old leader's
last tick and the new one's first look, because the new leader seeds from
what it finds: no `started` for a drain that began in the gap, no `drained`
for one that finished in it. What one leader never does is say something
twice. We chose silence over repetition because a second "drained" an hour
later would send someone looking for a second drain. The requests are in the
durable audit log either way, and `relish drain status` always says where a
drain stands now.

"One leader" is as far as that promise goes. A leader cut off from the
others keeps ticking until it notices it has been replaced, and in that
window it can record a change the new leader records too. The loop skips a
tick when the reports it reads aren't from its own term, which narrows the
window and can't close it: each leader writes to its own ring, and nothing
either of them can see says the other has already spoken. After a partition
the merged timeline can show one transition twice, once from each node.

One of those blind spots turned out to be a lie, not a gap, and an
integration run on a real cluster found it three times out of three. Drain a
node, poll `relish drain status` until it says `drained`, uncordon at once.
The API answers from the live state, so it knew the node was drained. The
loop hadn't ticked yet, up to two seconds behind, and its last status still
listed a replica as stopping. Then the record was gone, and the observer
wrote the only thing it knew: "ended with 1 replica still stopping: it stays
where it is". No `drained` event, and a sentence that was wrong twice. The
replica had stopped; and a stopping replica never "stays" anyway.

A stale status is fine for noticing that something changed and no good for
saying what's true now. So when a record has gone, the loop takes a last
look: it puts the record back into a copy of the state, asks `drain::status`
how that drain would stand at this moment, with what the node reports now,
and hands the answer to `observe_with_ends`. A drain that was drained when it
ended gets its `drained` event and then "ended: the node was drained". The
copy costs a clone of the desired state, but only on a tick where a drain
ended. And the end's sentence now sorts what's left by what becomes of it:
what hadn't moved stays where it is, what was stopping still stops, job work
there carries on.

We record the end from the record disappearing, not from the request that
removes it. For an operator's drain that's `relish uncordon`. An OS rollout
that owns its drains (#661) ends them by itself, and the observer doesn't
need to know how. For the same reason the event says "ended", and leaves "by
whom" to the audit line next to it. What the observer does need to know is
whose drain it was, and that gets its own section below.

The sentences are built from counts, and English makes that fiddly: "1
replica", "2 replicas", "it stays", "they stay". Two small helpers do most of
it. This one joins names the way a person would:

```rust
fn list_words(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [only] => only.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}
```

We met slice patterns in chapter 2. The new part is `rest @ ..`: the `..`
matches "everything else", and `name @` binds what it matched, so `rest` is
the slice of all items but the last. Three arms cover every length a slice
can have, and the compiler checks that they do. In Go you'd index
`items[len(items)-1]` and hope you'd tested the empty case.

The other helper keeps a list short. A `timed_out` or `ended` event names
what the drain still waits for under `details`: `moving`, `moving_cold`,
`blocked`, `stopping`, `jobs`, `job_chunks_running`. Our first version joined
every name. A decision's evidence is clipped to 200 bytes by `Decision`, as
chapter 19 showed, but these details aren't a decision's. The module builds
the map by hand, so nothing clipped them, and the review of the pull request
did the sum we hadn't: a node under the million-jobs load holds hundreds of
runs, so one event would carry several kilobytes per key into a ring of
1,024 events, and from there into every `GET /v1/events` answer and every
agent's timeline.

```rust
pub(super) const NAMES_LISTED: usize = 12;

pub(super) fn capped(mut names: Vec<String>) -> Vec<String> {
    let more = names.len().saturating_sub(NAMES_LISTED);
    names.truncate(NAMES_LISTED);
    if more > 0 {
        names.push(format!("+{more} more"));
    }
    names
}
```

`capped` takes the `Vec` by value and declares it `mut`. That `mut` is about
the function's own binding, not about the caller: the caller gave the vector
away, so the function may cut it short in place and hand it back, with no
copy. `saturating_sub` is subtraction that stops at zero. A plain `-` on two
`usize` values panics in a debug build when the answer would be negative,
and here "twelve or fewer" is the common case.

Twelve names and then `+288 more` is how `details.workloads` already listed
apps, so every list in a drain's and a move's own events now reads the same
way. Where a list is part of a sentence, as in the stalled drain's, the
count drops its plus sign and reads as prose does ("and 288 more"); that is
`capped_words`, the same cut followed by `list_words`. Nothing is lost, because the
sentence beside each list counts all of them ("300 replicas still to move")
and `relish drain status` names every one. The released moves get a smaller
number. Each is a whole warning sentence about a copy someone mustn't wipe,
so the event writes out the first three and then says ``297 more released
moves (see `relish drain status`)``.

#### Whose drain it is

Every sentence so far assumes a person started the drain. "It stays cordoned
until relish uncordon node-2" is good advice for alice. Once the OS rollout
drained each node before its reboot (later in this chapter), the same
sentence turned up under a drain alice never started, on a node `relish
uncordon` wouldn't release. The timeline was telling her to do something
that doesn't work.

The status already says whose drain it is: `owner`, an enum with two
variants, `Operator` and `OsRollout { rollout_id }`. So one small function
decides how every sentence names the drain:

```rust
fn drain_of(status: &DrainStatus) -> String {
    match &status.owner {
        DrainOwner::Operator => format!("drain of {}", status.node),
        DrainOwner::OsRollout { rollout_id } => {
            format!("drain of {} for OS rollout {rollout_id}", status.node)
        }
    }
}
```

A variant with fields, like `OsRollout { rollout_id }`, is Rust's answer to
a C tagged union, with one difference that matters: you can't read
`rollout_id` without first proving the value is an `OsRollout`. The pattern
in the `match` arm does both at once. It tests the tag and binds the field
to a local name, for that arm only. An operator's drain has no rollout id,
and there's no way to write code that reads one by mistake. `match
&status.owner` matches through a reference, so `rollout_id` is a `&String`
borrowed from the status, not moved out of it.

The name was the easy part. What each sentence promises had to come from
what the rollout really does, so we read `os::rollout::step` and wrote down
four facts:

- When the drain has nothing left the rollout waits for, the rollout tells
  the node to update and reboot. Once the node is back, the rollout stops
  holding it, and its cordon and its drain go in the same entry.
- Blocked work isn't something the rollout waits for. A volume app stays on
  the node through the reboot.
- If the drain runs out of time with work the rollout does wait for, the
  rollout pauses on that node. The node stays cordoned and the drain
  carries on. `relish os resume` gives it a fresh timeout, and `relish os
  resume --skip-drain` reboots without waiting.
- Nothing forces a rollout's drain, and `relish uncordon` doesn't end it.

So a rollout's `drained` reads "node-2 is drained after 2m for OS rollout
os-3: the rollout updates and reboots it, and uncordons it after (relish os
status)". Its `placement.drain_blocked` isn't a warning any more:
"default/db stays on node-2 through the reboot of OS rollout os-3", because
nobody has anything to decide. And its `ended` adds "the rollout no longer
holds the node". We didn't write "the node updated", because the record also
goes when the update fails or someone aborts the rollout, and a status can't
tell those apart. `relish os status` can. A resume is not on that list, and
we checked: `relish os resume` hands a stalled node's drain to the new run
in one council entry, so the record is replaced and never gone. The timeline
says "started again" under the new id, and records no end for the old one.

The timeout was where our first version went wrong, and it's worth
following, because the mistake is a common one. We needed to know whether
the rollout had paused. The rollout pauses when its drain is out of time and
`left_on`, its list of what it waits for, isn't empty. So we wrapped
`left_on` as `waits_on(&status)` and asked it from the observer: timed out
and still waiting means paused. It read well, and it was wrong in two ways
that a review found.

The pause is latched. Say a move is still under way at minute 30. The
rollout pauses and the node becomes `DrainStalled`. At minute 31 the move
finishes. Now `left_on` is empty, the drain reads `drained`, and our
observer announced "the rollout updates and reboots it". It doesn't. It
stays paused until someone runs `relish os resume`, however long that takes.
We had re-derived a decision from its inputs after the inputs had changed.

And a reboot looks like waiting. A node that's updating has stopped
reporting, so its drain says "no fresh report", which is on `left_on`'s
list. An update may take 45 minutes and a drain times out at 30, so a
healthy reboot got a warning that the rollout "pauses", with advice to
resume a rollout that was running.

Both come from the same place. What the rollout decided is in the rollout's
record, and we were guessing it from the drain. So we stopped guessing.
`drain::status` already reads the council's state, which holds the rollout,
and it now copies the one fact the readers need onto the status:

```rust
pub enum RolloutHold {
    Draining { waits: bool },
    Stalled,
    Updating,
}
```

`OsRollout::hold_on(node)` works it out with one `match` on a pair, the
rollout's phase and the node's:

```rust
match (&self.phase, &node.phase) {
    (OsRolloutPhase::Running, OsNodePhase::Draining) => Some(RolloutHold::Draining {
        waits: !node.skip_drain,
    }),
    (OsRolloutPhase::Running, OsNodePhase::Updating) => Some(RolloutHold::Updating),
    (OsRolloutPhase::Paused { .. }, OsNodePhase::DrainStalled { .. }) => {
        Some(RolloutHold::Stalled)
    }
    _ => None,
}
```

Matching on a tuple is how Rust writes a decision table: each arm is a row,
`{ .. }` means "this variant, whatever its fields", and `_` is every row we
didn't list. `is_node_cordoned`, which decides which nodes the rollout
cordons and drains, is now `hold_on(node).is_some()`. Two functions that
had to agree became one, and a test walks every pair of phases to make sure
they do.

The readers word by the hold. `Stalled` is the warning, whatever the drain
has left: "timed out after 30m with 1 replica still to move: the rollout
paused on it", and if the node drains afterwards, "is drained after 31m for
OS rollout os-3, but the rollout paused on it when its drain timed out and
stays paused: relish os resume carries on with the update". `Updating` is an
info line: "the rollout is updating the node and no longer waits on its
drain". `waits: false` is `relish os resume --skip-drain`: "the rollout was
told not to wait on this drain". `waits_on` is gone, and nothing outside
`os::rollout` asks what the rollout waits for any more.

One case is left over. Between the drain's clock running out and the
rollout's loop acting on it there's a tick in which the hold still says
`Draining { waits: true }`. The rollout is about to pause, or about to tell
the node to update, and the observer can't know which. So it says nothing
yet, and records the timeout on the tick the hold changes. An event a tick
late beats one that's wrong. That tick can be a long one: a council node
the council can't spare sits there until quorum is back. A leader elected
meanwhile finds a timed-out drain on its first look, and a first look
normally takes what it sees as already said. Not this: nobody has said it,
so the new leader's seed leaves it unsaid, and it says so when the rollout
acts.

There's also one thing the hold can't say. A cluster's only live node isn't
waited for either, but "only live node" is gossip's knowledge, and the hold
comes from the council's record. We left it out, because a lone node is
told to update within a tick of its drain starting, and from then on reads
as `Updating`. For that one tick the sentence has to be true anyway, so it
says the rollout reboots the node "once everything it waits for is off it".
On a lone node that's nothing.

The late `drained` needed care too. Remember the last look: a drain that turns
out to be drained only when its record goes gets a `drained` event, then
`ended`. For an operator's drain that's right. For a rollout's it would
announce "the rollout updates and reboots it" after the reboot. So a
rollout's drain skips the late `drained`, and its end says "the node was
drained".

Each event also carries the answer for a program: `owner` in its details,
`operator` or `os_rollout`, and `rollout_id` beside the second. And
`same_drain`, which decides whether two statuses are one drain or a drain
started again, compares owners too. Before, it compared the start, the
timeout, `force` and `set_by`. An operator's principal can be any text, so
a rollout's drain and an operator's could in principle match on all four.
`relish drain` on a node the rollout is draining makes the drain the
operator's, and the timeline should say "started again", because from then
on different rules apply.

#### Decisions, with rules

Some of what a drain does is a decision about one app, and chapter 19 gave
decisions a shape: an event whose `details` carry a `rule` from the catalogue
in `src/bun/decisions.rs`, plus the evidence. A drain makes three, and a
fourth, `placement.drain_waiting`, that the section "The replica with
nowhere to go" adds.

`placement.drain_blocked` says an app keeps its data on the node, so its
replica stays and the drain waits. `placement.drain_forced` says a forced
drain stopped such a replica where it was. The observer records both, per
app, from the `blocked` and `stopped` lists of the status. The third,
`placement.drain_moved`, comes from the scheduling pass. It fixes a hole: the
pass that placed a replacement recorded `placement.scored`, but the later
pass that stopped the old replica placed nothing new, so it recorded nothing.
A replica vanished from a node and the timeline was silent. `plan_pass` now
works out which leaving replicas this pass lets go and hands the decision
back in `PassPlan::drain_moves`; the loop records it once the placements
commit, like every other placement decision.

The event's sentence is written from the placements, not from the decision.
Our first version read the names back out of the evidence, which had already
been cut to 200 bytes, so a move of forty replicas ended in half a name and
an ellipsis and never said how many had stopped. `DrainMoved` carries the
full list beside the decision. Up to twelve replicas the sentence names them
all; past that it reads "stopped 300 replicas there (default__web-0, ...,
+288 more)".

"Moved" isn't always true, and that's a known limit. Scale an app from three
replicas to two in the same pass in which one of the three leaves a draining
node, and the pass drops that replica and records "moved default/web off
node-3", though nothing replaced it. The committed state can't tell the two
apart: an app that wants two and has surged to three, and an app that held
three and was just asked for two, have the same placements, the same count
and the same drain step. Ordinals don't help either. A replacement takes the
lowest free ordinal while the replica it replaces still holds its own, so a
replica a drain really moved can hold an ordinal at or above the count.

Two existing rules gained evidence. A `placement.scored` made during a drain
carries `leaving`, the replicas it replaces. And a placement carries
`cordoned` when a cordon changed what the scheduler could choose, with each
node's reasons: `node-2 (drain), node-3 (operator, upgrade)`. That's the
answer to "why didn't it go on node-2?", sitting on the decision that didn't
put it there.

Our first version put every cordoned node on every placement, and the review
caught what that costs. Evidence lives in the events ring, 1,024 events a
node, and an OS rollout that cordons its way through a hundred nodes would
have written a hundred names onto each decision made meanwhile, pushing real
news out of the ring (#3004). So `cordoned_evidence` asks a narrower question:
which cordoned nodes would have passed the filter for this app if they
weren't cordoned? It clones the node, clears the flag and runs the same
`passes_filter` the scheduler uses, so the two can't disagree about what
"could have run it" means. A cordoned node with no room for the app is no
part of why the app went elsewhere. The list names four nodes and counts the
rest, and `placement.drain_blocked` caps its per-replica keys the same way.

The move's sentence needed a second look too. It said the app "has the
serving replicas it needs without it", which is false in one case: the pass
also stops a leaving replica that isn't serving, whatever state the rest of
the app is in, because a replica that serves nothing adds nothing. The
sentence now says the app "can spare" it, which is true both ways, and a test
pins the case where nothing is serving at all.

We kept all three under `placement.`, though a `drain.` family would read
better. A rule's prefix is its `DecisionKind`, and a new kind is a new value
in the schema that `relish mcp` sends a model before every conversation,
which has a byte ceiling we've raised too often. They are placement decisions
anyway: where a replica runs, or doesn't.

One more design note. The drain's own events (`started`, `timed_out`,
`drained`, `ended`) name no single app, so `relish timeline --app web` would
miss them. An apply has the same problem and solved it with a `workloads`
detail the app filter already reads. The observer remembers every app the
drain has touched and lists them there, so an app that moved in the first
minute still sees the drain end.

The observer's tests in `drain_events.rs` feed it statuses and read the
sentences. `a_drain_through_the_api_reads_back_as_a_timeline` in
`src/bun/api/drain_timeline_tests.rs` does the whole thing: real requests
through the router into a council, the leader's own tick functions and
`plan_pass` between them, and a snapshot of the table `relish timeline`
prints. It found a bug the unit tests hadn't. A forced drain whose timeout
passed before the pass had dropped the placement said it "timed out with :",
because the replica was neither blocked any more nor gone. It's "still
stopping", and now the sentence says so.

That test also taught us something about clocks, the hard way. Its first
version failed on CI, on a pull request that had nothing to do with drains:
"drained after 10m21s" where the snapshot said "10m20s" (#3204). The handler
stamps the drain's start with the real clock, in whole seconds. The test's
ticks are synthetic:
`tick(620)` means "620 seconds later". Later than what, though? Each tick
read the real clock for itself and added its offset. Two readings of a
whole-second clock, a few milliseconds apart, differ by 0 on most runs and
by 1 when a second begins between them. So the duration was 620 seconds
plus a coin that almost always landed on 0.

The fix is one clock. A tick now counts from the start the handler stamped on
the drain's record, so `tick(620)` is 620 seconds into that drain, whatever
the real clock says by then. Looking for the same weakness elsewhere, we
found one more. The forced request starts the drain again, and at the time
a drain started again in a later second set its cordon again, which was one
more line in the timeline. Both requests ran in the same real second on
almost every run, so the snapshot showed a timeline that two requests ten
minutes apart could never produce. Now the test waits for the real clock's
next second before it forces the drain. A second test waits for one more
second after the forced request, which the old ticks turned into "10m21s"
every time, and checks the same snapshot.

Making the test honest paid off straight away. With the two requests in
different seconds, the snapshot had a second "cordoned by a drain" line, and
reading it we asked the obvious question: cordoned again, when it never
stopped? That's the bug `sync_drain_cordons` no longer has (#3206). The
test keeps its wait, counts the cordon lines, and the snapshot is a line
shorter.

The lesson is older than this project: a test that mixes a real clock with
a made-up one has two clocks, and sooner or later they disagree. Truncation
makes it worse. Two timestamps a millisecond apart can still be a whole
second apart once each has lost its fraction.

Neither of those runs the loop itself, so
`the_leaders_loop_records_a_drain_starting_and_the_node_drained` in
`tests/suite/drain_timeline.rs` does: `spawn_leader_scheduler` on a one-voter
council, a `DrainStart` written to it, and nothing but the loop to record
what follows. It has one wrinkle worth knowing. A leader's first look says
nothing, so a drain written before that look would never be announced, and
the test can't see when the loop has looked. It cordons a spare node first.
If the loop records that, it had looked already; if it stays silent, it found
the cordon there, and then clearing it is a change it has to record. Either
way the test knows before it starts the drain, with no sleep standing in
for "probably long enough".

Two cluster tests in `tests/cluster_failover.rs` run it on three real nodes.
`a_drain_reads_back_in_the_timeline_from_its_request_to_its_end` asks a
follower to drain the node that holds a volume app, and reads the timeline
through that follower the way `relish agent timeline` does: one audited
request, one `started`, the move of the app that can move, the block of the
one that can't, and no `drained` while it's there; then `--force`, the stop
recorded as a stop, exactly one `drained`; then uncordon and exactly one
`ended`. Reading through a follower also proves a peer decodes the new
`drain` kind. The leader-kill test from earlier in the chapter gained three
lines: one `started` before the kill, and afterwards, from the survivors, no
second `started` and one `drained`.

A move wasn't there when this was written. It is now: the end of this
chapter, "Moves in the timeline", gives a cold move `move` events beside
these, with the same `change` detail, and two `placement.move_*` rules next
to the `placement.drain_*` ones.

### Status, and the clock

`drain::status` reads the drain from the council's desired state: which
replicas are still placed on the node, sorted into moving, blocked and
staying, what was forced, and which runs still hold chunks there. Our first
version stopped there, so that any node could answer. But a placement leaving
the desired state isn't the replica stopping: the node gives it its stop
grace and runs its `pre_stop` hook first, and that can take a minute. So
`relish drain` could print "drained" and exit 0 while the node was still
stopping a replica, and an operator who pulled the power then would cut that
hook short.

So `status` takes a second input, what the drained node itself last said it
runs, as an `Option<NodeActivity>`. A replica in the node's fresh report that
isn't committed there any more is `stopping`. `None` means the leader has
nothing fresh to judge by, and the status says it's `awaiting_report`. Either
one keeps the drain from being `Drained`. The reports live on the leader, so
the API's `GET /v1/nodes/{node}/drain` now forwards to the leader, the way
`relish batch-status` does, and the leader passes in the drained node's report
from its aggregated state. A node that has gone runs nothing, so it counts
as an empty report rather than a missing one.

"Gone" needed more care than we first gave it. The route asked whether the
node was among the API's live members, and that list holds only the members
gossip calls `Alive`. A node that misses a single probe turns `Suspect`,
which a busy node does while running everything it ran a second ago. So one
dropped packet made a draining node "gone", its activity empty and its drain
`Drained`, and `relish drain` would have exited 0 over a node still full of
replicas. Nobody hit it; a reviewer read it. Now the question has its own
type:

```rust
pub enum NodePresence {
    Present,
    Gone,
}

impl NodePresence {
    pub fn of(gossip: Option<NodeState>, retired: bool) -> Self {
        match gossip {
            _ if retired => NodePresence::Gone,
            Some(NodeState::Dead | NodeState::Left) => NodePresence::Gone,
            Some(NodeState::Alive | NodeState::Suspect) | None => NodePresence::Present,
        }
    }
}
```

Only proof makes a node `Gone`: gossip confirmed it dead, it announced that
it was leaving, or an operator decommissioned it. `None` is a node the
roster doesn't know, and we made that `Present` on purpose. Not knowing
isn't proof, and the cost of being wrong is lopsided: a drain that waits too
long is an annoyance, and one that says "done" too early gets a machine
switched off. A node dead for so long that the roster forgot it is the case
that waits; `relish decommission-node` ends it, and that's the operator
saying it has stopped.

Why an enum for two values, when a `bool` would hold them? Because the bug
was a `bool`. `is_member: bool` let each caller decide what "member" meant,
and the first caller decided wrong. `node_activity` now takes a
`NodePresence`, the only way to make one is `NodePresence::of`, and that's
where the rule lives. The match is exhaustive, too: add a fifth gossip state
and this function stops compiling until someone says which side it's on.

### The replica with nowhere to go

The 0.4.1 rehearsal found a drain that sat for ten minutes saying something
false (#3218). The soak pins one app with `placement.required =
["soak-bluegreen=yes"]`, a label only node 3 has. Draining node 3 left both
replicas where they were, which is what the scheduler should do: it never
drops a replica it can't replace. But `relish drain status` said, for the
whole ten minutes:

```text
  moving   default/soak-bluegreen replica 0: its replacement starts elsewhere first
```

No replacement was starting anywhere, and nothing said why. The status had
one bucket for every replica of an app that can move, and one sentence for
the bucket. It asked what kind of app this is. It never asked whether the
move could happen.

The scheduler already knew. When a pass can't place every replica an app
wants, it writes the app's shortfall into the council's state: how many it
placed, how many it wanted, and the first constraint that left no node
(`Unschedulable`, with an `UnplacedReason`). `relish apps` reads that
record. The drain's status now reads it too:

```rust
fn waiting_for_a_node(
    desired: &DesiredState,
    app: &AppId,
    spec: &AppSpec,
) -> Vec<WaitingWorkload> {
    let Some(short) = desired.unschedulable.get(app) else {
        return Vec::new();
    };
    let missing = short.wanted.saturating_sub(short.placed) as usize;
    // ... the app's replicas on draining nodes that would move, by ordinal ...
    leaving.into_iter().take(missing).map(/* a WaitingWorkload */).collect()
}
```

`let Some(short) = ... else { return ... };` is Rust's `let`-`else`: bind the
value when the pattern matches, and leave the function when it doesn't. An
app with no shortfall has nothing waiting, so every replica of it is
`moving`, as before.

Which replicas wait takes one more fact. Of the replicas it can't replace,
the pass stops the ones that aren't serving first, then the highest
ordinals, and keeps the rest: the serving replicas with the lowest ordinals,
as many as it's short of. The status takes the lowest ordinals, up to the
shortfall. That's the same set whenever the leaving replicas are all
serving, which is the usual case for an app that was healthy before the
drain. The council's state doesn't say which replicas serve, so when one
isn't, the status can name a different replica than the pass keeps. The
count is always right. An app that wants two, with one replacement placed and one not,
has one replica `waiting` and one `moving`.

A waiting replica gets its own list in `DrainStatus`, `waiting`, next to
`moving`. Each entry carries the scheduler's reason as the enum, not as a
sentence, and the app's required labels when the reason is that no node has
them. Readers print it through one `Display` implementation, so `relish
drain status` and `relish wtf` can't word it differently:

```text
  waiting  default/web replica 1: no node can take a replacement: no ready node has its required labels (zone=a)
```

The leader's drain observer records a decision the first time a replica
shows up in the list, `placement.drain_waiting`, with the reason, the
labels and the instances. It comes a tick or two after `started`, because
the scheduler's verdict is written by the pass after the drain's cordon
lands. `relish wtf` raises `drain-waiting`, a warning, while the drain is
within its timeout: nothing will finish this drain except a change somewhere
else.

That tick or two matters for the `started` line too. It's written when the
observer first sees the drain, and by then the scheduler hasn't yet said
which replicas no node can take, so a replica that's about to wait is still
in `moving`. "2 replicas to move" would be a promise the drain can't keep, so
the start says `2 replicas to move or wait`, and the `placement.drain_waiting`
decision after it says which. If the pass has already sorted them, as when a
drain starts again, it says `1 replica to move, 1 replica with no node to
move to`.

`relish apps` reads the same shortfall from `desired.unschedulable`, and at
first printed it the way it prints any short app: `pin-web (namespace
default) is unschedulable: placed 0 of 2 replicas`, while both replicas ran
and served on the draining node (#3238). The words were true of the
replacements and read as an outage. So the desired-apps evidence carries the
drain's waiting replicas, computed by the same `waiting_for_a_node`, and when
they make up the whole shortfall and at least as many replicas run, the line
says `waits on a drain: its replacements can't be placed (0 of 2)`, with the
labels. An app with nothing running is still unschedulable: then it is down.

"The first time" is per replica, not per reason. If the scheduler's verdict
changes while the replica waits (no room, then no label), that's the same
wait and nothing more is said. A replica that starts moving and then waits
again is a new wait, and so is a second replica of the app joining the list.

We first meant to compute the reason per node, with the filter a cold move's
target goes through (`reserved_move_fit`), which would name each node and
what it lacks. That needs the scheduler's view of every node's labels and
capacity. The status is a pure function of the council's state, and three
callers rely on that: the API, the timeline's observer and the OS rollout.
The API can ask the scheduling loop a question, as a move does for its
target, but each question costs the loop a tick, and `relish drain` asks for
the status every two seconds. So the status says what the council already
holds, the scheduler's first constraint, and stays a pure function. Naming
each node is a follow-up (#3237), if the one reason turns out not to be
enough.

What that fix didn't change is what such a drain does. `relish drain` still
follows it to its timeout, since a node that gains the label lets it move.
And `--force` didn't stop the replica: `forced_stops` listed blocked
workloads only. Whether it should was a policy question, so at first the
messages stopped offering `--force` for a drain that only waits.

### Forcing a replica that waits

The answer to the policy question came with the next issue (#3227): yes. You
drain a node because you need it empty. If the only thing left on it is a
stateless replica that no other node can take, waiting for a label that
will never arrive isn't maintenance. `relish drain NODE --force` now stops
that replica too, and the app runs below its count, on purpose, until you
uncordon the node.

Most of the machinery was already there. A forced drain records a
`ForcedStop` for each replica it stops, `wanted_replicas` subtracts those
from the app's count, and the scheduler doesn't start a stopped replica
anywhere while the drain lasts. That was built for volume apps, whose data
is the reason they can't go elsewhere. A replica with nowhere to go needs
the same three things, for a different reason. So `Blocker` gets a third
variant, and the stop carries the scheduler's reason:

```rust
pub enum Blocker {
    ManagedVolume,
    HostPath,
    /// It could move, but no other node can take it.
    NoNode,
}

pub struct ForcedStop {
    pub app: AppId,
    pub ordinal: u32,
    pub blocker: Blocker,
    /// The scheduler's reason, for `Blocker::NoNode`; `None` otherwise.
    pub reason: Option<UnplacedReason>,
}
```

A Rust enum variant can carry data, so `NoNode(UnplacedReason)` was the
first thing we wrote. We took it out for the JSON. serde writes a variant
with no data as a string (`"managed_volume"`) and one with data as an
object (`{"no_node": "no_room"}`), so `blocker` would have been a string in
some rows of `relish drain status -o json` and an object in others. An
agent reading that field shouldn't need to check its type first. The
`Option` field keeps `blocker` a string everywhere, at the price of two
fields that have to agree, and only `forced_stops` ever builds a stop.

`forced_stops` runs inside the state machine, when it applies the
`DrainStart` entry, so it may read nothing but the council's state: every
node applies the same entry and must record the same stops. That's fine
here, because the list of waiting replicas is itself a pure function of
that state. `forced_stops` calls `waiting_for_a_node` for each app on the
node and adds what it returns.

That purity has a consequence you can see from the command line. The
scheduler writes an app's shortfall a pass after the drain's cordon lands.
So on a node that isn't draining yet, `relish drain NODE --force` finds no
replica waiting, and stops none. A pass or two later the replica shows up
as `waiting`. Now nothing more will happen by itself, so `relish drain`
stops following and says so:

```text
node-3: draining (started by alice, times out 2027-01-15T08:30:00Z)
  forced: what can't move is stopped, its data left in place, and so is what was waiting for a node
  waiting  default/web replica 1: no node can take a replacement: no ready node has its required labels (zone=a)
a replica that came to wait after `--force` ran keeps running on node-3 and moves once another node can take it. Give one what the reason names; or run `relish drain node-3 --force` again: it stops the 1 waiting replica, and default/web runs 1 replica short until uncordon; or cancel the drain with `relish uncordon node-3`
```

Run it again and the replica stops. Could the drain do that second step
for you? There are two places it could. The state machine could add the
stops when the shortfall record lands, which is deterministic and about ten
lines. Or `relish drain --force` could send the request again when it sees
a replica waiting. We built neither, for the same reason. A shortfall isn't
always permanent. "No room" can be true for one pass, while another app's
surge holds the last free CPU, and false on the next. A drain that stopped
every replica the moment it was listed would take an app below its count
for something that fixes itself in two seconds. With the explicit second
run, a person has read the reason before anything stops. The stop is still
only as fresh as the scheduler's last pass, a few seconds at most, and
`relish uncordon` undoes it.

The record being a pass old matters in the other direction too. Right
after the stop is recorded, the council still says the app is one short,
because the scheduler hasn't run since. Read naively, that makes the app's
*next* replica on the node look stranded, and a second `--force` typed in
that window would stop a replica whose replacement is already starting.
`waiting_for_a_node` closes the window with what the council knows now:

```rust
let wanted = wanted_replicas(desired, app, spec)
    .map_or(short.wanted as usize, |now| now.min(short.wanted as usize));
let missing = wanted.saturating_sub(short.placed as usize);
```

`map_or` is `Option`'s "use this default for `None`, or apply this function
to the value". The app wants one fewer than the record says, so it's
missing one fewer, and nothing else waits.

The scheduler needed one line. A drain's stateless replicas go into a
`leaving` list, and a leaving replica stops only once its replacement
serves. A forced one is left out of that list, so the pass drops it at
once, the way it drops a forced volume replica. The app's count is already
one lower, so the pass places nothing in its stead and the app stops being
recorded as short: it runs fewer replicas because someone asked it to,
which isn't the scheduler failing.

One more thing turned up when we asked what happens next to an app that
runs short. Replicas have ordinals, `web-0`, `web-1`, and a new replica
takes the lowest free one. Suppose the drain stopped `web-0`, and then a
node elsewhere dies and takes `web-2` with it. The replacement would be
numbered 0. But the pass never keeps a placement whose ordinal a forced
drain holds stopped, so it would drop the new `web-0`, place it again, and
do that every tick. A volume app rarely got there, because its replicas go
home to their data. A stateless app gets there the first time anything else
changes. So `number_placements` now treats a stopped replica's ordinal as
taken until the drain ends, and the test for it failed with `[0, 1, 2]`
where it wanted `[1, 2, 3]` before the fix went in.

The words had to change in more places than the code. Every message that
talked about a forced stop assumed data: "its data left in place", "starts
there again". A replica stopped for want of a node has no data, and what
the operator needs to hear is the cost. So the status gets a line per app
that runs short, the timeline's `placement.drain_forced` decision says
"default/web runs 1 replica short until uncordon" with the scheduler's
reason, and `relish wtf` names the drain as the cause of the app's
`under-replicated` finding without mentioning data.

The review found what we'd missed about the count. "Run one short" was
written as the app's count minus the stops, on every pass. So take an app
of two with `web-0` stopped and `web-1` serving, and scale it to one: the
pass wanted one minus one, and stopped `web-1`. An autoscaler with a
minimum of one could take its app to none. The same sum had been there for
forced volume replicas since #656; nobody had scaled one down during a
drain.

What should a scale-down mean here? The operator asked for one replica,
and one is running. So the stopped replica is the one to retire. Each stop
now records the app's count when it was made, `replicas_at_stop`, and one
function, `still_held`, answers how many stops still count:

```rust
fn still_held(stopped: usize, replicas_at_stop: usize, replicas: usize) -> usize {
    let retired = replicas_at_stop.saturating_sub(replicas);
    stopped.saturating_sub(retired).min(replicas)
}
```

`saturating_sub` is subtraction that stops at zero instead of wrapping or
panicking, which is what you want from a `usize` that mustn't go negative.
A scale-down by one retires one stop. A scale-up retires none, so the app
still runs short by every stop.

The first version applied that sum when it read the state, against the
largest count among the app's stops, and the reviewer broke it on paper in
one message. Five wanted, one stopped, scaled to two, then another
stopped: the big scale-down leaves credit of three, which cancels the new
stop, so the replica we'd just stopped is wanted again. No single number
over all the stops gets that right, because it depends on the order things
happened in. So the order has to be in the state. After every entry it
applies, the council calls `settle_forced_stops`: it drops the stops a
scale-down has retired, the highest ordinals first, and stamps the rest
with the count the app asks for now. A stop retired once stays retired,
and when the next stop is recorded, all of an app's stops share one
number. It runs on every entry so that no path to a new count is missed:
an apply, the autoscaler, a rollback. With no forced stops, which is
nearly always, it does nothing. The scheduler's pass and the drain's own
planner both call it, through `held_stops`, and so does the status, so a
retired stop isn't listed as stopped and no line says the app runs short
of it. Two property tests cover it. One runs the sum over every count up to
sixteen: an app that had a replica running at the stop, and still asks for
one, never wants none. The other plays random sequences of stops and scale
changes against the rule in words (a stop holds one more, a scale-down
takes from the held stops first, a scale-up leaves them alone) and checks
the count after every step.

The second thing was smaller. Deleting an app left its stops in the
drain's record, so an app applied again under the same name ran short
until an uncordon nobody would connect with it. `remove_app` drops them
now.

#### The home a drain forgot

Take a database with two replicas, on `a` and `b`, each with its own volume.
You run `relish drain a --force`, reboot `a`, and uncordon it. Where does the
stopped replica start? We'd have said `a`, and so did the manual. It started
on `c`, with nothing in it (#3488).

The council did keep a record of where an app's volumes are,
`last_placed_nodes`, and every non-empty decision replaced it. With one
replica the drain's decision is empty, so the record survived, and that's the
case we had tested. With two, the decision said "just `b`", and so did the
record. After the uncordon the scheduler saw an app one replica short and
picked a node by score. A node that has just rebooted scores lower than one
that's been up for a day, so the most ordinary reason to drain a node was also
the one that lost it its replica. It was wrong during the drain as well:
`relish volumes` called the copy on `a` orphaned, and would have let you
delete it.

The record was a `Vec<NodeId>`, and a position in a list can't say "replica 0
isn't running, and its data is on `a`". Now it's a map from the replica's
ordinal to its node:

```rust
pub last_placed_nodes: Shared<HashMap<AppId, BTreeMap<u32, NodeId>>>,
```

A `BTreeMap` keeps its keys sorted, where a `HashMap` iterates in a different
order on every run. That matters in a state machine: each council member has
to reach the same answer from the same log, and "keep the lowest ordinals" is
only the same answer if all of them see the ordinals in the same order.

`record_homes` fills it. Placed replicas first, then the ones the app still
wants but that have no placement, each with the home it had:

```rust
let unplaced: Vec<(u32, NodeId)> = recorded
    .into_iter()
    .flatten()
    .filter(|(ordinal, _)| !homes.contains_key(ordinal))
    // ... less the decommissioned nodes ...
    .take(wanted.saturating_sub(homes.len()))
    .map(|(ordinal, node)| (*ordinal, node.clone()))
    .collect();
homes.extend(unplaced);
```

`recorded` is an `Option<&BTreeMap>`, and an `Option` is also an iterator of
zero or one items, so `into_iter().flatten()` walks the map if there is one
and nothing if there isn't. No `if` needed.

Notice what the function doesn't ask: whether a drain is on. Our first idea
was to look the stopped replicas up in the drain's record. That leaves a gap.
Uncordon `a` while it's still booting, and the drain's record is gone but the
replica isn't back; if `b`'s replica moves to `c` in that minute, its decision
would have wiped `a` from the list again. "The app wants two, one is placed,
so one home is owed" covers both, and a scale-down too: the app wants one, one
is placed, nothing is owed, and `a`'s copy really is orphaned.

The review found a home that wasn't one. An app with no volume has a replica
stopped by a forced drain, because no other node could take it, and then
somebody adds a volume to the spec. The old node was on record, so it became
the home of data that had never existed, and the app would have waited for
it. So only an app with a managed volume keeps an unplaced home. Our first
version of that rule was too simple, and a test caught it: take the volume out
of the spec during the drain, put it back, and the home was gone again. What
counts is what the drain stopped the replica on, which its `ForcedStop` has
in `blocker`. So for an app whose spec has no volume, and only for that one,
the rule does ask the drain.

Keeping the record was half of the fix. The scheduler only read it for an app
with no placement at all, so it would have ignored it. It now asks for each
missing replica, and skips those a drain still holds. And once a home can be
empty and spoken for, other code has to know it. A volume is one per app and
node, so the council refuses to move `b`'s replica onto `a` while `a` waits
for its own.

An OS rollout's drain is never forced, so none of this applies to it. Its
waiting replica stays on the node through the reboot, as before.

We nearly did change one thing by accident. The OS rollout decides when a
node may reboot from its own list of what the drain still waits for,
`left_on` in `src/os/rollout.rs`, and that list read `moving`, `stopping`
and the job fields by name. A pinned replica used to sit in `moving`, so
the rollout waited for it and paused at the drain's timeout. Moved to
`waiting`, it was in none of the fields `left_on` read, and the rollout
would have rebooted the node at once with the replica still on it. Every
test passed, because no test put a waiting replica in front of the rollout.
The review found it by reading each consumer of `DrainStatus` against the
new field. A match on an enum would have failed to compile; a struct's new
field is silently ignored by every reader that doesn't name it. `left_on`
now lists a waiting replica, and a test holds a waiting-only drain in front
of the rollout until it stalls.

### Blocked and stopped at once

The exit test on the quickstart cluster caught a smaller lie in the same
place. The first line `relish drain node --force` printed was `2 blocked, 2
stopped`; two seconds later, `2 stopping, 0 blocked, 2 stopped`. The same two
replicas, counted twice.

Both numbers were honest about where they came from. `DrainStart` writes
`forced_stops` in the entry that forces the drain, which is the property we
wanted in "The drain record". But `status` built `blocked` from the
placements, and the placements only go when the leader's next scheduling pass
drops them. For one pass, a replica was in the record as stopped and in the
placements as blocked.

The tempting fix is to leave a forced replica out of `blocked`. Then nothing
would hold the drain open: its placement is still there, so it isn't
`stopping` by the report's rule either, and the status would say `Drained`
before anything had stopped. So a blocked replica with a forced stop
recorded against it goes into `stopping` instead, placement or no placement:

```rust
AppDrain::Blocked(_)
    if record
        .forced_stops
        .iter()
        .any(|stop| stop.app == *app && stop.ordinal == ordinal) =>
{
    stopping.push(workload);
}
AppDrain::Blocked(blocker) => blocked.push(/* ... */),
```

The `if` after the pattern is a *match guard*: the arm is taken only when
the pattern matches and the condition holds, and otherwise the match carries
on to the next arm. `Blocked(_)` ignores the blocker, which the forced stop
already carries. Once the pass drops the placement, the node's own report
keeps the replica in `stopping` until it's gone, and the two lists are
deduplicated, so it's never there twice. The CLI names a forced stop once:
as `stopping` while it stops, then as `stopped`.

### The chunk that was still running

The review of that fix asked the same question about job work, and it had two
halves. A requeued chunk leaves the node in the council's state the moment
`Requeue` commits. Is the node still running it? And would the status notice?

We guessed the node's report might list task executors under some non-app
name, which would have made them `stopping` by accident. It doesn't. A node
reports its supervisor's instances, and tasks never go near the supervisor:
they run through the task runtime and are listed in `LiveAttempts`
(chapter 8). A test in `src/bun/agent/tests/job_faults.rs` registers an
attempt, takes a lease from the execution budget and asks the agent for its
report: no instances, 500 millicores of job reservations. So the answer to
the second half was no. The status said `Drained` while the node still ran a
chunk the queue had already handed to someone else.

The first half had a better answer. The node already stops a chunk that was
taken back: `TaskArrayNode::reconcile` cancels every chunk the leader's sync
call no longer lists, and the call comes about once a second. What was missing
was a way for the leader to know when the stopping was done. The reservations
in the report can't say, because an idle reusable executor holds one too. So
the node counts:

```rust
struct LiveChunks(Arc<std::sync::Mutex<BTreeMap<u64, u64>>>);

impl LiveChunks {
    fn count(&self, batch_id: u64) -> LiveChunk {
        *self.lock().entry(batch_id).or_insert(0) += 1;
        LiveChunk { counts: self.clone(), batch_id }
    }
}

struct LiveChunk {
    counts: LiveChunks,
    batch_id: u64,
}

impl Drop for LiveChunk {
    fn drop(&mut self) {
        let mut counts = self.counts.lock();
        if let Some(chunks) = counts.get_mut(&self.batch_id) {
            *chunks = chunks.saturating_sub(1);
            if *chunks == 0 {
                counts.remove(&self.batch_id);
            }
        }
    }
}
```

`LiveChunk` is a *guard*, and it's the Rust idiom for "undo this however we
leave". `Drop` is Rust's destructor: `drop` runs when the value goes out of
scope. `run_chunk` owns one `LiveChunk` for as long as it runs, and it has
three ways out (two early returns and the end). In Go you'd write a `defer`;
in C you'd need a `goto cleanup` on each path, and you'd forget one. Here the
compiler puts the decrement on all three, and on a panic too.

The count is a map from run (batch id) to chunks, and that wasn't the first
version. We started with one `AtomicU64` for the whole node, which was
enough to answer "has it stopped?". The review asked the next question an
operator would: stopped *what*? A drain stuck at "2 job chunks running" on a
node that held work for five runs doesn't say which run to go and look at.
So the node counts by run, and a run leaves the map when its last chunk
stops, so an empty map still means "nothing".

A map needs a lock, and this one is a `std::sync::Mutex` in a codebase that
otherwise uses Tokio's. The reason is `Drop`: it's an ordinary synchronous
function, so it can't `.await` a Tokio lock. That's the exception the
conventions allow, for the usual price: the critical section is one map
update, and the lock is never held across an `.await`. `entry(batch_id)
.or_insert(0)` is the map idiom for "the value for this key, creating it
first if it's missing": it returns a mutable reference to the slot, and `*…
+= 1` adds one through it. Python's `d.setdefault(k, 0)` followed by an
increment does the same in two steps.

There's one place where we drop the guard by hand, with `drop(live)`, just
before the chunk's result is published. The leader stops calling a node once
no run is active, so the last answer it keeps mustn't count a chunk whose
result it has just read. Dropping first makes "finished" imply "not live".

The count rides in every sync answer, as `NodeSyncResponse::live_chunks`, and
covers every run, listed in the call or not: a cancelled run's chunks count
until they've stopped too. The leader keeps the latest in `LiveChunkCounts`,
with one rule that took four tries to get right. All four are worth
showing, because the third one was wrong in a way that read as obviously
correct.

The first version kept the latest answer, full stop. That's wrong in one
direction: a call may tell a node about chunks it hasn't started yet, so an
answer from before that call can be too low.

The second version overcorrected. It made a node's count unknown from the
moment *any* call went out until the node answered it. That was safe, and it
made `drained` blink. The leader calls every node on every sync round while
any run is active, so for a millisecond or two per round a drained node's
count was unknown, and a status read in that window said `draining`. On a
quickstart cluster it showed once in fourteen reads, enough to fail a script
that checks the phase right after `relish drain` exits 0.

The third version reasoned like this: a node starts a chunk only when a call
lists one it isn't running, so a call that names the *same* chunks as the
one it last answered can't start anything, and the answer may stand while
that call is out. We wrote that down as a safety argument, tested it, and
shipped it to review. It's false. A node can be told about a chunk and not
start it: it hasn't got the run's template yet, or it has no room, or the
run's ledger won't open. It answers "running nothing", truthfully. The next
call names the same chunk, this time with the template, and now the node
starts it. If that call is slow, and the drain requeues the chunk in the
meantime, the council holds nothing for the node, the standing answer says
it runs nothing, and the status reads `drained` over a running chunk. That
is the exact bug this section set out to remove. The reviewer found it by
listing every place `sync` can return before it starts a held chunk. There
are seven.

The premise was "told a chunk" equals "running that chunk", and it isn't.
What is true is narrower: a node told it holds *nothing* can start nothing.
So the fourth version keeps the second's rule, with one exception:

```rust
pub fn asked(&mut self, node: &NodeId, held: &HeldSet) {
    let count = self.nodes.entry(node.clone()).or_default();
    let stands = held.is_empty()
        && count
            .answer
            .as_ref()
            .is_some_and(|(answered, _)| answered.is_empty());
    if !stands {
        count.answer = None;
    }
    count.told = held.clone();
}
```

`Option::is_some_and` takes a closure and answers `true` only for a `Some`
whose value passes it, which saves a `match` with a `None => false` arm. An
answer stands through a call only when that call tells the node it holds
nothing and the answer was to a call that said the same. Any call that names
a chunk makes the count unknown until the node answers. And once an answer
is dropped it stays dropped until a real one replaces it.

That's enough for a drain. The node is drained when the council holds none
of its work there and its count is a known zero; from then on every call
tells it "nothing", and the zero stands. Unknown is still `awaiting_report`,
never zero.

The same review found two smaller holes in the bookkeeping. Answers belong
to one leadership term: a leader that lost and regained leadership between
two ticks (parked in a slow write, say) never ran a tick as a follower, so
nothing cleared what it had heard, and another leader may have granted the
node work in between. The counts now carry their Raft term, a new term
starts empty, and a status read in a term the loop hasn't reached yet gets
"unknown". And an answer from a node the leader had already forgotten
(dropped from its targets while the call was out) used to be recorded
against an empty "told nothing", which the exception above would then have
trusted. It's now thrown away.

What should you take from four tries? That "can't" in a safety argument
wants the same treatment as an `unsafe` block: name the invariant, then go
and find every line that could break it. We'd named the invariant and
skipped the search.

A leader with nothing to tell a node used
to skip its call; now it keeps calling until the node says zero, or a chunk
killed just as its run ended would hold a drain open for ever.

One function, `drain::node_activity`, builds a `NodeActivity` from the
leader's reports, the node's count and its `NodePresence`, and it's a plain function of its
arguments: no locks, no `await`. The drain's API route calls it, and so does
anything else that has to wait for a node to empty, such as an OS rollout
before its reboot. Two copies of "is this node really empty?" would
eventually disagree, and the one that said yes too early would be the one
holding the reboot.

`NodeActivity` carries both inputs, and `DrainStatus::job_chunks_running`
lists the count as one entry per run: its id, its job's name when it has
one, and how many chunks. A leader that can't say is `awaiting_report` with
an empty list, never a list of zeros. The CLI gives a run a `stopping` line
only when the council holds none of its work on the node any more, which is
when its chunks can only be ones still stopping, and the line `relish drain`
prints as it follows names every run in the list, so a drain that's stuck
says where.

The phase is worked out, not stored. A drain with nothing left is `Drained`.
One past its deadline with work left is `TimedOut`, and that's all a timeout
does: it changes a word. The node stays cordoned, the moves carry on, and a
blocked workload is never stopped because a clock ran out. Only a person
typing `--force` stops one.

`relish drain` follows the status every two seconds and stops when the node
is drained, when it times out, or when only blocked work is left, since
blocked work won't finish on its own. Only a drained node exits 0, so a script
can't mistake "stopped waiting" for "done".

### Too many replicas: one rule for everyone

`relish uncordon` part-way through a surge leaves an app with one placement
too many, and the pass trims it back like a scale-down. A scale-down kept the
lowest ordinals (chapter 2), but the replacement may have taken a free
ordinal below the old replica's, and then trimming by ordinal would stop the
old, serving replica and keep the one still starting.

We could have fixed that for drains alone. We changed the rule instead, for
every app with a fixed replica count, so here it is in full. When an app has
more placements than it wants, the pass keeps the replicas their nodes report
serving, lowest ordinal first. If that doesn't reach the target, it fills up
with the others, lowest ordinal first. The rest are retired. How the app came
to have too many doesn't matter: an uncordon mid-surge, or you editing
`replicas = 5` down to 3.

```rust
holding.sort_by_key(|p| (!cache.is_serving(&p.node_id, app_id, p.ordinal), p.ordinal));
holding.truncate(want);
holding.sort_by_key(|p| p.ordinal);
```

It's the tuple key from `releasable` again. `false` sorts before `true`, so
`!is_serving` puts the serving replicas at the front, and `truncate` cuts
off the back. The second sort puts the survivors back in ordinal order,
because the rest of the pass expects them that way.

What changes for an app that never sees a drain? If it's healthy, nothing.
Every replica serves, the ordinal decides, and the highest go, as they always
did. The difference shows when it isn't. Say `web` has three replicas, `web-0`
is failing its health check, and you scale to two. The old rule kept `web-0`
and `web-1` and retired `web-2`: a healthy replica gone, and one left
serving. The new rule keeps `web-1` and `web-2`.

It costs the tidy numbering. The survivors of a scale-down used to be 0 to
N-1, and now they can be 1 and 2. That's fine, because an ordinal is a name
and was never a count: a new placement still takes the lowest free ordinal,
so the next scale-up fills the gap. But if replica 0 is special to you,
don't count on a scale-down sparing it when it's unhealthy.

"Serving" means what it meant for the drain: the replica's node said
`Healthy` in a fresh report to this leader (`is_serving`). A leader that has
just been elected has heard from nobody, so for its first seconds nothing
counts as serving and the rule is the old one, lowest ordinals first.

### Who may drain

The three routes, `POST /v1/nodes/{node}/cordon`, `/uncordon` and `/drain`,
change where every tenant's work runs, so they need an unscoped `Admin`
(`authorize_cluster_admin`), as decommissioning a node does, and they're in
the authorisation matrix in `src/bun/authz.rs`. The issue asked for "the
administrative node-state grant". The grant with that name today,
`alter_node_state`, belongs to Smoker's testing policy: a cluster has to allow
it explicitly before anyone can inject a node fault. Draining for maintenance
isn't a test, and tying it to a testing switch would turn it off on exactly
the clusters that need it most.

The routes also check the name. The exit test typed `relish cordon node-1`
on the quickstart cluster, because `relish local stop node-1` works there
and the manual's examples say `node-2`, and got a 404. The nodes were called
`rb-b61af60035e1-1` to `-3`. We looked at teaching the verbs the short form
and decided against it: `node-N` is `relish local`'s name for the Nth VM in
its own state file on your laptop, and nothing in the cluster knows that
order. Every other command that names a node (a fault's target, an address
move, decommissioning) takes the name `relish nodes` shows, and a second
naming scheme that only works on a laptop is a trap on the day you run the
same command against real machines. So the name stays exact, the refusal
now lists the live nodes, and the manual says what `node-2` stands for.
Uncordon got the same check, with one exception: a node that has gone may
still hold a cordon, so a name that's cordoned is always accepted. Before,
`relish uncordon typo` answered "it takes new work again".

A cordon and a drain record who set them, and the state machine refuses an
empty `set_by`. A node whose API has no tokens yet (before the cluster's
first one is made) lets every request through with no principal at all, and
the council's refusal, "a cordon names who set it", read like the operator's
mistake. The routes now refuse such a request themselves, with a 401 that
says there are no API tokens yet. `GET /v1/nodes/{node}/drain` reads, but it
names every app on the node, so it refuses a scoped token.

### What `wtf` says about it

The first run on a real cluster found the gap. We drained a node with a 45
second timeout, let it time out with a volume app and a host-path app
blocked, and asked `relish wtf`. It said `0 critical, 0 warning`. Then we
forced the drain and asked again: `service db/default has no healthy
backends`, critical, with advice to check the health check and the logs.
Both answers were true and neither was any use. `relish status` and `relish
nodes` already named the cordon, because they read the record. `wtf` didn't.

So `wtf` got a `cordons` check (`check_cordons` in
`src/relish/wtf/diagnose.rs`). Its evidence is one `Vec<CordonObservation>`:
each cordoned node with its marks, from the same capacity view `relish nodes`
reads, and its `DrainStatus` if it has one, from the same route `relish drain
status` reads. No new API field: everything `wtf` needed was already served.

The interesting decision was severity. `wtf` has two: critical and warning.
A cordon is neither. Someone did it on purpose, and a tool that warns about
every deliberate act teaches people to ignore it. So the check sorts by one
question: does this need a person to decide something?

- A plain cordon, a drain still moving work and a drained node don't. Each
  is a note: an OK row whose text the table shows, the way the `runc` row
  works.
- A drain with blocked workloads does, because the drain never stops them
  and so never finishes. That's `drain-blocked`. A drain past its timeout
  does too: `drain-timed-out`. And a forced drain holds replicas stopped
  until someone uncordons the node: `drain-forced-stops`. A drain whose
  replica no other node can take joined them in 0.4.2 (`drain-waiting`,
  "The replica with nowhere to go" above).

The match in `check_cordons` is short because `DrainStatus` already carries
the answer in its fields:

```rust
if drain.phase == DrainPhase::TimedOut {
    findings.push(drain_timed_out_finding(cordon, drain));
} else if !drain.force && !drain.blocked.is_empty() {
    findings.push(drain_blocked_finding(cordon, drain));
}
if !drain.stopped.is_empty() {
    findings.push(drain_forced_stops_finding(cordon, drain));
}
```

Each finding's words live in one function, so changing what `wtf` says is a
one-line edit and the logic above never moves. Where `relish drain` and
`relish nodes` already had the words ("2 workloads that can't move", "cordoned
by an operator (set by alice at ...)"), `wtf` calls the same functions
(`drain_cmd::work_left`, `nodes_cmd::cordon_reasons`) rather than writing
them again. Three commands that describe one thing in three ways is how
operators stop trusting all three.

What about the app the forced drain stopped? We kept `no-backends` critical.
The service is down for its callers, and it doesn't matter to them who
stopped it. An app under a kill fault is treated the same way. What we changed
is what the finding says next. `relate_to_forced_drains` in
`src/relish/wtf/causes.rs` runs after the checks, finds the app's findings,
and gives each a `cause` naming the node's `drain-forced-stops` finding, a
detail line saying which replica the drain stopped and who started it, and a
new suggestion: `relish uncordon`. It lives in `causes.rs`, not beside the
check, for a mundane reason. `relish agent explain` finds where a finding is
decided by searching `diagnose.rs` for its id, and a test insists each id
appears in exactly one function there.

Our first version of that pass was too eager, and a review caught it. It
blamed the drain whenever the app had even one forced stop. Take an app with
three replicas: the drain stopped one, and another is crash-looping. The
finding said "the app isn't broken", and sent an agent off to read the
drain's status while the crash loop went on. So the pass now asks whether the
drain covers the whole shortfall. For `under-replicated`, the app must be
short by no more replicas than drains stopped. For `no-backends`, drains must
have stopped every replica it wants. If not, the finding gets one line saying
the drain explains part of it, and keeps its own next step. A cause that's
only half true is worse than none.

`CauseRelation` grew a variant, `ForcedDrain`. Rust's `match` is exhaustive,
so the compiler pointed at every function that describes a relation in words
and refused to build until each had an answer for the new one. That's the
state-machine-as-enum rule paying rent again.

The OS rollout's drains (later in this chapter) put that question to the
check again, and it gave different answers. A rollout's drain with a volume
app on the node was raising `drain-blocked` on every node the rollout
touched, with advice to `--force` it or uncordon. Does a blocked workload
under a rollout need a person? No: the rollout doesn't wait for it, and it
rides the reboot. So a rollout's drain never raises `drain-blocked`. Its row
is a note: "OS rollout os-3 reboots node-3 once everything it waits for is
off it, with what can't move still on it, and uncordons it after (`relish
os status`)".

A pause is different. When a rollout's drain runs out of time with work the
rollout waits for, the rollout pauses, and that does need a person. We
looked for the finding that already said so and found none: `wtf` doesn't
read the rollout record at all, only each node's own update state. If we'd
dropped `drain-timed-out` for a rollout's drain, a paused rollout would
have shown as an OK row. So the finding stays, with the rollout's ways on:
`relish os resume`, `relish os resume --skip-drain node-3`, `relish os
abort`. It's raised from the hold ("Whose drain it is", above), not from the
drain's phase: while the hold is `Stalled`, even after the work that caused
the pause has moved and the drain reads `drained`. A timeout while the node
is updating is a note, since nothing is paused, and so is a skipped drain.
`relish drain status` ends with the same sentences, from the same function
(`drain_cmd::rollout_way_on`).

An app's rollout that waits for such a drain (`rollout-waiting-for-drain`,
and the same line in `relish history`) is told whose drain it is, not to
run `relish uncordon`. `wtf` lists what ends such a drain: the node's
reboot, its update failing, or `relish os abort`. Both are built from a `RolloutWait`, which named the
node and nothing about its drain, so it gained `os_rollout`, the owning
rollout's id, filled in where the wait is computed. Our first fix had `wtf`
look the node up among the cordons it had read, which `relish history`
couldn't do and `wtf --app` did only by luck.

Cold moves (`--move-volumes`, later in this chapter) gave the check three
more findings, sorted by the same question. A replica that's moving cold needs
nobody: it's part of the note, and with one of them the note says where it's
going and in which phase, `1 replica moving cold to node-1
(source-fenced)`. It's never counted as blocked. But a move that's
`recovery-required` does need someone: it holds the drain until it's
resolved. That's `drain-move-unfinished`, and its next step is the two
commands the manual gives for such a move. A released move holds nothing,
and still gets a warning, `drain-move-released`: the node may read as
drained while it holds the replica's last good copy, and "do the
maintenance" is the wrong thing to say about it. The third,
`drain-move-stuck`, is a hint more than a verdict. The leader cancels
a move that makes no progress for ten minutes before activation, and holds
one for recovery after it. `wtf` reads the same constants through
`plan::phase_deadline_ms` and compares them with how long ago the record
last moved on. That isn't the same as time in the phase. A move's record
moves on when its phase changes, and also whenever the leader commits
progress it has measured: bytes of a volume's copy, or the source's hashing
before that (`MoveChange::Progress` and `MoveChange::Alive`, later in this
chapter). A big volume can be `source-fenced` for an hour and never be
stuck. So the finding says "is source-fenced, with no progress recorded for
14m", not "has been source-fenced for 14m". If that's longer than the
deadline, the leader hasn't acted: it changed, and the new one started its
count again, or it can't write.

## The OS rollout waits on the drain

The drain was built for a person typing `relish drain`, but its first
customer is the OS rollout (#661). Until 0.4.1 the rollout's drain was the
one the Wyse lab measured: clear the node's readiness, let the scheduler
move replicas the way it moves a dead node's, and wait until nothing movable
was placed there, or five minutes, then reboot whatever was left. Now the
rollout drains each node through the record above, and waits for the drain.

Who writes the record? The rollout's leader loop could send `DrainStart`
itself, as `relish drain` does. But then the rollout's state and the drain's
would be two Raft entries apart, and a leader that dies between them leaves
a node draining with no rollout to end it, or a rollout waiting on a drain
nobody started. The cordon mark already had this problem, and the answer was
to write it in the same entry ([Writing the marks in the same
entry](#writing-the-marks-in-the-same-entry)). So the drain follows the same
rule. Every entry that changes the rollout (`OsRolloutStart`, `Update`,
`Clear`) ends with `sync_os_rollout_drains`, which makes the drain records
match the nodes the rollout holds:

```rust
self.state.drains.retain(|node, record| {
    !record.owned_by_os_rollout() || holders.contains_key(node)
});
for (node, since_ms) in holders {
    if self
        .state
        .drains
        .get(&node)
        .is_some_and(|record| !record.owned_by_os_rollout())
    {
        continue;
    }
    self.state.drains.insert(node, DrainRecord {
        set_by: os_rollout_setter(&rollout_id),
        owner: DrainOwner::OsRollout { rollout_id: rollout_id.clone() },
        started_at_unix_secs: since_ms / 1000,
        timeout_secs: DRAIN_TIMEOUT.as_secs(),
        force: false,
        forced_stops: Vec::new(),
    });
}
```

`retain` keeps the map entries its closure says yes to, Rust's in-place
filter; Python would build a new dict. Whose drain it is lives in its own
field, `owner`, an enum with `Operator` and `OsRollout { rollout_id }`. The
first version asked whether `set_by` started with `"OS rollout "`, and the
review pointed out that `set_by` is an operator's principal, which for an
OIDC login is whatever the identity provider says. A person whose id
happened to start that way would have had their drain ended by the rollout.
A field the operator can't write can't be spoofed by a name. The record's start time is the node's
`since`, which the leader wrote into the rollout, because the state machine
mustn't read a clock: every replica applies the same entry, maybe minutes
apart after a restart, and must end up with the same state. The record
keeps that start when the node moves on to updating: rewriting it would
read, in the timeline, as a second drain of the same node. A resumed run
has a new id, and its drain starts afresh. A drain an
operator started on the node is theirs. The rollout waits on it but never
rewrites it, and it outlives the rollout. The other way round, `relish
uncordon` on a node the rollout is about to reboot ends the operator's own
drain but not the rollout's; `relish os abort` is how you end that.

The review found the gap in that first version. `sync_os_rollout_drains` ran
only in the rollout's own entries, and a node that's draining makes the
rollout's step change nothing, so nothing is written for up to half an
hour. An operator who drained such a node and then ran `relish uncordon`
removed the only drain record it had, and for that half hour its replicas
moved the old way, no surge and no floor, which is the dip this chapter is
about. So `DrainStart`, the operator's `Uncordon` (which ends a drain since
the one-entry uncordon above) and `DecommissionNode` now end by calling the
same sync. A rule that holds "after every entry that changes the rollout"
has to hold after every entry that changes what the rule reads, too.

Removing and re-adding had a cost of its own, which the next review found.
The record that came back was timed from the node's current phase, so
uncordoning a node mid-update gave its drain a new start: a second
"started" in the timeline, and a fresh 30 minutes on the record. So the
uncordon now leaves alone a drain the running rollout owns on a node it
holds. Only an operator's drain there is removed, and the rollout's own
takes its place in the same entry.

The leader then reads each held node's drain with `drain::status`, the same
function `relish drain status` calls, with what the node runs: its fresh
report from the leader's aggregated state, and the task-array leader's live
count of the job chunks it still runs (#3098). The count matters: a chunk
taken back from a drained node goes back to the queue at once, but its
process on the node takes its stop grace to end, and rebooting then would
cut it short. A rollout that passed 0 would do exactly that; one that
passed "don't know" would see every node awaiting its report and stall. So
`run_rollout` holds the same `TaskArrayService` the API does, asks it for
each held node's chunks by run, and builds what the node runs with the same
`drain::node_activity` function as `relish drain status`, so the two can't
disagree. When the drain waits on an answer, the pause names which one is
missing, the node's report or its answer to the task-array sync, since they
fail for different reasons and an operator should look in the right place. `left_on` turns the status into a list of what's left:
replicas still moving, replicas the node still reports stopping, job chunks
it holds or is still running, and a missing report. Empty means the node may reboot. Blocked work
isn't on the list. A volume app keeps its data on the node, and it rides
through the reboot as it did before drains existed; until cold moves (#657)
land, that's every volume app.

One cluster gets no list at all: a cluster with one live node. Its drain can
never finish, because there's nowhere to put a replacement, so waiting on it
would only stall every weekly update for half an hour and then pause. The
leader counts live gossip members each tick, itself included, rather than
the rollout's list of nodes: a node that joins after a one-node rollout
starts is somewhere to move to.

What if the list never empties? Five minutes and reboot anyway was the old
answer, and it's the one the plan's question 15 rejected: the rollout should
stay bounded and the operator should see which app is slow. So after 30
minutes the rollout pauses, and the node gets a new phase:

```rust
pub enum OsNodePhase {
    Pending,
    Draining,
    DrainStalled { reason: String },
    Updating,
    Done,
    Skipped,
    Failed { reason: String },
}
```

Why a new variant rather than `Failed`? Because the two pauses want
opposite things for the node. A failed node is on the old version, healthy,
and should take work again while the operator looks. A stalled one is due a
reboot, and putting work back onto it would only mean moving it off again.
So `is_node_cordoned` holds a `DrainStalled` node while the rollout is
paused, and only that one, and `resume` gives its drain a fresh timeout
instead of starting the node over. Every `match` on `OsNodePhase` had to
learn the variant, and the compiler found each one: `relish os status`
prints `drain stalled, still cordoned (relish drain status node-2)`.

The last piece is where the moved replicas land. The move plan asked the
rollout to prefer nodes already on the new image, so most workloads move
once, old to new, and only the first node's move between two old ones.
`plan_pass` gives the scheduler's cache the nodes a running rollout has
finished (`set_preferred_targets`), and the score gains a part for them,
`updated`, at weight 10 beside fit's 50. The first version sorted them first
right after the replica count, above the whole score, and the review asked
what that does over a long rollout: every placement, a new deploy as well
as a move, piles onto the first node to finish until it's full, then the
second, so the cluster gets lopsided just while its nodes go down one by
one. As a weight, it decides between nodes of about the same room and loses
to a much emptier one. Outside a rollout every node scores 0 there, so
nothing changes. Spread still comes first: a replica never doubles up on an
updated node while an old one has none of the app.

The last resort is the operator's. A drain that keeps stalling, an app
with nowhere to go, would otherwise pause the rollout every 30 minutes for
ever. `relish os resume --skip-drain node-2` sets `skip_drain` on that node's
record, and the rollout reboots it without waiting, which is what every
rollout did before drains. `resume` refuses a node whose drain hasn't
stalled, so it can't be used to skip a drain pre-emptively, and the audit
record names the node.

The flag is for one drain. At first nothing cleared it, and a review found
what that cost (#3197): skip a node's drain, have its update fail, retry it
with a plain `relish os resume`, and the node went Failed, Pending, Draining
with `skip_drain` still set, so it rebooted again with whatever ran on it.
The operator had asked to skip one drain, not every later one. Now `enter`,
the one function that moves a node between phases, clears the flag whenever
the new phase isn't `Draining`:

```rust
fn enter(node: &mut OsNodeRecord, phase: OsNodePhase, now: u64) {
    if phase != OsNodePhase::Draining {
        node.skip_drain = false;
    }
    node.phase = phase;
    node.since = now;
    node.retrying_since = None;
}
```

`resume` sets the flag and then enters `Draining`, which keeps it; the
directive that follows enters `Updating`, which drops it. Putting the rule
in `enter` means no path out of `Draining` can forget it.

None of this covers a volume app yet. It's blocked, the rollout doesn't wait
for it, and it goes down with its node for the reboot, as before. That
changes with cold moves (#657). Nor does it cover a replica whose host port
collided with another app's on its node: the pass leaves that one out of the
drain's surge, as #3090 did, so it moves the old way, stop then start.

The rollout's loop is generic now, `run_rollout<C: OsControl>`, where it
used to take the HTTP implementation by name. A generic function in Rust is
compiled once per type it's used with (monomorphisation), so production pays
nothing for it, and the cluster test can pass a fake fleet whose nodes
"stage" the moment they're told to and come back on the target at once. It
runs the real leader loop on three real nodes and checks that every node is
drained under the rollout's own name, that `web` never has fewer than its two
replicas, that no node is told to update while it still holds one, and that
the nodes go one at a time with the leader last, uncordoned at the end.
It then reads the timeline the way `relish agent timeline` does, and checks
that every `drain` event carries `owner: os_rollout` and the rollout's id,
names the rollout, and never says `relish uncordon`.

The drain's readers were the last to learn all this. The timeline, `relish
wtf` and `relish drain status` were written when every drain was an
operator's, and until a review caught it they gave a rollout's drain an
operator's advice. "Whose drain it is" and "What `wtf` says about it" above have the
fix, and the fix to the fix. There are two lessons, both old. Adding a
variant to an enum makes the compiler find every `match`, but these readers
never matched on the owner. They didn't look at it, and no compiler finds
code that ignores a field. And when a decision is recorded somewhere, read
the record. Working it out again from what it was based on gives you the
decision someone would make now, not the one that was made.

### What the rollout remembers

The first run on real hardware, three Wyse 3040s on Christmas Eve, rolled a
new OS across the lab without a hitch. Then we asked `relish timeline` what
had happened, and it had almost nothing to say: the audit entries, and the
leader's last three lines about a drain and a cordon (#3212). Where did the
rest go?

Into the reboots. A drain's lines are events, and an event lives in the
events ring of the node that recorded it, in memory. The leader records
every drain's lines, and the rollout reboots every node, the leader last.
So the leader that wrote the story is the last node to lose it, just before
anybody reads it. The new leader starts with an empty ring and says nothing
about what it didn't see, as the drain observer promises. Correct, and
useless.

There were two ways out. One was to write the ring to disk before a planned
reboot and read it back on the way up. That saves everything on that node,
but only on a clean shutdown: a node that hangs on its way down, or loses
power, still forgets. The other was to keep the rollout's own story where
the rollout already lives, in its record in Raft, which no single reboot can
touch. We took the second. The record already said where each node was; now
it also says how it got there:

```rust
pub struct OsRolloutStep {
    pub at: u64,
    pub rollout_id: String,
    pub node: Option<String>,
    pub change: OsRolloutChange,
    pub message: String,
}
```

`OsRolloutChange` names the step: `started`, `draining`, `updating`,
`rebooting`, `back`, `paused`, `resumed`, `completed` or `aborted`.
`step()` compares the node's phase before and after its transition and
appends what changed, with the leader's clock, which it already passed in
for the timeouts. So a step goes into Raft in the same entry that makes the
change, and there's no window in which the change is committed and its line
isn't. A tick that changes nothing appends nothing, so a node that drains
for twenty minutes doesn't write twenty minutes of "still draining" to the
log.

`rebooting` was the one step with no phase of its own. The leader learns a
node is rebooting by polling it, and every poll during a reboot says the
same thing: the node reports `rebooting`, or doesn't answer at all.
Appending on every poll would add a step every five seconds. So before
appending one, the leader looks back through the record for a `rebooting` step about the same
node since it entered `updating`. The record is its own memory, and a new
leader that takes over mid-reboot reads the same record, so it doesn't say
it twice either.

`relish timeline` reads the steps from `GET /v1/os/rollout`, which any node
answers from its replica, as a fourth source beside the rings, the audit
log and the deploy history. They're about nodes, not apps, so `--app`
leaves them out. Raft isn't a log store, though. The record is part of
`DesiredState`, which every snapshot carries, and the council keeps the
last 20 rollouts. So each record keeps its newest 512 steps, about four a
node, and the timeline says so when a window reaches past what a record
still holds.

The drain's finer lines (which replicas moved, which cordon mark came and
went) are still events in the leader's ring, and the leader's own reboot
still takes them. That's the price of the simpler fix. The rollout's
spine, each node's drain, update, reboot and return, is what an operator
reads first, and that now outlasts the machines it rebooted. The cluster
test kills the leader the moment it tells itself to update, and reads the
timeline from the survivor that finishes the job: every node's `draining`,
`updating` and `back`, in order, with no drain line from the dead leader's
ring left beside them.

## A promise with a version number

`relish test --profile full-runc` runs whatever the catalogue holds, and
that's the right shape for acceptance: a new case just joins. A conformance
claim needs the opposite shape. "This cluster moves workloads safely" means
something only if two reports that both say it ran the same cases. So
`--profile move` judges its run against a manifest, a list of required case
names with a version, `move/1`, in `src/testkit/conformance.rs`:

```rust
pub const MOVE: Manifest = Manifest {
    name: "move",
    version: 1,
    required: &[
        "move_cold_volume_keeps_every_acknowledged_write",
        "move_cold_runs_at_most_one_generation",
        "move_cold_refuses_a_cordoned_target",
        "move_cold_postgres_keeps_every_commit_across_a_to_b_to_a",
    ],
};
```

`&'static [&'static str]` reads as "a borrowed slice of borrowed strings,
both living for the whole program": the list is baked into the binary, so a
`const` can hold it without allocating. `judge` walks it and sorts each name
into missing (no result), not passed (skipped, failed, unknown, or a pass
with only inferred evidence) or fine, and a run narrowed with `--filter` is
`Partial` whatever its cases did. The cases themselves come with cold moves
(#657). Until then a move run names all four as missing, which is the honest
answer, and a test pins that none of them exists yet so whoever adds the
first one has to look at the manifest again.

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
exclusion on top, and its reason moves work because the withdrawal does. The
mark lasts until the leader's reaper releases the fault's slot, about a second
after the fault ends.

**A paused upgrade still holds its node.** A run paused on one node's failure
may have directed another that is still swapping its binary, so that node
stays cordoned while the run is paused. `relish upgrade abort` refuses while
any node is still swapping, so an aborted run never holds one, and
`UpgradeClear` drops the run's marks when the orchestrator archives it.

**Retirement isn't a cordon.** A retired node is gone for good: its identity is
in the certificate revocation list, and it will never take work again.
Decommissioning a node clears every mark it holds, since none says anything
more, and `Cordon` refuses a retired node. The upgrade and the OS rollout skip
a retired node when they write their marks, so a run that still lists it
doesn't put one back on its next step.

**A surge budget for drains.** The drain shares `max_unavailable` with
deploys ("One ledger, two spenders" above), and not `max_surge`. It surges
every leaving replica at once, not `max_surge` at a time, and a rollout's
surge and a drain's can add up to more instances than `max_surge` allows.
A node rarely holds more than one or two of an app's replicas, and the
scheduler checks the spare room like any placement. Each step records its
`surge`, so counting it later is a change to the planners, not to the
format.

**The drain's floor and the rollout's budget still read different tables.**
The drain keeps `DeployConfig::from_spec`, for the host-app reason above; the
rollout uses `for_app`. For a host app with a port the rollout may therefore
spend 1 where the drain may spend 0. They still share the ledger: the
rollout's step lifts the drain's floor back to the full count.

**A budget for an app with nothing serving.** An app whose first version
never ran healthy everywhere has no released spec to hold nodes on. Since
#2951, `rollout_gate` gates its next spec anyway while some node serves
another version, so the drain and that rollout share the budget like any
other. When nothing serves (a first deploy, or a fix over replicas that
never became healthy), the spec still reaches every node at once: there's
nothing serving to protect, drain or none.

**Ending a drain but keeping the cordon.** `relish uncordon` does both or
neither, in one entry. See "Ending a drain in one entry" above.

**A count of what moved, and a warning for a cordon left on.** `wtf` says
what a drain still waits for, not how many replicas it has moved: the drain
record doesn't keep that number, and once a replica has moved there's nothing
on the node to count. Adding it means a field in `DrainRecord`, which is a
state format change for one number. And a cordon someone forgot is only a
note, however old it is. `wtf` has no other finding that turns on by age
alone except the 90-day admin token, and we couldn't pick an hour count for a
cordon that wouldn't be wrong for somebody's maintenance window.

**A move policy.** Whether an app moves, waits or blocks will come from its
`[app.x.move]` table (#659). Until then `classify` decides from the app's
volumes alone, and a `TODO(#659)` marks the spot.

**Stopping a job chunk.** `--force` doesn't kill a single-attempt run's chunk.
The plan dropped moving a running job task on 19 November, and a drain waits
for held chunks up to their own deadlines and names what it waited for. A
requeued chunk is the opposite case: its run said it may run again, so the
node stops it and another node starts it from the top. We don't wait for it
to finish where it is. That would be kinder to a long task, but a drain of a
node running a million-task array would then wait on every chunk it held.

**Format.** `DesiredState::cordons` has no `#[serde(default)]`. A snapshot that
somehow lost the field would otherwise load as "nothing is cordoned" and put
work straight back on every cordoned node. Failing to load is the safer
outcome. An older node can't read the new entries or the snapshot, which is
what 0.4.1's compatibility bump (`src/compatibility.rs`) already says, and so for `DesiredState::drains`
and `DrainStart`. That
includes a cluster staged from an earlier 0.4.1 train nightly, whose snapshot
has no `cordons` field, or marks without a time: it won't load, and you start
it fresh. Before 1.0 that's the policy, not an accident.

## Tests

The record's own tests in `src/cluster/cordon.rs` cover setting, clearing, who
set it and `sync_reason`. Two proptests check the property the whole design
rests on: for any set of reasons, clearing any one leaves the node cordoned
while another remains, and clearing them in any order uncordons the node only
with the last.

The state machine's tests (`src/council/state_machine.rs`, the section "the
cordon record (#2106)") drive the real Raft requests: an operator cordon
records its setter and the entry's time; a second operator's cordon replaces
the first and anyone's uncordon clears it; a bad node name, a setter with a
control character and a zero time are refused, and a full record refuses a
new node; a direct write can't set or clear a subsystem's reason; the upgrade
and the OS rollout write their marks per entry and hand them over when a run
is superseded; a paused upgrade holds its swapping node and an aborted one
holds none; decommissioning clears every mark and no run puts one back; a
node-drain fault cordons its target until it's released and a kill doesn't;
and the record survives a snapshot.

The cluster tests in `tests/cluster_failover.rs` run against three real
nodes: an operator cordon written through the leader survives a leader change,
and nothing new is placed on the node by either leader; and a node with two
reasons stays cordoned when one is cleared.

The drain's tests start in `src/cluster/drain.rs`. Two proptests pin the rule
the whole feature rests on: whatever is serving, whatever the budget and
however few replacements found room, the stops a pass makes never leave an
app below its budget (or, if it was already below, never lower), and a
replica serving nothing is never held back. The scheduling-pass tests in
`src/cluster/orchestrate.rs` drive real passes: the replacement starts
before the replica stops; the drain waits while another replica of the app
is down; a replica with nowhere to go stays; a volume app blocks, is
stopped in place when forced, and goes home when the drain ends; a leaving
replica whose node hasn't reported to this leader is kept until its
replacement serves; a drained node that dies loses its work like any dead
node; a one-replica host app with a port keeps its replica until the
replacement serves; and uncordoning mid-surge keeps the serving replicas.
The shared budget has its own. `deploy_types.rs` tests the ledger: a
replica step applies with no rollout in flight, a stale generation or a
second step for the same ordinal is refused, a superseding rollout keeps the
steps, a move's steps count in the sum, and an ended drain takes its steps
and leaves a move's. `drain.rs` tests the planner (a step once the
replacement serves, what an early stop costs, the release rule, the drain
ending) and adds a proptest beside the first: with a rollout's steps and a
move's in flight and any subset of replicas holding a step, the pass never
goes below the floor and never stops a replica with no step. The state
machine's tests check that a drain's step must name a committed replica on a
draining node, and that uncordoning the node, decommissioning it and
`AppDelete` clean up. In
`orchestrate.rs`, a pass with the replacement serving but no step committed
stops nothing; a rollout step that spends the budget holds the drain back;
a draining node's replica rolls in place unless it's really moving, and a
rollout that waits for a drain says so;
and `the_leaders_tick_commits_a_drains_step_and_releases_it_after_the_pass`
runs the leader's real planner over node reports.

The proptest that earns its keep is
`a_drain_and_a_rollout_spend_one_budget` in `rollout.rs`. It runs a model
cluster of up to six nodes through forty rounds of rollouts (superseded now
and then), drains and uncordons, replicas starting, rolling, failing and
healing, and scheduling passes that are sometimes skipped. Every round the
council must apply the leader's one advance, and the steps in flight stay
within `max_unavailable` (save one rollout step alone on a node already
down, Chapter 7's exception). When nothing fails, the app never has fewer
serving replicas than its count less `max_unavailable`. Then things calm
down: every draining node with somewhere to send its replica must end up
empty, the rollout must close on the newest version with the drains still
on (a replica stuck on a draining node rolls where it is), and once the
drains end no step may be left.

`a_scale_down_keeps_serving_replicas_before_lower_ordinals` pins the general
rule with no drain in sight: three replicas, the lowest unhealthy, scaled to
two, and the two that serve survive; scaled back up, the new replica takes
ordinal 0 again.
`a_forced_stop_still_placed_is_stopping_not_blocked_and_not_drained` walks a
forced stop through its four states, and checks the JSON that `relish drain
--force --no-wait -o json` prints for the first; an API test asks the real
route. `drain.rs` also checks that a node isn't drained while its own report still
lists a moved replica, while it still counts a live chunk, or while there's
no fresh report, and the CLI tests that `relish drain` keeps following then.
The node's tests in `src/bun/task_array_node.rs` hold tasks at a gate so only
a cancel ends them: a chunk taken back is stopped and counted until it has, so
is a chunk of a run the leader no longer lists, and a finished chunk waiting
to be retired isn't;
`live_chunks_are_counted_by_run_and_a_run_with_none_is_not_listed` runs two
runs and takes chunks back from each. `a_nodes_live_chunk_count_is_unknown_until_it_answers_what_it_was_last_told`
and `a_call_that_tells_a_node_it_holds_nothing_leaves_its_answer_standing` pin the
leader's rule from both sides, `a_call_that_names_a_chunk_makes_the_count_unknown_though_the_last_named_it_too`
walks the review's scenario, two more cover the term and the late answer, `a_drained_node_stays_drained_while_the_leader_keeps_calling_it`
runs sync rounds over a drained node's status, the cluster test reads a
drained node's status as fast as the API answers for three seconds and
fails on anything but `drained`, and a snapshot pins what `relish drain status` prints
for three runs. The state
machine's tests write `DrainStart` and `Uncordon` and check the mark moves
with them (a drain started again keeps its mark and one started after an
uncordon gets a new one, one `Uncordon` clears the operator's mark and the drain together,
ends a drain that had no operator mark, and leaves an upgrade's mark and
another node's drain alone), the refusals, the forced stops and the snapshot. The API tests
check an admin can cordon, drain and uncordon and a deployer can't; the
task-array leader's test checks a drained node gives back a bulk array's
chunks.

`wtf`'s tests are in `src/relish/wtf/diagnose.rs`, in the section "the
`cordons` check (#656)". They build the evidence by hand, since `diagnose` is
a pure function of it: a node cordoned for four reasons is one note naming
all four and who set each; a drain moving work and a drained node are notes;
a drain with blocked workloads, and one that timed out, are warnings whose
details and next step are compared whole, so a change of wording shows up as
a failing test; and a forced drain is named as the cause of the apps it
stopped, and only those, and only when it covers the whole shortfall, with
`no-backends` still critical. Two of the
fixtures are the exit test's own scenarios, and `src/relish/wtf_cmd.rs`
snapshots what `relish wtf` and `relish wtf --short` print for each. The
collector's tests in `src/relish/wtf/collect.rs` cover the plumbing: a 404
from the leader means "not draining", a drain that can't be read degrades the
evidence and leaves that node out, the reads go eight at a time, and a draining node that has
stopped reporting still shows as cordoned by its drain.

`draining_one_node_of_three_moves_its_replica_and_uncordoning_takes_work_again`
in `tests/cluster_failover.rs` does the whole thing on three real nodes: a
three-replica app, one node drained, the committed placements sampled every
200 ms and never fewer than three, a surge seen, the node drained and still
cordoned (a new daemon set skips it), and then uncordoned (the daemon set
reaches it). It reads the status as the leader's API does, from the drained
node's report too.

`a_forced_drain_stops_the_replica_no_other_node_can_take_and_moves_the_rest`
is #3227 on three real nodes, each with its own `rack` label. One app is
pinned to the drained node's rack, the other runs anywhere. The test forces
the drain twice, because that's what an operator has to do: after the first
it waits for the pinned replica to be listed as `waiting`, checking on every
sample that nothing was stopped; after the second it checks that the one
forced stop is the pinned replica's, with `no_node` and the scheduler's
reason, that the other app never has fewer than three placements, and that
the pinned app isn't recorded as unschedulable. Then it uncordons the node
and waits for the pinned replica to run there again. The unit tests beside
`forced_stops`, in the state machine and in the scheduler's pass pin the
same story without the cluster, with "no room" as the reason.

`a_leader_killed_mid_drain_keeps_the_drained_replica_until_a_replacement_serves`
is the review's case on three real nodes. A two-replica app with no budget to
spare has a `tcp` health check on a port the test opens, then closes: the
running replicas have passed once and keep serving through a long run of
failures, while a replacement never passes. The test drains a node, kills the
leader, and watches for twenty seconds that the new leader never drops the
drained replica. Then it opens the port again, and the drain finishes under
the new leader. The bug it guards against was a race (the new leader had to
plan before the drained node's first report reached it), so it can pass
against the old code; the scheduling-pass test is the one that fails every
time.

`a_drain_and_a_rolling_deploy_spend_one_availability_budget` runs the shared
budget on four real nodes. The leader is cordoned, so it holds no replica. A
two-replica app with `max_surge = 0` and `max_unavailable = 1` runs on two
followers, and the test closes its health-check port so that whatever stops
stays down. It drains one follower, waits for the surge, and applies a new
version, so the rollout and the drain reach for the one replica in the same
ticks. Every 100 ms it asks each node's own agent what runs, and asks the
council what the steps spend: at least one instance always runs, and the
steps never spend more than 1. Then the port opens, and the drain must
finish, the rollout must complete on the new version, and no step may be
left. `a_leader_killed_mid_drain_and_rollout_does_not_spend_the_budget_twice`
is the same run with the leader killed once a step is in flight. Like the
test above, it's a race on the old code, so it can pass there; the proptest
and the scheduling-pass tests are the ones that fail every time.

## Moving a replica

Every appliance node reboots once a week, and a PostgreSQL with a managed
volume goes down with its node, because its data lives on that node's disk
and the scheduler pins it there ([chapter 2](02-finding-friends.md)). So
beside the cordon, 0.4.1 teaches the cluster to **move** a replica: stop it on one node,
carry its data to another, and start it there. It sounds like a copy and a
restart. It isn't, and the rest of this chapter is about why. The hard part isn't
carrying the bytes. It's making sure that, whatever goes wrong halfway, the
cluster never ends up with two copies of the database running at once, each
taking writes, or with none of them knowing which copy is the real one.

We built moves in steps, and this part of the chapter grows with them. The
first step carries no data at all: it moves
replicas that have no volumes, and builds the machinery every later step
leans on. It's also the step that could have killed the feature. The plan
called it a go or no-go: if we couldn't show that at most one copy ever runs,
0.4.1 would ship drain alone.

### Two copies is the failure

Let's start with the failure we're designing against. Here's a naïve move:

1. Tell the source to stop the database.
2. Wait a bit.
3. Tell the target to start it.

What happens if the source is slow to stop? Or the "stop" message is lost?
Or the source's Bun crashes, restarts, finds the database in its list of
things to run, and starts it again? Every one of those ends with two
databases, and the research behind this feature
([section 5.6](../plans/2026-09-28-research-container-migration.md#56-activation-fencing-and-recovery))
has a nastier version still: the source's copy is at write 100, the target
takes write 101 and then drops off the network. If we "fail back" to the
source, write 101 is gone, and the client was told it was safe.

The rule that falls out of that is simple to say. **Once the target may have
run, nothing may ever bring the source's older copy back.** Not a timeout,
not an error, not an operator pressing cancel. We call the moment the target
may first run *activation*, and we treat it as a one-way door.

### A move is a record in the council

Everything durable in Reliaburger lives in the council, the Raft log every
node agrees on ([chapter 2](02-finding-friends.md)). A move is no
different. `src/moves/types.rs` holds a `MoveRecord`, and its life is an
`enum`:

```rust
pub enum MovePhase {
    Requested,
    Prepared,
    SourceFenced,
    StateReady,
    ActivationAuthorised,
    Active,
    SourceIndependent,
    Completed,
    Cancelled,
    RecoveryRequired,
}
```

If you're coming from Go, this is the bit to slow down on. A Rust `enum`
isn't a set of named integers. It's a closed type: a `MovePhase` is one of
those ten values and nothing else, and a `match` on it has to say what
happens for every one of them or the code doesn't compile. Here's how a phase
knows its successor:

```rust
pub fn next(self) -> Option<MovePhase> {
    use MovePhase::*;
    match self {
        Requested => Some(Prepared),
        Prepared => Some(SourceFenced),
        // ...
        SourceIndependent => Some(Completed),
        Completed | Cancelled | RecoveryRequired => None,
    }
}
```

`use MovePhase::*;` inside the function brings the variants into scope, so we
can write `Requested` rather than `MovePhase::Requested`. The return type is
`Option<MovePhase>`: Rust has no null, so "there may be no next phase" is
spelled out in the type, and the caller can't forget to handle it. Add an
eleventh phase next year and every `match` like this one stops compiling until
someone decides what it means there. For a state machine whose whole point is
that no transition happens by accident, that's exactly what we want.

### Changes that can't go backwards

Every change to a move is a Raft entry, `RaftRequest::Move`, carrying a
`MoveChange`. The interesting one is `Advance`:

```rust
MoveChange::Advance { id, epoch, to, at_unix_ms }
```

It names the move, the epoch the leader saw it at (more on epochs in a
moment) and the phase it wants. `Moves::apply` takes it only from the phase
just before `to`. A repeat of a change already applied returns
`Applied::Unchanged`, and anything else is refused with a reason. That one
rule is what makes duplicated and late messages harmless. A leader that
crashed after proposing "go to `SourceFenced`" and a new leader proposing the
same thing produce one transition, not two; a report that arrives a minute
late asks for a phase the move has already left, and is refused.

The refusals are a `thiserror` enum, as everywhere else in the code base, and
the council turns each into the text an operator sees:

```rust
#[error("move {id} is {phase}; it can't go to {to}")]
NotNext { id: MoveId, phase: MovePhase, to: MovePhase },
```

One thing bit us writing these. We first called a field of `NotOnSource`
`source`, and the compiler produced a page of trait errors about `String` not
being an error. `thiserror` treats a field named `source` as the error's
*cause*, the thing `std::error::Error::source()` returns, so it wanted that
field to be an error too. Renaming it to `named` fixed it. If a `thiserror`
derive ever complains about a field that's plainly just text, check its name.

### Epochs and fences

The council can decide who owns the replica. It can't stop a process on a
node it can't reach. So the decision needs a second half that lives on the
nodes, and survives them crashing.

The council half is an **ownership epoch** per replica, a number in
`Moves::epochs`. A replica that never moved is at 0. Activation commits, in
the same Raft entry, two things: the replica's placement moves to the target,
and its epoch goes up by one. Every node is told the epoch of each replica it
runs.

The node half is a **fence**, `src/moves/fence.rs`: a small file,
`move-fence.json`, holding for each replica the node gave up the highest
epoch it gave it up at. The rule a node lives by is one line:

```rust
pub fn allows(&self, replica: &Replica, epoch: u64) -> bool {
    self.retired_at(replica).is_none_or(|retired| epoch > retired)
}
```

`retired_at` returns an `Option<u64>`: `None` if the node never gave the
replica up. `is_none_or` is true for `None`, and for `Some(retired)` it runs
the closure, the `|retired| epoch > retired` part, which is Rust's lambda
syntax. So: a node with no fence for this replica may run it; a node that
gave it up at epoch 3 may run it only at epoch 4 or above.

The order a source does things in is the whole trick:

1. Write the fence at the move's epoch, and sync it to disk.
2. Stop the replica.
3. Tell the leader.

Now walk the failures through it. Bun crashes after step 1: the container
keeps running (a Bun crash doesn't take its workloads down), but when Bun
comes back it reads its fence, sees it's running a replica at an epoch the
fence covers, and stops it. An assignment from before the move arrives late
and says "run this at epoch 3": the fence says no. And the leader, which only
authorises activation on the report in step 3, can't authorise it before the
source has stopped. The fence write is the same synced-temporary-file and
rename dance as the placement checkpoint
([`applied-placements.json`](02-finding-friends.md)), and a fence file that
can't be read refuses rather than reading as empty: an empty fence would let
the node start what it gave up.

A cancel before activation bumps the epoch too, but hands it to the source.
That looks odd until you remember the report in step 3 can be lost. The
source may have fenced the replica and stopped it, and the leader never heard.
Giving it the next epoch lets it start the replica again. A source whose
replica never stopped (the cancel beat the fence) is handed the new epoch for
the execution it's already running, and simply adopts it.

### Deciding things purely

Both decisions, the leader's and the node's, are pure functions. The leader's
is `moves::plan::next(record, context)`: given the record and the reports it
has heard, it returns the next `MoveChange`, if any. The node's is
`moves::node::decide`, which returns a list of `NodeAction`s (fence, stop,
adopt, start, report) for the node to carry out in order, stopping at the
first that fails.

Neither keeps anything a crash would lose. The leader's reports live in
memory, but nodes send every report again on each pass while it holds, so a
new leader learns them within a pass. That's the pattern the failover
address used in 0.4.0 too, and it's what makes a property test of the whole
thing possible.

### Proving it, as far as tests prove things

Spike S12 was the go or no-go, and it's a property test,
`src/moves/model_tests.rs`. It builds a small simulated cluster, three nodes
and one replica, and runs the *real* pieces over it: the record's `apply`,
the leader's `plan::next`, each node's `decide` and its fence. Around them it
throws everything the research listed:

- operators asking for moves to any node and cancelling them;
- a new spec of the app, which must cancel a move before activation;
- leaders crashing, forgetting every report they held, and slow elections;
- nodes cut off from the council, healing later;
- assignments and reports delayed, duplicated, reordered and lost;
- Buns crashing just before and just after the fence write, while their
  containers keep running;
- starts that fail, sometimes after the process has already begun to run;
- the clock jumping past every deadline.

After every single event it checks three things: at most one node runs the
replica; no node starts it at an epoch that someone else has owned since (no
stale replay); and activation commits only once the source's fence is on disk
and the replica has stopped. Then the faults stop, and every move has to
*end*, as completed, cancelled or recovery-required. That last outcome is
allowed on purpose. "Every move succeeds by a deadline" isn't an invariant a
partition-tolerant system can promise, and pretending it is would push the
code towards the very timeout-driven fallbacks that lose data.

The randomness comes from proptest, which hands the test a seed, and a tiny
xorshift generator the test owns. If a run fails, proptest shrinks the seed
and the number of steps and prints the smallest failing case, and since the
generator is deterministic the same seed replays the same disaster every
time.

Xorshift has one trap: a state of zero stays zero forever. The first version
dodged it with `seed | 1`, which sets the lowest bit, and so seeds 2k and
2k + 1 became the same seed. Half of every property run was a repeat, and
nothing failed to say so (#3250). Spike F1's lease model hit the same bug
first. Both now spread the seed with splitmix64, a few add, shift and
multiply rounds that send different seeds to different states (the one seed
that lands on zero is bumped to one), and a plain test checks that
neighbouring seeds draw different faults.

How do we know the test isn't passing because it can't fail? Two ways. A
plain test runs a quiet cluster and checks that a move completes, and another
checks that across 200 seeds the model reaches all three outcomes. And while
writing it we broke the code on purpose. A leader that advanced to
`SourceFenced` without waiting for the source's report failed within a few
steps ("activation of m1 committed before the source fenced epoch 0"), and so
did a fence that allowed every epoch. A model that can't catch a broken
fence isn't evidence of anything.

S12 said yes. That's the go.

### Keeping the scheduler out of the way

A move holds its replica: from the moment it's requested until it ends, the
replica's placement belongs to the move. Two guards make that stick. The
leader's placement pass keeps a held replica where it is, whatever its node's
state (`orchestrate.rs`, next to the rule that keeps a replica on a node that's
merely slow to report). And the state machine refuses a pass that tries to put
it anywhere else, in case a leader planned from an older view. A pass may
still *drop* a held replica, which is what a stop or a scale-in does, and
activation is then refused, because there's nothing left on the source to
hand on. Since the guard runs inside every placement pass, we made it look
only at the app's held replicas (`Moves::held_of`), not at every placement in
the pass, which can hold over a hundred thousand.

`held_of` is a nice small example of a Rust signature that reads worse than
it is:

```rust
pub fn held_of<'a>(&'a self, app: &'a AppId) -> impl Iterator<Item = &'a Replica> + 'a
```

It returns an iterator, lazily filtering the move records, rather than
building a `Vec`. `impl Iterator<Item = &'a Replica>` says "some iterator
type yielding references to replicas; you don't need to know which". The
`'a` is a lifetime: it ties the references the iterator hands out, and the
iterator itself, to `self` and `app`, so the compiler can check the iterator
never outlives the moves it borrows from. In Go you'd return a slice and pay
for the allocation; in Python you'd write a generator and trust nobody
mutates the list underneath it. Here the borrow checker enforces that
nobody does.

### Wiring it into a running node

The pure functions are the easy half. A real Bun doesn't run `decide`; it
runs a placement reconciler (chapter 2) that polls the leader for its
assignment and deploys whatever it's handed. So the move had to fit into
that loop rather than beside it.

Two fields joined the assignment the leader serves at
`/v1/placements/{node}`: `epochs`, the ownership epoch of each replica placed
on the node that a move has touched, and `moves`, the moves the node takes
part in, as source or target. Every poll then passes through one small type
before the reconciler touches it, `MoveGuard` in
`src/cluster/move_guard.rs`:

```rust
pub async fn admit(&mut self, assignments: &mut NodeAssignments) -> std::io::Result<()>
```

It writes the fences the moves ask for, and syncs them, and only then strips
from the assignment every replica the fence no longer allows. After that the
reconciler does what it always did. A replica missing from its app's ordinal
list is scaled in, and an app left with no ordinals on the node drops out of
the assignment and is retired, with the confirmed stop that path already had.
If the fence can't be written, `admit` returns the error and the reconciler
skips the whole poll: a node that couldn't fence must not act on a move.

Notice the `&mut NodeAssignments`. In Go you'd pass a pointer and hope nobody
else holds one; in Rust a `&mut` borrow is *exclusive*, so while `admit`
runs, the compiler guarantees nothing else can read the assignment half
edited. The `async` and the `.await` inside it are there because the fence
write is blocking file I/O, which runs on `tokio::task::spawn_blocking` so
the reconciler's runtime thread isn't stalled by a slow disk.

At the end of each pass the guard asks the runtime what it runs
(`AgentCommand::Status`) and turns that into reports with
`moves::node::reports`, the same function the model's `decide` calls. They
go to the leader's `POST /v1/moves/report`, which checks that every report
names the node whose certificate sent it, and keeps them in memory. The
leader's loop, `bun::moves::run_move_leader`, runs on every node and acts
only on the leader, once a second: for each move in flight it calls
`plan::next` and writes the change it returns.

One thing we changed in `decide` on the way. The first version stopped a
replica when the fence covered the *epoch it was started at*. A real node
doesn't know that epoch: the runtime knows an instance is running, not which
council decision started it. So the rule became the one the reconciler can
actually apply: a replica runs only if the council places it here at an
epoch the fence allows. The model checks that rule now, and its assignments
carry a revision so a node never steps back to an older one, which is what
the real poll's request-then-response order gives us almost always. The
exception is a deposed leader's late answer, which could make a node stop a
replica it rightly owns and start it again on the next poll: a hiccup, not a
second copy, since the other node's fence still holds. We re-ran the
property test against the new rule before wiring anything.

The operator's side is three commands, `relish move NAMESPACE/APP --to NODE`,
`relish move status [ID]` and `relish move cancel ID`, over `POST
/v1/moves`, `GET /v1/moves` and `POST /v1/moves/{id}/cancel`. The API's only
job is to work out which replica the operator means (the app's only one, or
the one `--replica` names); admission stays in the council.

### What the council refuses

A move is admitted in the state machine, against desired state, so every
node reaches the same verdict. It's refused, with a reason, when the app
doesn't exist, when the ordinal isn't on the named source, when source and
target are the same node, when the target is retired or cordoned, for daemon sets, for
apps that read a host path (their data stays on its node), for a replica
already moving or whose last move needs recovery, and when the app already
has as many replicas moving as its `max_unavailable` allows (at least one,
since a cold move always takes its replica down). Until volumes can travel,
apps with a managed volume are refused too, by name.

A move also stays out of a rollout's way. The cluster-wide rollout record
from [chapter 7](07-ship-it.md) says whether an app is rolling out
(`AppRollouts::active`), and `moves::rollout_in_flight` refuses a move while
it is. A rollout that starts after the move is the leader's to catch: it
cancels any move whose app gets a new spec before activation, because the
target would start a version the source never ran. And a cordoned target is
refused too: the cordon record from the start of this chapter is the one
bit every placement decision reads, and a move is a placement decision.

The design doc, [`docs/design/moves.md`](../design/moves.md), keeps the full
table of phases and who moves each one.

### What review found

An independent review of the first version found one hole in safety and two
in liveness, and every one of them lived in the gap between the model and
the real node.

The safety hole was a list. The real node decided whether its replica had
stopped by asking the runtime for its instances and counting the ones in a
*running* state: `pending`, `starting`, `ready` and so on. `stopping` wasn't
on the list. A stop takes as long as the app's grace period and its pre-stop
hook, and longer if the kill fails, and the reconciler's retirement can give
up waiting. So a source could report `Fenced` while its process was still
alive, the leader would activate three seconds later, and two copies would
run. The model never saw it, because its `Stop` took effect at once.

The fix turned the list inside out. `moves::node::may_still_run` says an
instance may still run unless the runtime says it has *stopped*: stopping
counts, a failed instance counts unless its exit is confirmed, a state word
this code has never heard of counts, and so does an instance whose id
doesn't name an ordinal. An allow-list of "what's alive" fails open the day
someone adds a state; a deny-list of "what's definitely dead" fails closed.
For a fence, closed is the only acceptable way to fail.

The model changed too. A stop now takes several ticks, the runtime lists the
replica as `stopping` meanwhile, and `decide` reports from the inventory as
it stands, not as it will be once this pass's stops land. With the old rule
put back, the model fails within a few hundred steps
("activation of m3 committed while the source still runs").

The liveness holes were about nodes that die. After activation the move held
its replica on the target until it saw the replica healthy, with no deadline,
and a move marked `recovery-required` held it there for good, with no command
to let it go. A target that died after activation pinned its replica to a
dead node, where ordinary failover would have moved it in seconds. Moving
made a node failure worse than not moving.

So a move now has a way to end without completing: `Released`. The leader
releases a move whose target is down or retired, and `relish move resolve`
releases one an operator has looked at. Either way the move stops holding the
replica, and the scheduler places it as it would any other. Every phase after
activation has a deadline that ends in `recovery-required` rather than
waiting forever. Before activation, the leader now cancels as soon as it can
tell the move can't finish: a target that's down, cordoned or retired, or a
source that died before it fenced. And the state machine refuses to activate
onto a retired or cordoned target, because writing a placement onto a
retired node would have made the scheduler's next all-or-nothing pass for
that app fail, again and again.

The model now kills nodes with their containers, brings some of them back
later and some never, and lets ordinary scheduling re-place a replica that no
move holds. Its last check became a liveness check: once the faults stop, the
replica must end up running on exactly one live node. With the release taken
out, it fails ("placed on n0 (dead: true) but running on []").

A second round of review asked what "at most one" now rests on, and the
honest answer is the same thing ordinary failover rests on: gossip only
calling a node dead when it is. A released replica goes back to the
scheduler at the epoch it has, and the old target, which never gave it up,
has no fence to stop it. So the leader is slow to believe in death: a Suspect
node counts as up, and a Dead verdict has to hold for thirty seconds in the
leader's own view before it cancels or releases anything, which rides out a
blip and a new leader whose picture of the members hasn't settled. And a
volume app never runs into the question: the scheduler keeps it on the node
that holds its data while that node is away, released move or not, and a
test pins that.

Two smaller fixes are worth a sentence each. The deadlines used to compare
the leader's clock with a timestamp another leader had written into the
record, so a new leader whose clock ran ahead could cancel a healthy move the
moment it took over. Now each leader times a phase from when it first saw it,
with an `Instant` it keeps in memory and forgets when it stops leading. And
the node's fence now records which council its epochs belong to, the root
CA and the recovery epoch, so a council recovered from an old backup, whose
epochs start again from zero, doesn't find every replica a node once gave up
stripped from it forever.

### Carrying the data

Step 2 is the bytes, and it reuses every idea from step 1: nothing counts
until it's durable, and every step can be repeated after a crash.

The source's copy is frozen the moment the replica stops, so the source can
describe it exactly: `moves::volume::build_manifest` walks the volume and
writes down every directory, file and symlink, with its mode, owner, size and
SHA-256, and which files are hard links of each other. The manifest names the
move and its epoch and carries a digest over all of it, so a target can't be
handed a manifest for another move, or one altered on the way.

The target treats that manifest as hostile until proven otherwise.
`VolumeManifest::validate` refuses, before a single byte is written, any path
that's absolute, has a `..` in it, goes through a symlink, or names a symlink
pointing outside the volume. Then `import` writes into a staging directory
next to the volume, never the volume itself, checks each file's digest as it
arrives (a file changed in place to the same size and the same mtime is
caught, which is why the issue says "never size-and-mtime alone"), syncs every
file and every directory, and only then writes a receipt. The receipt is the
whole point. A crash anywhere before it leaves staging that means nothing;
the next attempt deletes it and starts again. A crash after it leaves a
complete copy that the next pass picks up as done.

The source's side of the conversation has its own trap. A target asks for
"bytes 0 to 1 MiB of `pg/base/1`", and a naive server would open
`volume/pg/base/1`. If `pg` were a symlink to `/etc`, that's a read outside
the volume. So `read_chunk` opens every path component relative to the one
before with `O_NOFOLLOW`, using `nix::fcntl::openat`: the kernel, not a
string check, guarantees the path never leaves the directory it started in.

At activation, `switch` makes the copy live with two renames: whatever was at
the live name moves aside, labelled with the move, and the staging takes its
place. A rename is atomic, so at every instant the live name points at one
complete copy or another, and `switch` is written so running it again
finishes whatever a crash interrupted. The source never deletes its copy:
it renames it to a tombstone labelled with the move and its epoch, and its
`.volume.json` record goes with it, so no record is left claiming a volume
that isn't there.

The import puts every file back with its owner, but owners on disk weren't
enough. The first time a container mounts a volume, Bun hands the volume to
the container user: `plan_ownership` reads who the record says it was last
handed to, and with nobody there it plans `HandOver`, a `chown` of the whole
tree and mode 0755 on the root. A moved copy's record had nobody there, so
the target's first start flattened every owner the copy had just kept.
PostgreSQL's entrypoint gives its data directory to user 999 and sets the
root to 0700; after a move both were gone, and PostgreSQL refuses a data
directory with the wrong mode (#3329). Now the manifest carries `owner`,
the container user the source's record names, under its digest. The
receipt takes it, the switch writes it into the target's record, and the
first start plans `Keep`. It has to come from the record, not from the
volume's root: that root belongs to 999, while the record says the image
user, and taking 999 would plan a `Rehome` from 999 that hands
PostgreSQL's own files to the image user. A restore already
worked this way, with the archive's manifest in place of the move's.

There's a small Rust lesson in how the target fetches chunks. The import is
blocking file I/O, so it runs on `spawn_blocking`, but each chunk comes over
HTTP, which is async. The blocking thread calls back into the runtime with
`Handle::block_on`, which is allowed on a thread `spawn_blocking` started and
would deadlock on one of the runtime's own worker threads. The import never
holds the reconciler up: it runs in the background, and the reconciler
reports `Imported` on the pass after it finishes.

Review found the gaps a first version of this always has, and each one was
a way to lose or leak the very data the move exists to keep:

- **A plain directory can be mistaken for a missing volume.** The target
  makes a volume the first time a replica starts. A copy switched in
  without a record looked like nothing at all to the volume code, and on a
  node that would make a loop-ext4 or Btrfs volume, it would have made a
  new, empty one over the data. Now the switch writes a plain-directory
  record, an app whose volume has a size is refused until step 3, and
  `create_managed_volume` refuses (`MovePending`) to make a volume while a
  moved copy waits beside it.
- **A move can end before the target hears of it.** If the leader released
  the move between activation and the target's next poll, the target never
  saw an order to switch and started the replica on an empty volume. Now a
  target hears of an activated volume move for as long as the replica is
  placed on it, whatever phase the move has reached.
- **A deadline measured in seconds punishes a large volume.** The import
  now reports the bytes it has written (`Importing`), and the leader's
  clock for the phase starts again whenever that number grows. Only a
  stall times out, not a large volume.
- **Who is asking?** The source serves a volume to the node whose
  certificate says it's the target. A cluster without node certificates
  can't tell, so there the council refuses a volume move before it starts.
  The leader stamps each request with what it sees (a small enum,
  `VolumeTransport`, which every request has to carry, so the compiler
  catches any new way to ask for a move that forgets to say), and the
  source checks again. Development clusters opt in with
  `[security] allow_insecure_volume_transfer`.
- **And who is answering?** The target was the mirror image of that
  check, and a later review found it missing. It dialled the source with
  the node's shared client, which checks only that the server's leaf was
  signed by the cluster CA. Any node of the cluster, answering at the
  source's address (or at an address a poisoned gossip entry put there),
  could have fed the target a volume. Now `start_import` asks
  `ClusterHttp::client_bound_to(source)` for a client whose verifier also
  wants the source's node-id in the leaf (the PKI3 binding the Raft
  transport already uses), and a test stands up a server with another
  node's certificate at the source's address and checks that no request
  ever reaches it (#3273). The bound client is built per import rather
  than kept: it's for one node, and an import is rare enough that a fresh
  TLS configuration costs nothing worth saving.
- **A file can carry more than its bytes.** A setuid binary copied from a
  peer would run as its owner on this node, so the import clears the
  setuid and setgid bits.

Why put the transport in the request instead of having the council look it
up? The council's state machine must decide the same way on every member,
from the log alone. A node's config isn't in the log, so the leader that
reads its config writes what it saw into the entry, and every member then
decides from the entry.

A second round of review found that the fixes had sharp edges of their own:

- **A refusal that waits for the stop costs downtime.** A source that
  couldn't serve its volume only found out when the target asked for it,
  after the replica had stopped, and the move then sat until its deadline.
  Now each node vets a new move before anything stops (`MoveGuard::vet`
  runs before the fence is written). A node that can't take part reports
  `Refused` with a reason: a refusing source never fences, and the leader
  cancels the move while the replica is still running.
- **A backstop that never lets go.** Refusing to make a volume while any
  moved copy sat staged beside it was right while a move still owed the
  switch. It was wrong forever after, once the move's record had left the
  council's window or the app had been deleted and made again. Now the
  refusal holds only while the node's latest poll lists a move that owes
  the switch. Any other staging is renamed aside as an ordinary listed
  volume, `<volume>.move-orphan-<id>`, which the operator can remove.
- **`abort` doesn't stop a blocking thread.** `JoinHandle::abort` cancels a
  task at its next `.await`, and code running under `spawn_blocking` has no
  `.await` to stop at. So a cancelled move's import kept writing while the
  staging was deleted under it. The fix is the plainest Rust there is: an
  `Arc<AtomicBool>` shared with the import, checked between files and
  chunks, and the staging cleared only once the task reports it has
  finished.
- **A clock in memory doesn't survive a change of leader.** Resetting the
  leader's in-memory clock on progress kept one leader patient, but a
  rule measured from the record's own `changed_at` would still cancel a
  long copy. So the leader now commits progress to the record every few
  minutes (`MoveChange::Progress`), and a test drives a 45-minute import
  through it.

A third round found the hole those two fixes had left between them. "The
clock starts again whenever the number grows" is true of a healthy copy, and
just as true of a broken one that writes a few bytes every five minutes. The
stall clock restarts, the record's clock stays fresh, and the replica sits
stopped behind its fence for as long as the trickle lasts. Growth isn't
progress. A deadline that only asks "did anything happen?" can be kept away
by almost nothing happening.

So the import got a floor: 64 KiB a second, averaged over ten minutes or
more. The leader marks the byte count when it first hears of an import (a
start we had to move later; see below). At each growth it looks at the stretch from the mark to that growth, and one
small function says what the stretch means:

```rust
pub enum Course {
    Measuring,
    OnCourse,
    TooSlow,
}

impl ImportPace {
    pub fn course(self) -> Course {
        if self.over_ms < IMPORT_WINDOW_MS {
            Course::Measuring
        } else if self.gained_bytes >= import_floor_bytes(self.over_ms) {
            Course::OnCourse
        } else {
            Course::TooSlow
        }
    }
}
```

An `enum` with three variants where a C programmer would return a `bool`,
because there are three answers. "Too soon to say" isn't "fine": the caller
that marks must not move its mark yet, and the caller that cancels must not
cancel yet. With a `bool`, one of them would have had to guess what `false`
meant. The leader's watch moves its mark on `OnCourse`, the planner cancels
on `TooSlow`, and both ask the same function, so they can't disagree
about where the line is.

`ImportPace` is `Copy` (a derive, like `Clone`): it's three integers, so
passing it by value copies it, and `course(self)` can take it whole without
the caller losing its own. Go and C copy small structs like this without
being asked; Rust asks you to say that a type is cheap enough to.

Four decisions are in those few lines.

- **A rate, not a cap.** The obvious design was a cap on the whole import:
  a base, plus the volume's size over a minimum speed. It needs the size,
  which only the source and target know (the leader never reads a
  manifest), so the report and the record would both have grown a field.
  And it reacts late. At 64 KiB a second a 30 GiB volume is allowed five
  and a half days, and a trickle would hold the replica down for all of
  them before the cap fired. A floor on every stretch bounds the same
  total (bytes over the floor) with no size at all, and ends a trickle at
  its first whole window.
- **A low floor.** A 100 Mbit link carries about 180 times the floor, a
  10 Mbit one 18 times. We'd rather wait for a slow copy than cancel a
  healthy one, and the import syncs every file, so a volume of many small
  files moves few bytes a second on a perfectly good node.
- **The stretch ends at the last growth.** When the bytes are all in, the
  target still syncs directories and writes its receipt. Nothing grows
  then. Had we measured to "now", the last megabytes of every large volume
  would have looked like a trickle. Measured to the last growth, a
  finished copy is never judged, and the old stall clock covers the tail.
- **A commit means "on course".** The leader used to write progress to the
  record whenever the bytes had grown. Now it writes only when the bytes
  gained since the last commit keep to the floor, so a clock read from the
  record sees a trickle as stuck, whichever leader reads it.

The arithmetic is exactly the kind proptest is for. Two properties, each
over random imports: one that gains at least the floor's share in every
step is never cancelled, and one that keeps growing but stays under it in
every step is always cancelled, at the first whole window, with the
record's clock untouched.

Writing the tests turned up a cousin of the bug. The leader restarted a
phase's clock for an `Importing` report in *any* phase, so a target that
kept reporting growth after activation would have held off the start and
health deadlines too. Now only a move whose volumes are copying listens.

What we left alone: the count is bytes, so a healthy volume of files under
about a kibibyte each could fall below the floor on a disk that syncs
slowly. Counting files as well as bytes would fix it, and would add a
second number to argue about; we wrote the limit down instead. (Not for
long: "Progress you can see" below adds the second number.)

The review of the floor found that both clocks started in the wrong place.
Before the target can write a byte, the source has to hash the whole volume:
the manifest carries every file's SHA-256, and the target checks all of it
before it writes anything. That happened inside one HTTP request. A 150 GB
volume read at 150 MB a second takes about 17 minutes to hash, and for all
of them the target reported `Importing` with zero bytes. Zero isn't growth,
so the stall clock ran from the fence and cancelled the move at minute ten.
No volume that took more than ten minutes to hash could move at all. The
floor made it worse. It marked at the leader's *first sight* of the import,
so the first megabyte after a long hash read as "a megabyte in 17 minutes":
a trickle.

First sight was the wrong start because "the target says it's importing" and
"bytes are moving" are different events, and we'd used the first to time the
second. Two changes follow from that.

**The copy's clocks start at its first byte.** `Importing` with zero bytes
now starts nothing. The watch for an import doesn't exist until a byte has
arrived:

```rust
pub fn progressed(&mut self, id: MoveId, phase: MovePhase, bytes: u64, now: Instant) {
    if bytes == 0 {
        return;
    }
    let count = Count { bytes, entries: 0 };
    let grew = match self.imports.get_mut(&id) {
        Some(import) => import.grew(count, now),
        None => {
            self.imports.insert(id, PaceWatch::starting(count, now));
            true
        }
    };
    if grew {
        self.since.insert((id, phase), now);
    }
}
```

`match` is an expression here: each arm evaluates to a `bool`, and `grew`
gets whichever arm ran. In the `Some(import)` arm, `import` is a `&mut
PaceWatch` pointing into the map, so the watch is updated in place. In the
`None` arm nothing is borrowed any more, so the map itself can be changed.
The borrow checker works that out per arm: the mutable borrow `get_mut`
took is alive only where `import` is used. A Go programmer would write the
"comma ok" lookup and an `if`; the shape is the same, but here forgetting the
`None` case doesn't compile.

**The hashing gets a signal of its own.** The leader can't wait blind for 17
minutes, or a source that hung would hold the replica down for as long as we
dared to wait. So the source says how far it is: a new report, `Hashing`,
with the bytes it has read, the entries it has described, and whether the
manifests are built. The leader judges it by the rules it already had. Any
growth restarts the stall clock, so only ten minutes of nothing cancels. And
the same floor applies, because a hash that trickles is the same hole as a
copy that trickles, and a disk that can't be read at 64 KiB a second can't
feed a copy at 64 KiB a second either.

There's no deadline that scales with the volume's size, for the reason there
was none for the copy: the leader doesn't know the size, and a rate doesn't
need it.

One number did change. Remember the limit we wrote down, that counting bytes
alone misjudges a volume of tiny files? Hashing such a volume is all opens
and seeks, so we didn't repeat the mistake: each entry counts for a second's
worth of bytes. The floor for hashing is 64 KiB or one entry a second, or
any mix of the two.

```rust
pub const HASHING_ENTRY_BYTES: u64 = IMPORT_FLOOR_BYTES_PER_SECOND;

pub fn course_over(gained_bytes: u64, gained_entries: u64, over_ms: u64) -> Course {
    let gained = gained_bytes.saturating_add(gained_entries.saturating_mul(HASHING_ENTRY_BYTES));
    if over_ms < IMPORT_WINDOW_MS {
        Course::Measuring
    } else if gained >= import_floor_bytes(over_ms) {
        Course::OnCourse
    } else {
        Course::TooSlow
    }
}
```

`ImportPace::course`, the function shown earlier, now calls this with no
entries, so the copy and the hashing can't disagree about the line either.

`saturating_add` and `saturating_mul` stop at `u64::MAX` instead of wrapping
round. In a debug build, Rust panics on integer overflow, and in a release
build it wraps, like C's unsigned arithmetic; neither is what a leader should
do with a number a node sent it. A count that large is on course anyway, so
clamping is the right answer, and saying so in the method name means nobody
has to work out whether the plain `+` was safe. (Our first version of the
test helper for this used a plain `+` and panicked in the test. The compiler
doesn't catch that one; the debug build does.)

How does the source know how far it is? The walk that builds the manifest
takes a callback, and tells it of every entry and every buffer of bytes:

```rust
pub enum Hashed {
    Entry,
    Bytes(u64),
}

pub fn build_manifest_watched(
    root: &Path,
    move_id: MoveId,
    epoch: u64,
    volume: &str,
    watch: &mut dyn FnMut(Hashed) -> bool,
) -> Result<VolumeManifest, TransferError> {
```

`&mut dyn FnMut(Hashed) -> bool` is a borrowed closure that may change what
it captured (`FnMut`; a counter, say), called through a pointer (`dyn`)
instead of being compiled into a copy of the walk for each caller. The walk
is recursive and the callback is called once per 64 KiB, so the indirect call
costs nothing we'd notice, and the recursion can pass the one reference down
without a type parameter on every function. The `bool` it returns is "go
on?". That is how a cancelled move stops a hash halfway through a 150 GB
volume, the same `AtomicBool` idea the import uses, since a blocking thread
has no `.await` to be cancelled at.

The hashing also stopped living inside the request. It's now a job that
belongs to the move: the target's first ask starts it, every later ask finds
the same job, and an ask the job doesn't answer within two seconds gets
`202 Accepted` and comes back. Before, a target that gave up waiting and
asked again started a second hash of the same volume beside the first. In
Rust terms the job is a `tokio::spawn`ed task that owns a `watch::Sender`,
and every ask holds a clone of the `watch::Receiver`: a `watch` channel keeps
the latest value, so an ask that arrives after the job has finished reads
the manifests straight away, and one that arrives before waits with
`wait_for`.

We did consider the other design: stream the manifest, so the target sees
entries arrive as the source hashes them. It sounds better, because the
target would see progress first-hand and might even start copying early. It
can't start early, though. The target checks the whole manifest (its digest,
every path, every link) before it writes anything, and that check is the
reason a hostile or broken source can't make it write outside the volume.
Importing from a manifest it hasn't finished checking would give that up.
What's left of streaming is a new wire framing, a digest in a trailer, a
replay for the target that asks twice, and still a new report so the leader
can tell hashing from copying. The source reporting its own counts needs
only the report, and leaves the manifest and its checks exactly as they
were.

The cancel reason now says which stage failed, because the fix is different.
`target node-3 wrote only ...` points at the network or the target's disk.
`source node-1 was still hashing default/db-0's volumes and hashed nothing
more for 10 minutes (5.0 GiB and 340 entries so far); the copy to node-3
hadn't started` points at the source's disk.

A change of leader is the easy part, because of a decision made much earlier:
the marks live in the leader's memory, and nodes repeat their reports on
every pass. A new leader hears `Hashing` at 40 GiB, marks there, and starts
a fresh window. It can't cancel on a stretch it didn't watch.

(That's true of the floor. A second clock watches a fenced move, the one in
the council's record, and the hashing forgot to keep it fresh. "Loose ends
from the review" below has that story.)

The tests drive the leader's clock by hand, as before: a hash that grows for
17 minutes and the copy after it, a hash that stops (cancelled at ten
minutes from its last growth, with the hashing reason), a hash that
trickles, and a volume of tiny files that keeps to the floor on entries
alone. One test runs a real source and target in one process and holds the
hash with a test-only gate, to see the source report its counts, the `202`,
and the volume hashed once however often it's asked for.

That gate must not ship. Rust's answer is `#[cfg(test)]`: an attribute that
makes the compiler keep an item only when it builds the crate's own unit
tests. The type, the field, the call and `serving::gate_hashing` all carry
it, so `cargo build`, which is what a release runs, compiles a `HashProgress`
with no gate field at all.

`cfg(test)` has one catch. It's set only for the crate being tested, and
every file in `tests/` is a separate crate that links the library as any
other user would, so a test there never sees a `cfg(test)` item. This test
began in `tests/suite/`. To reach the gate from there we first put it behind
a cargo feature, `test-hooks`, and listed the crate in `Cargo.toml` as its
own dev-dependency with that feature on. Cargo applies dev-dependencies only
when it builds tests, examples and benches, so every test got the gate and
no release did.

It worked, and it cost a build. With the crate among its own
dev-dependencies, `cargo test --lib` compiled the library twice: once as the
plain library the dev-dependency names, and once as the unit-test harness.
The suites that build `tests/` need that plain library anyway, so they paid
nothing. CI's source-bundle check builds only the unit tests, and on a slow
runner the second copy took it past its 15-minute limit (#3190).

Did the test need `tests/suite/` at all? It didn't: everything it calls is
the library's own API, with a mocked agent. So it moved into the library, to
`src/moves/hashing_tests.rs`, a module that `moves/mod.rs` declares under
`#[cfg(test)]`, and the feature and the self dev-dependency went. One thing
changes for a test that moves in. `cargo test` runs all of a crate's unit
tests in one process (nextest gives each test its own), and the gates and
the hashing jobs live in statics keyed by node name, so each test names its
own pair of nodes.

That test proves the loop on the plaintext development path, and a real
cluster doesn't take that path. There a target asks over mTLS with its node
certificate, through another client, and the source checks the certificate
on every ask. A redirect policy, a body-length check or a per-request
authorisation that treated the `202` wrongly would show up only as a move
stuck in `source-fenced` (#3181). So `make test-cluster` now runs a cold
move on a three-node cluster with node certificates. The in-process cluster
harness learned to serve each node's API over TLS and make its peer calls
with its certificate, which it hadn't needed before.

How do you make a hash outlast the two seconds the source holds an ask,
without the gate, which a test in `tests/` can't see? With size, and no
disk: a 12 GiB sparse file. A hole reads back as zeros as fast as memory
allows, and SHA-256 is built optimised even in test builds, so the hash
takes several seconds and the copy writes holes back on the other side.
The test asks the source for the manifests the way the target does (its
certificate, the service token) and gets `202 Accepted` with the counts;
it watches `GET /v1/moves` until the record notes the source `hashing`;
it posts a `Hashing` report as the target (dropped: it isn't the source)
and one claiming to be the source with the target's certificate (403);
and the move completes with the data on the target.

### Letting go of the old copy

The source keeps its old copy as a tombstone so that, if anything is wrong
with the moved one, the data is still there. Keeping it for ever would leak
a volume's worth of disk on every move, so a day later the node removes it.

The first draft counted that day from the council's record of the move.
That's the obvious clock, and it's wrong: the council keeps only the last
50 finished moves, and a drain can finish 50 moves in an afternoon. Once a
move's record is gone, nothing would ever remove its tombstone. So the
source writes its own ledger, `move-tombstones.json`, beside its move fence,
when it renames the copy aside. Each entry is the replica, the move, the
volume and the time. The removal reads only the ledger and the node's
latest poll: a move the poll still lists as waiting for recovery keeps its
tombstone however old it is, and anything else goes once its day is up.

The same bound bit the drain's status. A drain lists each released move off
its node, because that move's tombstone may be the replica's last good copy,
and it read the list from the council's record. A big drain finished its 50
moves, the released one fell off the end, and the status said the node was
drained and ready for its maintenance. Now the council never forgets a
released move that carried volumes while it's still its replica's latest
move. A later move of the replica supersedes it, and only then does it age
out like any other. That keeps at most one extra record per replica, so the
bound still bounds something.

It goes through the agent's `VolumeRemove`, the command behind `relish
volumes delete`, rather than a `remove_dir_all` of its own. That command
already knows to refuse while an instance of the app runs on the node, to
hold the app's volumes against a deploy while it works, and to finish a
removal a crash interrupted. A second way to delete a volume would have to
learn all of that again.

### Every kind of volume

Step 2 moved only plain directories. A volume with a `size` is a loop-ext4
image mounted at the volume's path, or a Btrfs subvolume under a quota, and
it seemed to need a transfer of its own: copy the image, send the
subvolume. We didn't do that. The data still travels as the same verified
file tree; only the two ends change.

At the target, the staging is made the way a deploy on that node would make
a new volume of that size. `select_backend` picks a plain directory, a
subvolume or a loop image, and the import fills that root instead of making
its own. That one decision buys a lot: a volume can change backend as it
moves, and it always ends up as the kind that node would have given it, so
the next deploy, which reads the record, sees nothing unusual.

At the source, the work is about mounts. A loop volume is only its data
while its image is mounted, and after a reboot nothing has mounted it yet.
Walking it then would read the empty mountpoint and send an empty volume,
with every digest checking out, because the digests describe what was
walked. So the source mounts the image before it builds the manifest. It
also has to unmount before it can rename the volume to its tombstone: Linux
won't rename a mountpoint. The image, `<volume>.img`, travels beside the
directory in every rename, at the switch and into the tombstone.

The size itself goes in the manifest, under its digest, and in the receipt,
so the switch can record it. And an ext4 filesystem's root has a
`lost+found` the target's own filesystem already has, so a loop volume's
manifest leaves it out.

Review then found that "a day after it was set aside" was the wrong day.
The source renames its copy at activation, but a move can still fail after
that: if the target dies, the leader releases the move, and the copy on the
dead node is no use to anyone. The tombstone is then the last good copy, and
deleting it a day later would be deleting the data the whole design exists
to protect. So the day now starts when the move *completes*, and a move that
never completes keeps its tombstone until an operator decides. The clock
changed too: it's now monotonic time the node has kept the tombstone, saved
in the ledger, because an appliance that set a tombstone aside before its
first time sync could see the wall clock jump forward by years and find
every tombstone due at once.

A tombstone is still a volume directory with a provisioning record, so
`relish volumes` lists it, and at first it listed it badly. Its mount path,
`/data.move-tombstone-m4-e2`, is one no app declares, so the listing called
it orphaned ("prod/db no longer declares /data.move-tombstone-m4-e2") and
`relish wtf` warned about it with the command to delete it: advice to throw
away the copy kept in case the move went wrong. The listing runs in
`relish`, which has no ledger to read, but the name is enough. A small
`TombstoneName::parse` reads the volume, the move and the epoch back out of
the path, and `classify` matches on the pair `(ownership, tombstone)`. A
tuple pattern like `(_, Some(tombstone))` takes any ownership as long as the
second half is a tombstone, and the arms after it say `None`, so the
compiler still checks that every combination has an arm. A tombstone gets a
state of its own, `tombstone`, with a line naming its move.
Only the node knows whether that move completed, so the line says both
outcomes and points at `relish move status`. `relish wtf` and `relish
volumes --orphaned` take only orphaned and part-removed volumes now, through
one `VolumeRow::is_unclaimed`, so the two can't disagree about which rows
are unclaimed.

The same review found three ways a backend could trip the move. An old copy
of the app's volume, still loop-mounted at the target's live path from an
earlier placement, made the switch's rename fail every time, so the switch
now unmounts it first, and only while the switch is still to do: after it,
that path is the moved copy a replica may be using. A Btrfs volume that is
compressed holds more bytes than its quota, so no target could take it; the
target now says so as soon as it reads the manifest, and a target's refusal
cancels a move at any point before activation, not only before the stop.
And a cancelled staging that was a Btrfs subvolume left its qgroup behind
when its directory was removed, so it now goes with `btrfs subvolume
delete` and `btrfs qgroup destroy`.

### On the tour

The five-minute tour got a step for this ("Move a database"), and building it
was the first time a cold move ran in runc on real VMs rather than in the
wired harness. The app is a till: the burger's own Go binary with one more
mode, `burger till`, which rings up a sale a second and appends it to a
journal on its volume as `NUMBER NODE UNIX_SECONDS`, syncing before it counts
the sale. Writing the node into every line is what makes the move visible.
After the drain, `curl` answers:

```text
till on rb-ba66a4aed9bf-1 #7f1c: 26 sales in its journal
  sales 1-19 rung up on rb-ba66a4aed9bf-3
  sales 20-26 rung up on rb-ba66a4aed9bf-1
```

Sales 1 to 19 were written on node 3 and are now read on node 1, with no
number missing. The till refuses a journal with a gap, so a lost line would
stop it rather than show up as a quieter number. It cuts off a torn last
line, though: that sale was never synced, so it was never counted.

Two things on the page came from the dry run rather than from the design. A
laptop cluster's nodes are called `rb-<hash>-N`, and `relish local` is the
only command that takes `node-3` for one, so the page can't say `relish drain
node-2`. The till serves its node's name at `/node`, and the page reads it
into a shell variable, `NODE=$(curl -s http://till.localhost:18080/node)`,
as the agent step reads its token. And the phases are quick: the tour runs
`relish drain status` each time the drain changes, and saw `requested`,
`prepared`, `activation-authorised` and `source-independent` on one run,
with `source-fenced` as well on another, before `drained`, about fifteen
seconds in all for a few kilobytes. The tour ends the step with `relish
delete till`, so the next step's lost node has nothing on it that waits for
its disk. Delete keeps the volume, as it always does, and `relish wtf`
names it as a volume no app claims.

### What `wtf` said about a move

The 0.4.1 Wyse lab ran a cold move of a sized volume and asked `relish wtf`
halfway through. It warned `app mv-sized runs 0 of 1 replicas`. True: a cold
move stops the replica before it copies the volume. But nothing in the
finding said so, and an operator who hadn't started the move would read an
outage (#3214).

`wtf` didn't know about moves at all. It now reads `GET /v1/moves` beside
everything else it collects, the same list `relish move status` prints, and
the `under-replicated` check asks whether moves in flight explain the
shortfall. "In flight" means the source has been told to stop the replica
(`source_told_to_stop`) and the move hasn't ended (`is_finished`): a move
still `requested` leaves the replica running, so it explains nothing. When
they cover the whole of it, the title names the first one and what it's
doing, and the next step points at the move:

```text
app mv-sized/default runs 0 of 1 replicas: move m2 is copying its volume to wyse-2 (`relish move status m2`)
```

Covering the whole shortfall is the same rule the forced-drain cause learned
from review: a move doesn't excuse a second replica that's crash-looping. We
kept it a warning rather than an OK row. The app really is short, and a
move that stops making progress is cancelled or held for recovery by the
leader within its deadline, after which the plain warning is the right one. The moves are
context, not a check of their own, so a credential that can't read them
leaves the finding as it was and adds no UNKNOWN row.

### Loose ends from the review

The review left four smaller holes open, and they went into one issue
([#3099](https://github.com/reliaburger/reliaburger/issues/3099)).

The first was a move to a node that couldn't run the replica at all. Ask to
move a replica that needs 2 GiB onto a node with 512 MiB free, or one that
lacks the `zone=east` label the app requires, and the council admitted it.
The target then failed to start it, the move ended `recovery-required`, and
an operator had to run `relish move resolve`. Why didn't admission catch it?
Because admission runs in the state machine, against desired state, and
desired state doesn't know a node's labels or capacity. Gossip knows the
labels, the nodes' reports know the capacity, and only one piece of the
cluster puts the two together: the leader's scheduler. So the API asks it.
The scheduling loop already took two kinds of question over a channel
(capacity admission and a proposal's forecast), and a move adds a third,
`SchedulerRequest::MoveFit`. The loop builds its view of the cluster as a
pass would, reserves every committed placement, and judges the target with
`filter::node_refusal`. That function walks the same constraints, in the
same order, as the filter that picks nodes for any app, so a move and a
placement can't disagree about what fits. What comes back names the reason:

```text
node b can't take a replica of shop/web: it has cpu=500m mem=7680Mi gpus=0 free, and one replica requests cpu=1000m mem=0Mi gpus=0
```

The API matches the answer with `error @ MoveFitError::Unavailable(_)`, the
binding pattern from chapter 14, and answers 503 for a scheduler that can't
judge yet (a new leader still learning what runs where) and 409 for a real
refusal. Refusing when unsure is the cheap mistake here. It's a snapshot,
not a reservation: a target that fills up afterwards still fails the start,
and the old path (`recovery-required`, then `resolve`) catches it.

The second hole was the deadlines. Each leader times a phase from when it
first saw it, which protects a move from a leader whose clock runs ahead.
But a leader that changes every few minutes restarts every clock, so a move
stuck before activation never reached its ten minutes. Now the record's own
timestamp caps the wait, with room to spare: once the record has sat in its
phase three times the deadline by the time written into it, the leader
cancels. That leaves twenty minutes for two clocks to disagree. We use it
only before activation, where a cancel is always safe. After activation it
would hold a healthy move for recovery because of a wrong clock, and that's
not a trade worth making for a move that's merely slow to say it finished.
A move that carries a volume can sit fenced far longer than ten minutes
while its target copies, so the leader commits the copy's progress to the
record at most every five minutes, and each commit moves the record's clock
on. A copy that keeps going never looks stuck; one that stops does, and the
cap cancels it like any other.

That paragraph has a hole in it, and we found it by reading the two fixes
side by side after they'd merged. The copy moves the record's clock. What
moves it while the source *hashes*? Nothing did. The fence is the record's
last change, the hashing commits no bytes because there are none, and the
cap fires thirty minutes after the fence. A 300 GB volume at 150 MB a second
hashes for 33 minutes. The leader watched it keep to the floor the whole
way and cancelled it anyway, with the reason for a move nobody had heard
from: `it stayed source-fenced within 10 minutes`. The retry hashes from
zero, so that move could never finish. The second half was quieter. A
commit of progress has to carry the floor's share of bytes since the record
last changed, so a copy that began after a 25-minute hash owed 25 minutes of
bytes it had no chance to write before it could move the clock at all.

Each fix was right alone. The floor's tests ran the hashing with the wall
clock standing still, because the floor doesn't read it, and the cap's tests
had no hashing in them. Run both clocks through a 40-minute hash in one
test, and the move is cancelled at minute 31.

The obvious patch is a `Progress` with no new bytes. We didn't take it,
because `Progress` means one thing, "the copy has got this far", and the
council refuses one that brings no more bytes than the record holds. That
refusal is what makes a repeated or late commit harmless. Loosen it and
every reader of `imported_bytes` has to wonder whether a commit meant bytes
or only a heartbeat. So the heartbeat is its own change:

```rust
Alive {
    id: MoveId,
    epoch: u64,
    at_unix_ms: u64,
},
```

It moves `changed_at` to `at_unix_ms` and touches nothing else. The council
applies it only while the move at that epoch is `source-fenced`, and only
when the time is later than the one the record holds, so the clock never
goes back and a repeat changes nothing.

When may the leader send one? The rule for the copy already says it: only
for what it has measured on course. The leader's watch on the hashing keeps
a mark, and moves it up each time a stretch of ten minutes or more kept to
the floor. It now also remembers *when* it last did that, and when it saw
the source go from hashing to done. The planner turns those two moments
into the change:

```rust
let (ms_ago, newer_by) = if pace.done {
    (pace.finished_ms_ago?, HASHED_COMMIT_MS)
} else {
    (pace.kept_pace_ms_ago?, PROGRESS_COMMIT_MS)
};
let at_unix_ms = context.now_unix_ms.checked_sub(ms_ago)?;
(at_unix_ms.checked_sub(record.changed_at_unix_ms)? >= newer_by).then_some(MoveChange::Alive {
    id: record.id,
    epoch: record.epoch,
    at_unix_ms,
})
```

`if` is an expression in Rust, so it can produce the pair directly, and
`let (a, b) = ...` takes the pair apart. Both fields are `Option<u64>`: the
`?` returns `None` from the function when the leader has no such moment.
`checked_sub` on an integer is `None` when the result would be negative,
where a plain `-` would panic in a debug build and wrap in a release one.
The planner is a pure function of what it's handed, so the watch gives it
"how many milliseconds ago" and the planner takes that from the wall clock.

While the source hashes, the leader commits the end of a stretch that kept
pace, once that is five minutes newer than the record's clock. When it sees
the hashing end, it commits that moment too, once it is a minute newer, so
the copy's first `Progress` owes the floor's share from the end of the hash
and not from some stretch before it. The change carries the moment the
leader measured, not the moment it writes. That's what makes "once" cost
nothing: applying it puts the record's clock *at* the moment, the moment is
then no newer than the clock, and the rule stops being true. No flag
remembers that the commit was sent. The minute is there because the moment
is worked out from two clocks on every round, and they can differ by a
millisecond; without a margin the leader would commit that millisecond.

What about the leaders that change every few minutes, the case the cap was
built for? A new leader starts with no marks. It has to watch a whole
ten-minute window before it has a stretch to commit, and a leader whose
first sight of the hashing is of one already finished never saw it end. So
leaders that change faster than the window commit nothing, the record's
clock stays where the last proof left it, and the cap ends the move thirty
minutes later, as it did. That costs a healthy hash its move when no leader
lasts ten minutes. A cluster in that state has worse problems, and the
replica goes back to its source, which is the safe side to fail on. A
trickle is never committed either, for the same reason it's never
committed as `Progress`: its stretch didn't keep to the floor.

The tests run a move through the real `Watch`, the planner and the
council's `apply` together, with the wall clock moving. A hash that keeps
pace for 45 minutes is committed at minutes 11, 21, 31 and 41 and never
cancelled. A copy at 100 KiB a second after a 40-minute hash gets its first
`Progress` at minute 45. A hash that stops is still cancelled as a stall
ten minutes later. Leaders that change every nine minutes commit nothing
and lose the move at minute 31, whether the source hashes or not. And a
copy that never starts after the hash is committed alive exactly once, by
one leader or by many.

One limit stays. The end of the hash is the last moment the leader commits
before bytes arrive, so a target that takes minutes to write its first byte
starts its copy that far behind the floor. A copy at twice the floor makes
it up as fast as it fell behind, and anything a working link does is far
beyond that. But a target that waits nearly ten minutes and then copies at
under one and a half times the floor is still behind when the cap comes
round, and loses the move. We wrote it down in the design doc rather than
add a third moment to commit.

The third was the fence's idea of which council it belongs to. It was the
root CA plus the recovery epoch, and a cluster with no credentials has no CA,
so every such cluster looked like every other: a data directory reused from
one dev cluster kept its fence in the next. The council now takes a random
id with its first move request. The API draws it and puts it in the entry,
because a state machine must decide the same way on every node and so can't
roll dice itself; the council keeps the first one it admits. The recovery id
joined the generation too, so two recoveries that land on the same epoch
don't look alike. And binding became one-way. `MoveFence::bind` now answers
with an enum:

```rust
pub enum Binding {
    Same,
    Bound { dropped: usize },
    Stale,
}
```

`Bound { dropped }` is an enum variant with a named field, like a small
struct inside the enum; C would need a tag and a union, Go an interface and a
type switch. `Stale` means the poll named a council the fence has already
left, so it came from older state, such as a deposed leader's last answer.
The node doesn't act on that poll and keeps its fence, rather than emptying
it twice.

The last was the model. It now has gossip calling live nodes Suspect on and
off, and the leader judging them with the real `Watch` from
`src/bun/moves.rs` rather than a stand-in. It has nodes that fill up, so
starts there fail; a move to one is refused, and one that fills up later
leaves the move held until an operator resolves it. And it has leaders that
change faster than the deadlines. Take the record's clock out of the plan
and `a_stuck_move_cancels_though_leaders_change_faster_than_its_deadline`
fails at once.

Adding the full nodes taught us something less comfortable. When the
scheduler re-places a replica from a live node that said it couldn't start
it, nothing stops that node starting it from the assignment it last polled,
if room frees up before its next poll. The model caught it within a few
hundred steps. It isn't new and it isn't the move's doing: any app the
scheduler re-places that way has the same window, about one poll. Epochs
can't close it, because a fence only binds a node that gave the replica up.
So the model now states it as its second assumption, beside the one about
gossip, and the design doc says so too.

The review of these fixes found the one-way binding was too one-way. A
council the fence had left could never be followed again, and #694's double
recovery can bring one back: two survivors recovered at the same epoch, and
the node happened to hear the loser first. The node would then skip every
answer from the council the cluster actually runs, forever, and act on
nothing. Now a minute of stale answers counts as the truth: the node follows
that council and drops its fence, and until then `relish wtf` says why the
node is idle (`move-fence-blocked`). But only when no order settles it. A
second look found the hole in "a minute means it's real": a leader of the
same council whose state machine has fallen behind serves an older
generation of it, and following that would let it put a replica back where
the fence had retired it. So the fence now reads the generation's parts, and
an earlier state of the same council stays stale for good. The same review
caught the record-clock cap fighting the volume import step 2 adds: a big
import sits in one phase for longer than thirty minutes on purpose. Step 2
now writes an import's progress into the record every few minutes while the
bytes grow, which moves the record's clock on, so only an import that has
really stopped is cancelled. (The hashing before the copy needed the same,
as the second loose end above tells.) The fit check also reserves the
replicas already moving to a target, so two moves can't both claim the same
last gigabyte.

That minute was wrong too, and it took until 0.4.3 to notice
([#3448](https://github.com/reliaburger/reliaburger/issues/3448)). We'd
written it as thirty answers, because a node polls every two seconds. Except
when it doesn't. A `tokio::time::interval` whose task was busy makes up for
the ticks it missed by firing them back to back, which tokio calls
`MissedTickBehavior::Burst` and uses by default. Block the reconciler for a
minute, and thirty polls arrive in about a second, all answered by the same
lagging leader. The node drops its fence, and two copies of a replica may
write.

Our first idea was to keep the time of the first stale answer and wait 60
seconds from it. Try it on one answer, a stall of a minute, then the burst.
The 60 seconds have passed, and the node spent them hearing nothing. What we
want is the time it was *listening*, so each answer adds the gap since the
last one, and no gap may add more than two polls:

```rust
let heard = match &self.stale {
    Some(run) if run.council == council => {
        let gap = Duration::from_nanos(now_ns.saturating_sub(run.last_ns));
        run.heard + gap.min(STALE_GAP_CAP)
    }
    _ => Duration::ZERO,
};
```

The `if` after the pattern is a *match guard*: the arm is taken only when the
pattern fits and the condition holds. So the `_` arm covers both "no run yet"
and "a run of some other council", and both start from nothing. The old
counter added up answers about different councils, which was no evidence for
any of them.

The tests pass the time in, so a minute of polls takes no time to run:
`a_burst_of_stale_answers_does_not_drop_the_fence`,
`a_stall_between_stale_answers_does_not_count_as_hearing_them` and
`two_councils_named_in_turn_are_never_followed` all failed on the counter. We
also set the reconciler's timer to `MissedTickBehavior::Delay`, which polls
once after a stall and then waits out its interval. That alone would have
hidden the bug until something else made a node poll early. If a limit is
meant to be a time, measure time.

### Progress you can see

Three issues filed during the floor's review had the same shape: the leader
measured a cold move's transfer well enough to judge it, and still read it
wrong, or kept what it knew to itself.

**Files are progress too (#3176).** Picture a maildir: half a million
messages, most of them a few hundred bytes. The target fsyncs every file it
makes, and an eMMC card or a busy disk manages a few dozen syncs a second.
That's a perfectly healthy copy at maybe 10 KiB a second, and the floor
called it a trickle. Worse, a run of empty files adds no bytes at all, so
the old stall clock saw nothing grow and cancelled the move at minute ten.

The hashing had already met this problem and solved it by counting entries,
each worth a second of the floor. So the copy now counts them the same way.
`Importing` carries `entries` beside `bytes`, `ImportPace` grows the same
two fields the hashing's pace has, and both stages call one function:

```rust
pub const ENTRY_BYTES: u64 = IMPORT_FLOOR_BYTES_PER_SECOND;

fn worth(gained_bytes: u64, gained_entries: u64) -> u64 {
    gained_bytes.saturating_add(gained_entries.saturating_mul(ENTRY_BYTES))
}
```

`HASHING_ENTRY_BYTES` lost its first word in the process: a constant named
after one stage and used by both is a small lie waiting to be believed.
`MoveChange::Progress` and the record carry the entries too, because a
commit has to prove the copy kept to the floor since the record last
changed, and a copy of empty files can only prove it with files.

Where does the target get the count? The import already calls back after
every durable step, so a cancelled move can stop it there (and the crash
tests can stop it anywhere). We didn't add a second callback. `Step` learned
to say whether it made an entry:

```rust
impl Step {
    pub fn made_an_entry(self) -> bool {
        match self {
            Step::Dir | Step::FileSynced | Step::Link => true,
            Step::DirsSynced | Step::ReceiptWritten | Step::ReceiptDurable => false,
        }
    }
}
```

The `match` names every variant instead of ending in `_ => false`. That
costs two lines, and buys something real: add a seventh step and this
function stops compiling until someone decides whether it counts. With a
wildcard it would quietly count as "no", and the copy would undercount
without a test noticing.

The counts live in a small struct of two `AtomicU64`s that the import's
blocking thread adds to and the node's reports read. An atomic is the right
size of tool here: one writer, readers that want a recent number rather than
a consistent snapshot, so `Ordering::Relaxed` (no ordering promised with
other memory, only that the number itself isn't torn) is enough.

The tests drive the leader's watch with a maildir that copies ten empty
files a second for a hundred minutes (never cancelled, committed to the
record all the way), and with tiny files at one every two seconds, which
stays under the floor by both counts and is still cancelled at its first
whole window. A unit test on the import checks that every entry in a
manifest is exactly one step that made an entry.

**Saying what the leader knows (#3178).** The hashing fix gave the leader a
good picture of a move: the source's bytes and entries, whether its
manifests were built, when the counts last grew. It kept all of it in the
watch, in its own memory. `relish move status` reads the council's record,
and the record had one number about the transfer, `imported_bytes`, which
moves only when the leader commits proof of pace. So for the hours a large
volume hashed, the status said "waiting for activation" and showed nothing
imported. You'd have been right to think it was stuck.

There were two ways to fix it. The leader could answer `GET /v1/moves` from
its watch, which costs no writes but needs the request forwarded to the
leader, loses the story at every change of leader, and leaves `relish drain
status` (computed from the council's state on whichever node you ask) as
blind as before. Or the record could carry the numbers. We took the record,
and the price is one Raft entry per moving replica every half minute.

The note is its own struct and its own change:

```rust
pub enum TransferStage {
    Hashing,
    Hashed,
    Copying,
}

pub struct Transfer {
    pub stage: TransferStage,
    pub bytes: u64,
    pub entries: u64,
    pub grew_at_unix_ms: u64,
}
```

`TransferStage` derives `PartialOrd` and `Ord`, which for an enum orders the
variants as they're written. That's the whole rule for "a note never goes
back a stage": `next.stage > self.stage`. Rust doesn't let you compare two
enums with `<` at all until you derive or write that trait, unlike C, where
an enum is an integer whether you meant it to be or not.

`MoveChange::Counted` carries a `Transfer`, and here's the part that took
some thought: it doesn't move the record's clock. `Progress` and `Alive`
move `changed_at`, and the cap on a move's time before activation reads it.
They're only sent on proof that the transfer kept to the floor. A note is
sent whenever the counts grew at all, so if it moved the clock, a trickle
that grows a byte every five minutes would keep its move alive past the cap,
which is the very hole the floor closed. Two changes that each touch one
field keep the two meanings apart.

The planner sends a note at once for a stage the record hasn't noted, and
then only when the counts have grown and their growth is half a minute
newer than the note. It checks last, after every cancel and every commit
of proof, so a note never holds up a decision by a round. And the council
takes one only if it follows the record's (`Transfer::followed_by`), so
what people read only grows, whichever leader wrote it.

`relish move status` prints it with how long ago the counts last grew,
which is the number to watch: it's the stall clock, seen from outside.
`Shown`, the type that prints one move, became `Shown(record, now)`, with
`#[serde(skip)]` on the second field, so the JSON is still the record alone
and the test can pass a fixed "now" instead of reading the clock.

**Starting again isn't going back (#3175).** The leader keeps a high-water
mark of each transfer and calls only a higher count growth. That's right
for repeated reports, and wrong the moment a node starts over. An import
that fails at 40 GiB (a chunk that failed its digest, a source that didn't
answer for a minute) clears its staging and starts from zero. The leader
saw zero, then 1 GiB, then 2 GiB, all below its mark of 40, and called
none of it growth. Ten minutes later it cancelled a retry that was copying
at full speed. A source whose Bun restarted three hours into a hash did the
same to itself.

The fix is to say which attempt a count belongs to. Every `Importing` and
`Hashing` report now carries `started_at_unix_ms`, when its attempt began.
Another start is a new attempt, and the watch follows it from its own
count:

```rust
fn grew(&mut self, reported: Reported, now: Instant) -> bool {
    if reported.started_at_unix_ms != self.started_at_unix_ms {
        *self = Self::starting(reported, now);
        return !reported.is_zero();
    }
    ...
```

`*self = ...` replaces the whole struct behind the `&mut self` reference in
one assignment. In C you'd `memset` and refill the fields, or forget one;
here the compiler insists every field of the new value is set.

Why a timestamp and not a counter? A counter lives in the node's memory,
so a Bun restart takes it back to 1, which is exactly the case we're
fixing. The wall clock survives the restart, and `attempt_started_now`
bumps a value that would repeat within a millisecond.

Our first version also *ordered* the starts: a later one was the new
attempt, an earlier one a straggler to ignore. Review asked the obvious
question. What if the clock went back? A node that boots before NTP has
set its clock, or a step correction across the restart, and the retry
starts "before" the attempt that died. The leader threw the retry's
reports away as late, kept the dead attempt's, and cancelled a healthy copy
as stalled: the very bug we'd set out to fix, behind one more condition.

So the starts are never ordered now, only compared for equality, and the
order comes from somewhere that can't go back: arrival. A node posts its
reports one batch at a time, so the latest `Importing` to reach the leader
is the target's current attempt. `take_reports` replaces a node's report
when the new one names another start, and from there on the leader holds
one attempt per node, whatever the clocks say.

Review found a second hole in the same place. A new leader's watch starts
empty and learns from whichever report arrives first. If the source's
"hash done" beat the target's "copying", the watch said the move was at
the hashed stage, and the record's note said copying, so the planner
numbered the same copy as a new attempt and cleared its imported bytes.
Now a copy's note remembers the start of the hashing it was built on, and
a hashing seen after a copy counts as a restart only if its start differs.
The test is the reviewer's scenario: a leader change mid-copy, the hash
heard first, and no note at all.

One case needed more thought. If the source's Bun restarts *during* the
copy, it has lost its manifests and can't serve another chunk, so the
target's import fails, starts again, and waits while the source hashes from
zero. The leader was watching a copy, and a copy can't grow for the hours
that takes. So a new hashing attempt after the copy has begun drops the
copy from the watch, and the leader follows the hashing again, by the
hashing's rules.

The record's note numbers the attempts, so `relish move status` says
`(attempt 2, from zero)` instead of showing a count that seems to fall. A
note of a new copy attempt clears `imported_bytes`, because the last
attempt's bytes are no proof for this one, and `Progress` carries its
attempt's start so the council refuses one for an attempt the note doesn't
name.

That leaves a node that fails the same way every time. Each attempt that
keeps to the floor renews the record's clock, so a link that drops at the
same gigabyte every time would hold the replica stopped for ever, honestly
copying. We cap it: five attempts, and the sixth cancels the move with the
last attempt in the reason. Five is room for a Bun restart on each node and
a flaky link or two; past that, a human should look.

The issue's own case is the test that matters: an import reaches 5 GiB,
fails, and a retry copies 100 MiB a minute. Under the old watch it's
cancelled at minute sixteen, ten minutes after the old attempt last grew
and still 3.9 GiB short of its mark. Under the new one it runs to the end.

### A refusal that remembers

The second round of review narrowed the volume layer's refusal to "while
the node's latest poll lists a move that owes the switch", so a leftover
staging couldn't block a deploy forever. That was right for staging. It
left a hole on the other side, which the review of the failover (#3320)
found. Past activation, a target with no copy on its disk (the staging was
lost, the standby's cut pruned, or the node came back empty) was kept from
starting the app by one thing only: `carry_volumes` taking the replica out
of every pass. Nothing below it refused. `create_managed_volume` saw no
staging, no record and no owed switch, and made an empty volume, which is
exactly what a move exists to prevent. All it took was a poll that didn't
list the order: an operator resolved a stuck move, the record aged out of
the council's window, or the node missed one poll.

So the volume layer now remembers, on the node's own disk. The first pass
that sees a move or a failover past activation, with the volume not live
yet, writes `<volume>.move-owed.json` beside it, naming the move and the
epoch (`owe_moved_copy`, a temporary file renamed into place and synced like
the provisioning record). `switch_volume` deletes it once the copy is live,
and a failover's activation goes through the same switch. In between,
`create_managed_volume` refuses by name:

```rust
if let Some(handed_by) = owed {
    return Err(VolumeError::MovedCopyMissing {
        namespace: namespace.to_string(),
        app: app_name.to_string(),
        mount,
        handed_by,
    });
}
```

`owed` is an `Option<String>`: the move's name (`m4`), or a sentence saying
the record can't be read. That second case is deliberate. A torn record
counts as owed, for the same reason a torn provisioning record counts as a
volume: reading damage as "nothing here" is how data gets formatted over.

Why a file on the node, and not something the council says? There were
two candidates. One was the orders the poll lists, which is the signal
that went missing. The other was the replica's ownership epoch: a placement
at an epoch newer than any volume the node holds for the app. The epoch
survives a wiped disk, which the file doesn't. But the council keeps epochs
for good, even after the app is deleted, and a released replica the
scheduler places afresh keeps its epoch too. Both of those should start
empty, and the epoch rule would have refused them. So the disk wins. It's
there before the first poll after a restart, and it stays when an order
goes. The one case it misses is a node that lost its disk *and* whose move
is no longer listed, and by then it's an ordinary lost disk, not something
the move did.

What if the copy really is gone, and the operator would rather start empty
than restore a snapshot? We didn't add a flag for that. Removing a volume
already means "its data is gone": stop the app, `relish volumes delete` it
on that node, start it again. `retire_managed_volume` now takes a record of
an owed copy with no volume beside it as a volume to remove, and deletes
the record, so the next deploy makes the volume empty. The refusal's
message spells those three commands out. That route works only once the
council stops listing the move for that node. While it does, the node
leaves the replica out and writes the record again, as it did before this
change. Closing that gap needs the council to say "the operator accepted
the loss", and that's a bigger change than this one. So while the move is
listed, the refusal doesn't offer the removal at all: it says to follow the
move (`relish move status m4`) and resolve it first. The node's poll record
of owed switches tells the volume layer which message is true.

The tests follow the issue. With the order listed and no copy, the pass
leaves the replica out; with the order gone, the pass keeps it, and
`create_managed_volume` still refuses. That's
`a_moved_replica_whose_copy_is_missing_never_starts_empty_after_its_order_goes`,
run once for a cold move and once for a failover. At the agent,
`an_app_owed_a_moved_copy_starts_nothing` deploys the app and checks that
the runtime never saw a `create`. With the copy staged, it's switched in as
before and nothing is left owed. On Linux, a sized volume gets no loop
image and a Btrfs one no subvolume, and the empty start the operator
accepts is the ordinary volume of each kind (`make test-linux`).

A review of the change found the record had edges of its own, and one
more gap.

**Proof that was already on disk.** The record starts on the first pass
that lists the move past activation. Could a node miss every such pass? For
a cold move it has better evidence than the record: a staged copy with a
complete receipt naming the same move. That's what a finished import
leaves, so a move certainly brought it. So `create_managed_volume` now
waits for the switch (`MovePending`) whenever such a staging sits beside a
missing volume, listed or not. This takes back part of the second round's
rule that leftovers never block a deploy. It now holds only for staging
without a complete receipt (an import that stopped part-way), and a
cancelled move's staging never gets that far: `clear_staging` removes it
with its receipt when the node hears of the cancel. For a copy that will
never be switched in, `relish volumes delete` is again the way out. It sets
the staging aside as `<volume>.move-orphan-<id>`, deleting nothing.

A failover has no such proof before activation, and there the record really
does start "from the first pass that lists it". We checked whether that
first pass can be missed and found nothing on the leader's side. A
failover is one council entry that places the replica on the new home, at
its new epoch, and records the move. `node_view` then lists the order to
that node for as long as the replica is placed there, until the record is
forgotten or the app deleted. So no answer carries the placement without
the order. We didn't take the standby's received cuts as proof either. An
app whose home was written off is started afresh on a new volume, maybe on
its own standby, while the standby keeps the old copy aside. Refusing an
empty volume wherever a whole cut is held would block that start.

**A record from a move that's over.** A replica moved here and then moved
on owes nothing for the first move. So the node writes no record for an
incoming order whose replica it has an outgoing order for, past activation.
And `tombstone_source`, which sets the source's copy aside, settles any
record still beside it.

**The right copy, not just a copy.** The record names the move and its
epoch, and `switch_volume` now checks the receipt against it. A different
move, or the same move at another epoch, is refused by name, and nothing is
switched in. A cold move's receipt carries the move's epoch and a failover's
the epoch it hands the replica on at, one more. That's untidy, and the
check spells both out rather than hide it.

**Seeing it.** `relish volumes` lists an owed volume as `owed a moved copy`,
with the move, though nothing is on disk. `relish wtf` reports it as
`volume-owed-copy`, critical, because the app can't start there. The agent
fills its own node's name into the command the refusal offers, and a
snapshot restore that makes the volume live settles the record.

### Moves in the timeline

`relish move status` tells you where a move stands. It can't tell you, an
hour later, that `db` was down for forty seconds at ten past eight because a
drain moved it. For that a move has to leave something in `relish timeline`,
and it left nothing: the moves chapter above never recorded an event.

The pattern was already in the leader's loop twice, for the cordon record
and for drains. `cluster::move_events` is the third observer: it keeps what
it saw of `DesiredState::moves` a tick ago, compares, and records the
differences under a new event kind, `move`. A move is `requested`, then
`activated`, then it ends: `completed`, `cancelled`, `recovery-required` or
`released`. The five phases in between leave nothing. They'd triple the
lines and tell a reader little that `relish move status` doesn't show while
they last.

The drain's observer had a hard problem that this one doesn't. A drain's
status can go backwards (a report goes missing and "drained" turns back into
"draining"), so that observer needs flags for what it has said, and a last
look when a record disappears. A move only goes forwards, and its record
says how far it has got. So when the observer first sees a move that's
already completed, because it ran through its phases inside one tick, it can
catch up honestly: it was requested, it did activate, it completed, and each
of those is true whenever you say it. The only memory it needs per move is
the phase it last saw and whether it has said `activated`, since a move that
needs recovery got past activation too and its phase no longer says so.

A new leader still says nothing on its first look. The old leader recorded
how each move got to where it is, and "say nothing twice" matters more than
filling a gap. As with drains, that holds for the leader the cluster has: a
deposed one that hasn't noticed yet can repeat a line.

Two things the leader decides got rules, because someone will ask why. When
a drain moves a replica cold, the leader picks the target:
`placement.move_target`, with how many nodes could have taken it and the
runner-up. When no node can take it, the drain would wait in silence, so
that's `placement.move_no_target`, with the leader's reason, recorded once
per wait. An operator's `relish move --to` names its own target, and has no
rule: there's no decision of ours to explain.

Our first version of this rewrote `drain::cold_move_requests` as
`cold_move_plans`, with a `TurnedDown` enum that gave every node its own
reason. Then the moves work underneath us changed the same function into
`cold_move_plan`: it asks the council's own admission before it writes a
request, and returns each replica that waits with a reason in words. Two vocabularies for why a replica waits is one too
many, so ours went. What the rules still need rides on that plan: a
`TargetChoice` per request, and on each wait the draining node and the
target the leader would have picked. That last field is an `Option`, and it
carries the distinction that matters. `None` means no node can take the
replica, which is what `move_no_target` says. `Some(node)` means a node
could, and the council would refuse the move for another reason: the app's
budget is spent, a rollout is in flight. We record nothing for that one.
Calling it "no target" would be a lie, and it doesn't need a third rule:
the drain's status says why. Each replica in `moving_cold` with no move yet
has a `waiting` field, an `Option<String>` holding the council's own
refusal, or "the leader is finding a node to move it to" when the council
would take the move (with the labels the app requires, such as "which has to
have disk=ssd"). `relish drain status` prints it as `no move yet:
<why>`, and so do the timeline and `relish wtf`.

Remembering which replicas are waiting uses `Option::replace`:

```rust
let Some(before) = self.waiting.replace(now) else {
    return Vec::new();
};
```

`replace` puts a new value into an `Option` and hands back what was there,
in one step. `self.waiting` is `None` until this leader first plans, so the
`let ... else` reads: store this tick's set, and if there was no set before,
this is the first plan, and it only remembers. Otherwise `before` is last
tick's set to compare with. In Go you'd write the swap and the nil check as
three statements and hope nobody reordered them.

The drain's own lines learned about cold moves too. Its start counts them
(`1 replica to move, 1 replica to move cold`), and its timeout and its end
name each one still listed with its phase. A drain waits on every activated
move off its node, so a move it didn't ask for says who did (`default__web-0
to node-1, active, requested by alice`), and the count says "replica", not
"volume replica": your own move may carry no volume. If a move the drain
waits on needs recovery, the drain records a warning of its own, once per
move, that it can't finish by itself. And when a drain ends with a move
under way, the end says the move carries on, because it does: the move
belongs to the council, and uncordoning the node doesn't cancel it.

A released move is the odd one. It doesn't hold the drain, so a node can
read `drained` while the only good copy of a replica's data sits on it as a
tombstone. `relish drain status` says so first, in one sentence
(`ReleasedMove::warning`). The sentence is careful about what it knows: the
copy "was set aside as" a path, and "`relish volumes` lists it if it's
still there". The path comes from the move's record, and nobody has looked
on the node's disk, so a sentence that said the tombstone is there would
keep saying it after someone deleted it. We reuse that sentence instead of
writing a second one: the timeline's `drained` and `ended` lines end with it and
become warnings, and `relish wtf` raises `drain-move-released` with it in
place of the "do the maintenance" row. Three readers, one sentence, one
function. If someone tells you over the phone what the timeline said, you
can find the same words in the status.

"Is this the drain's move?" used to be a string question: does
`requested_by` start with `drain `? A token can be named anything, so
that was a guess. A move now has a `cause`, an enum with two variants,
`Operator` and `Drain { node }`, and `requested_by` is only for people. In
Rust that turns the question into a `match`, and the compiler makes every
reader answer for both variants:

```rust
match &record.cause {
    MoveCause::Drain { node } => format!("the drain of {node}"),
    MoveCause::Operator => record.requested_by.clone(),
}
```

`Drain { node }` is a struct-like variant: it carries a named field, and the
pattern binds it to `node` in that arm.

The words for a phase come from one place, `MovePhase::as_str`, which
`relish move status` already printed. The timeline, `relish drain status`
and `relish wtf` all use it, so `source-fenced` is spelt one way everywhere,
and the lines about a cold move are methods on the status's own
`ColdMoveWorkload`: `progress` for `move m4 to node-1 is source-fenced`,
`asked` for `, requested by alice`, `no_move_yet` for a replica that waits.
A method on the type that holds the data is the simplest way to keep three
readers to one spelling: there's nowhere else to look for the words.

One thing came up on the way that's worth knowing about. The drain's
observer takes a last look at a drain whose record has gone, and to do that
the loop rebuilds the record from the last status it saw. A status didn't
say whether its drain moves volumes, so we read it from what the status
listed: nothing was ever in `moving_cold` without `--move-volumes`. It was
an inference where a field would be a fact, and it stopped being sound the
day a drain began to list an operator's move too. The last look then took a
plain drain for one that moves volumes, and reported its blocked volume app
as a replica waiting for its move. `DrainStatus` has a `move_volumes`
field now, and the rebuild copies it.

`a_drain_that_moves_volumes_reads_back_as_a_timeline` runs the whole story
through the real routes. It drains with `move_volumes`, lets the leader's
own tick functions pick the target and request the move, then plays the two
nodes: it puts their reports where `POST /v1/moves/report` puts them and
runs the leader's move round until the move completes. The snapshot is the
table in the manual. The test also checks the order that matters most:
`drained` never comes before `completed`. The cluster test from the moves
section, `draining_with_move_volumes_carries_every_acknowledged_write`, now
reads the same events from three real nodes after its volume has moved, and
checks that `wtf` never called the moving replica blocked.

### The tombstone nobody removes

Teaching `relish wtf` to leave tombstones out of `volume-orphaned` fixed bad
advice, and left a hole
([#3189](https://github.com/reliaburger/reliaburger/issues/3189)). A
tombstone inside its retention day needs no warning: its node removes it. But
what about one whose move was released, or needs recovery? Its node keeps it
until someone removes it, and it may be the last good copy of the data.
`relish drain status` named it, and so did `wtf`, but only while the node was
draining. Uncordon the node, or release a move nobody drained for, and `wtf`
went back to `0 warning` with the only good copy sitting on a disk someone
might wipe.

Who knows that a move didn't complete? The node's ledger does, but the
ledger isn't served anywhere, and a new field on what a node reports about
its volumes would have been a wire change. The council knows too, and
`GET /v1/moves` already serves it. Can we trust that list, when it keeps only
the last 50 finished moves? For these two outcomes, yes: a move that needs
recovery is never dropped, and a released move that carried volumes stays
until a later move of its replica supersedes it. So the collector
(`collect_move_tombstones` in `src/relish/wtf/collect.rs`) takes each node's
volumes, reads the move's id and epoch back out of every tombstone's name
with `TombstoneName::parse`, and keeps the ones whose record says `released`
or `recovery-required`. The record must match the tombstone's node, app and
epoch as well as its id. A data directory that came from another cluster can
hold a tombstone called `m4`, and this cluster's `m4` is some other move.

What it can't see, it doesn't guess. A tombstone whose record has left the
list, or one the node renamed and crashed before writing down, gets no
warning: nothing `relish` can read says whether its move completed. The
manual says so, and says to look at `relish volumes` before wiping a node
that was ever a move's source. If the list of moves can't be read at all and
a node holds a tombstone, the check is `UNKNOWN` and names the tombstone,
which is the honest answer.

The finding is `move-tombstone-kept`, one per tombstone, and its words are
built in one function, like the drain's. It opens by taking the observation
apart:

```rust
let MoveTombstoneObservation {
    node_id: node,
    namespace,
    app,
    ordinal,
    path,
    move_id: id,
    target,
    ..
} = tombstone;
```

That's a destructuring `let`. The left side is a pattern shaped like the
struct: `namespace` binds the field of that name, `node_id: node` binds the
field `node_id` to a new name, `node`, and `..` says "and I don't care about
the rest". `tombstone` is a reference, so every name is a reference too, and
nothing is copied. Go would need seven assignments for this. The reward is
`format!` strings that read like the sentence they print:

```rust
title: format!(
    "volume {path} of {namespace}/{app} on node {node} may be the last good copy of \
     replica {ordinal}: move {id} {ended} ({size})"
),
```

The suggestion ends with the `relish volumes delete` command, and is careful
about the order: keep the node's disk as it is until you've checked the
replica has its data, and only then, if nothing needs the old copy, remove
it. For a move that needs recovery it gives the move's own way on first
(`relish move resolve`), in the words `drain-move-unfinished` uses.

Our first version said "until the replica runs healthy", and a review caught
it. What does healthy prove about the data? Nothing: an empty database is
healthy. Stop the app, run `relish volumes delete` on the target and start it
again, or lose the target altogether, and the replica comes up on an empty
volume, passes its health check, and `wtf` would have told you to remove the
last good copy. Nothing in `relish` can read a volume and say whether the
data in it is the right data, so the finding doesn't pretend to. It says a
replica can run healthy on an empty volume, and asks you to look. The drain's
"don't wipe" line and `drain-move-released` had the same fault and got the
same words.

Not every tombstone comes from a cold move, either. A failover sets the
source's old copy aside, and a restore sets aside the volume's old home. The
observation carries the move's `mode`, and the details line says which it
was. How do we know? Two sources, and neither is enough
alone. The node's ledger marks a failover's tombstone (that's what makes the
node keep it), and `GET /v1/volumes` serves the mark, but it's `None` until
the node has read its ledger. The council's record has the mode, and only it
tells a restore from a cold move. So the collector calls it a failover if
either says so:

```rust
let mode = match volume.tombstone {
    Some(TombstoneOrigin::Failover) => MoveMode::Failover,
    Some(TombstoneOrigin::Move) | None => record.mode,
};
```

`A | B` in a pattern means "either", so the second arm covers a ledger that
says `Move` and one that says nothing. A failover's tombstone may hold writes
the standby never received, so its finding adds a line about them, and its
suggestion asks you to copy them out before you remove anything.

We gave a restore the cold move's words at first, and the review caught that
too. A cold move carries the data itself, so its old copy holds nothing the
new one lacks. A restore starts the replica from an archive, and whatever was
written after the archive was taken is only in the old copy. That's the
failover's problem with a different cause, so a restore gets the same extra
line and the same extra condition, worded for an archive: "writes newer than
the archive". One `match` on the mode picks the words, and a cold move's arm
is `None`, so `a_cold_moves_tombstone_asks_for_no_writes_to_be_copied_out`
can check it says neither.

Now, a draining node with a released move would get two warnings about one
tombstone. Which should win? The drain's. `drain-move-released` says "don't
wipe node-3 yet", which is the thing to know when someone is about to do
maintenance on it, and it's the sentence `relish drain status` prints. So
`check_move_tombstones` skips a tombstone whose node's drain lists its move
as released or as needing recovery, and
`a_tombstone_its_nodes_drain_already_names_is_reported_once_by_the_drain`
checks both, plus a third tombstone on the same node that the drain doesn't
name and `wtf` still reports.

The other thing a move can leave is on the target: a staged copy no move
owes any more, set aside as `<volume>.move-orphan-<id>`. Nothing ever
removes that by itself, so `orphaned` is the right state for it. The reason
was wrong, though: "prod/db no longer declares /data.move-orphan-m4" is true
of a name no app would ever declare, and hides where the copy came from. A
second small parser, `MoveOrphanName::parse`, reads the volume and the move
out of the path, and the line now says a move was bringing the copy to this
node, that nothing removes it, and that it may be incomplete. `relish wtf`
prints the same line as the first detail of its `volume-orphaned` warning,
because it takes the reason from `classify` and never writes its own.
