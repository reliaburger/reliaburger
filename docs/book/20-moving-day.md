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
waits, and says why: `HomeWait::Cordoned`, "it is cordoned".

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
`DeployConfig::from_spec`, not from `DeployConfig::for_app`, which the rest
of the scheduler uses. `for_app` gives a host app with a port a
`max_unavailable` of at least 1: its new instance can't bind the port beside
the old one on the same node, so its rollout must stop first. A drain's
replacement starts on another node, where the port is free, so that reason
doesn't apply, and borrowing the floor would let a one-replica host app go
dark during a drain.

The rule itself is a small pure function, `drain::releasable`, which the
scheduling pass calls through `retained_leaving`:

```rust
pub fn releasable(
    leaving: &[Leaving],
    serving_staying: usize,
    floor: usize,
    must_keep: usize,
) -> BTreeSet<u32> {
    let mut order: Vec<Leaving> = leaving.to_vec();
    order.sort_by_key(|leaving| (leaving.serving, std::cmp::Reverse(leaving.ordinal)));
    let mut serving =
        serving_staying + leaving.iter().filter(|leaving| leaving.serving).count();
    let may_stop = leaving.len().saturating_sub(must_keep);
    let mut released = BTreeSet::new();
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
        released.insert(candidate.ordinal);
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

Here's how one replica moves, pass by pass, with `max_unavailable = 0`:

1. The drain starts. The pass keeps the replica on node-2, places its
   replacement on node-3, and commits both. The app has two placements for a
   moment, one more than it asked for.
2. Node-3 starts the replacement. Until it reports `Healthy`, releasing the
   old one would leave nothing serving, so the pass changes nothing and
   commits nothing (it doesn't grow the Raft log with the same placements).
3. The replacement serves. The next pass drops the old replica, and node-2's
   agent stops it the usual way, with its stop hook.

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

`--force` changes that for the blocked ones. A forced replica fails `keeps`,
and the app's replica target drops by one for every forced stop recorded
against it (`forced_stop_count`). Without that second part, the pass would
see a volume app short of a replica and start one on another node, on an
empty volume, which is the opposite of "leaves its data in place". When the
drain ends, the target comes back, and a single-replica volume app goes home
through the same `VolumeHome` path a stopped app takes.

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
for one that finished in it. What it never does is say something twice. We
chose silence over repetition because a second "drained" an hour later would
send someone looking for a second drain. The requests are in the durable
audit log either way, and `relish drain status` always says where a drain
stands now.

We record the end from the record disappearing, not from the request that
removes it. Today that's `relish uncordon`. An OS rollout that owns its
drains (#661) will end them by itself, and the observer won't need to know.
For the same reason the event says "ended", and leaves "by whom" to the
audit line next to it.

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

#### Decisions, with rules

Some of what a drain does is a decision about one app, and chapter 19 gave
decisions a shape: an event whose `details` carry a `rule` from the catalogue
in `src/bun/decisions.rs`, plus the evidence. A drain makes three.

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

What isn't there yet is a move (#657). When a volume app moves cold, it'll
record `move` events beside these, with the same `change` detail, and
`placement.move_*` rules next to the `placement.drain_*` ones.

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
with one rule that took a second look to get right. A count stands only while
it answers the *last* call sent to that node. A call may tell a node about
chunks it hasn't started yet, so an older answer can be too low, and from the
moment a call goes out the node's count is unknown until it answers. Unknown
is `awaiting_report`, never zero. A leader with nothing to tell a node used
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

**One budget for every rollout.** The plan has the drain spend the same
cluster-wide surge and unavailable budget as deploys, so a drain and a deploy
can't both take an app down at once (#1776). That budget isn't in yet, so the
drain spends each app's own deploy budget. The cost is real: a rolling
deploy of an app while one of its replicas moves off a drained node spends
its `max_unavailable` too, so the app can have up to twice its budget down
at once. With the default budget of 0 that's still nothing, and the manual
says to avoid deploying an app while it moves. A `TODO(#1776)` at the drain's
floor in `retained_leaving` marks where the shared budget goes. It also surges every leaving
replica at once rather than `max_surge` at a time: a node rarely holds more
than one or two of an app's replicas, and the spare room is checked by the
scheduler like any placement.

**Ending a drain but keeping the cordon.** `relish uncordon` does both or
neither, in one entry. See "Ending a drain in one entry" above.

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
runs and takes chunks back from each. `a_nodes_live_chunk_count_is_unknown_until_it_answers_the_last_call`
pins the leader's rule, and a snapshot pins what `relish drain status` prints
for three runs. The state
machine's tests write `DrainStart` and `Uncordon` and check the mark moves
with them (one `Uncordon` clears the operator's mark and the drain together,
ends a drain that had no operator mark, and leaves an upgrade's mark and
another node's drain alone), the refusals, the forced stops and the snapshot. The API tests
check an admin can cordon, drain and uncordon and a deployer can't; the
task-array leader's test checks a drained node gives back a bulk array's
chunks.

`draining_one_node_of_three_moves_its_replica_and_uncordoning_takes_work_again`
in `tests/cluster_failover.rs` does the whole thing on three real nodes: a
three-replica app, one node drained, the committed placements sampled every
200 ms and never fewer than three, a surge seen, the node drained and still
cordoned (a new daemon set skips it), and then uncordoned (the daemon set
reaches it). It reads the status as the leader's API does, from the drained
node's report too.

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
