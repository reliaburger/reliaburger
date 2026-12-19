# Moving Day

Every appliance node reboots once a week. That's the deal 0.3.0 made: the OS
updates itself, and an update needs a reboot. A replicated web app shrugs it
off, mostly. A PostgreSQL with a managed volume doesn't. Its data lives on
one node's disk, so the scheduler pins it there ([chapter 2](02-finding-friends.md)),
and when that node goes down for its reboot, the database goes down with it.

So 0.4.1 teaches the cluster to **move** a replica: stop it on one node,
carry its data to another, and start it there. It sounds like a copy and a
restart. It isn't, and this chapter is about why. The hard part isn't
carrying the bytes. It's making sure that, whatever goes wrong halfway, the
cluster never ends up with two copies of the database running at once, each
taking writes, or with none of them knowing which copy is the real one.

We built it in steps, and this chapter grows with them. The first step,
which is all of this chapter so far, carries no data at all: it moves
replicas that have no volumes, and builds the machinery every later step
leans on. It's also the step that could have killed the feature. The plan
called it a go or no-go: if we couldn't show that at most one copy ever runs,
0.4.1 would ship drain alone.

## Two copies is the failure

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

## A move is a record in the council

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

## Epochs and fences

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

## Deciding things purely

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

## Proving it, as far as tests prove things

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

How do we know the test isn't passing because it can't fail? Two ways. A
plain test runs a quiet cluster and checks that a move completes, and another
checks that across 400 seeds the model reaches all three outcomes. And while
writing it we broke the code on purpose. A leader that advanced to
`SourceFenced` without waiting for the source's report failed within a few
steps ("activation of m1 committed before the source fenced epoch 0"), and so
did a fence that allowed every epoch. A model that can't catch a broken
fence isn't evidence of anything.

S12 said yes. That's the go.

## Keeping the scheduler out of the way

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

## Wiring it into a running node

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

## What the council refuses

A move is admitted in the state machine, against desired state, so every
node reaches the same verdict. It's refused, with a reason, when the app
doesn't exist, when the ordinal isn't on the named source, when source and
target are the same node, when the target is retired, for daemon sets, for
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
target would start a version the source never ran. One seam waits on work
running beside this: the cordon record (#2106) will refuse a cordoned
target.

The design doc, [`docs/design/moves.md`](../design/moves.md), keeps the full
table of phases and who moves each one.
