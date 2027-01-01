# When a Node Dies

The PostgreSQL on node-3 was doing fine until somebody tripped over node-3's
power lead. Now what?

Until 0.4.2 the answer was "wait". The scheduler kept the app placed on
node-3, because that's where its data was, and `relish wtf` called it
critical until node-3 came back. Chapter 20 took the planned half of the
problem away: a drain carries a volume to another node before you switch the
first one off. But nobody drains a node before a power cut.

So 0.4.2 keeps a second copy. A standby node holds a recent copy of the
volume, a few minutes old at most, and when the home node dies the app starts
there. You lose the writes since the last copy, and you said in advance how
many minutes of them you could afford to lose.

That's the easy part. The hard part is the question Kubernetes answers with a
human: how do you know node-3 is really gone?

## The node that isn't dead

From the leader's seat, a powered-off node and a node behind a broken switch
look exactly the same. Gossip stops hearing from both. One of them is
harmless. The other is still running PostgreSQL, and any client on its side
of the break is still writing to it. Start a second PostgreSQL on the
standby, and you have two databases accepting writes that will never be
reconciled. That's split brain, and it's the one failure a standby must
never cause, since the whole point was to *lose less* data.

It gets worse. Bun runs the gossip. If Bun crashes on node-3, gossip says
node-3 is dead, while the container Bun started carries on, because the
workload owner (Chapter 1) keeps containers running through a Bun crash on
purpose. So "dead in gossip" doesn't even mean "the machine is off". It can
mean "the one process that would have stopped the app is the one that died".

What do other systems do? Kubernetes doesn't move a StatefulSet's pod off an
unreachable node until a person deletes the pod or taints the node
`out-of-service`. Pacemaker clusters use STONITH, "shoot the other node in
the head": cut its power through a smart PDU or IPMI before taking over.
Both work. One needs a human at 3 a.m., the other needs hardware most VPS
users can't buy.

We used neither. The old home fences *itself*.

## A lease the old home keeps for itself

Here's the deal the home node strikes with the leader. Every 10 seconds, its
Bun asks the leader to renew a **writer lease** for each standby-protected
app. Each answer lets the home run the app for 60 seconds, counted from when
Bun *sent* the request. If the answers stop, the home stops the app before
the 60 seconds are up, whatever else is going on. And the leader won't start
the standby until it has heard nothing from the home for 60 seconds plus a
20-second margin.

The home stops before the leader starts. Neither has to trust the other's
clock to know it.

We've seen this shape twice before, both in Chapter 3. Onion's view lease
lets a node route with a cluster view only for a minute after the leader last
answered it, and the leader waits longer than that before reusing an address
the node might still route to. And the failover address of 0.4.0 lives on a
5-second lease, which the kernel enforces when Bun can't. The writer lease is
the same idea pointed at a database. Three details make it hold.

**The workload owner enforces it, not Bun.** The owner is the small process
that holds a container's kernel identity and outlives Bun. It holds the
lease's expiry, and checks it whether Bun is alive or not. Ten seconds before
expiry it stops the app; if it ever finds the lease already past, it kills
it. A lease only Bun enforced would be useless in exactly the case we
started with, a dead Bun and a live container.

**The lease counts from the send, on the home's own clock.** The leader
answers some time after Bun asked, and the answer arrives some time after
that. If the lease ran from the answer's arrival, a reply stuck in a queue
for two minutes could land after the leader had already given up on the
home, and start the old PostgreSQL again. Counting from the send means a
late answer only ever confirms a lease that's already over.

The clock matters too. Rust's `std::time::Instant` is a monotonic clock:
it never jumps backwards when NTP corrects the time, unlike
`std::time::SystemTime`, which is the wall clock and can. Go's `time.Now()`
carries both readings and uses the monotonic one for subtraction; Python
makes you choose between `time.time()` and `time.monotonic()`. Rust makes
you choose by type, so you can't subtract a wall-clock time from a monotonic
one by accident: they don't share a type, and the compiler won't let you mix
them.

For a lease, even `Instant` isn't quite enough. On Linux it reads
`CLOCK_MONOTONIC`, which stops while the machine is suspended, so a laptop
VM that sleeps through its lease would wake up believing it still had time.
The lease uses `CLOCK_BOOTTIME` instead, which keeps counting through a
suspend. `onion::lease::boot_clock_ns` already reads it, for the eBPF hook
that enforces the view lease, and a writer lease reads the same clock.

**The lease dies with the boot.** It lives in memory, never on disk. A node
that loses power and comes back has a new boot clock that starts near zero,
and Bun reads its placement checkpoint before it has heard anyone. The
checkpoint says "you run PostgreSQL". Without a lease granted since this
boot, Bun waits. Write the old expiry to disk and read it back against the
new clock, and the expiry looks hours away: the old home would start
PostgreSQL beside the standby. That's not hypothetical. The model below
found it.

The leader's side has one more rule. It answers a renewal only after proving
it still leads: a heartbeat round to the council that starts after the
request arrived, the same `SharedProof` (`src/council/proof.rs`) the job and
upgrade handlers wait on. Why? A leader cut off in a minority with node-3
still believes it leads for a while. Without the proof, it would keep
renewing node-3's lease from the wrong side of the partition, while the
majority elected a new leader and failed over.

## How much margin?

Clocks don't run at quite the same rate. A cheap crystal drifts by tens of
parts per million, and NTP slews a clock by at most 500 ppm while it corrects
it. Suppose the home's clock runs slow and the leader's runs fast. The home
thinks less time has passed than really has, so its 60 seconds last longer in
real time; the leader thinks more has passed, so its 80 seconds are over
sooner. How far apart can the two clocks be before the leader's wait ends
before the home's lease?

If every clock is within a fraction ρ of true time, the home's lease runs out
at most `60 / (1 − ρ)` real seconds after it sent the renewal. The leader
served that renewal later, and waits at least `80 / (1 + ρ)`. Solve for the
margin and you get:

```text
margin ≥ lease × 2ρ / (1 − ρ)
```

At 1% drift, far worse than any real clock, a 60-second lease needs 1.2
seconds of margin. Our 20 seconds covers clocks up to a seventh apart. So the
margin isn't really there for drift. We kept Onion's 20 seconds because the
leader's 80-second wait hides inside the two minutes `failover_after` waits
anyway, so a bigger margin costs nothing.

## Proving it with a model

Spike F1 was the go or no-go for automatic failover: if no lease held with
Bun dead, failover would have been operator-confirmed only. Like S12 in
Chapter 20, it's a property test: `src/moves/lease_model_tests.rs`.

The model is three nodes, one app, and time in 100 ms steps. Each node has
its own clock running at its own rate, kept as microseconds multiplied by a
million so a rate in parts per million adds up exactly, with no
floating-point rounding to argue about. (The failover address has a model
of the same kind, `src/address/model_tests.rs`.) The test throws at it
everything the plan listed: Bun crashes, partitions, zombies (cut off, Bun
dead, container running), leader changes, power cuts, nodes that reboot into
a partition and read their checkpoint, messages delayed by up to two minutes,
and clocks at the extremes of the drift bound. After every step it checks that no two
nodes run the app, that no node runs it past its own lease, and that when a
failover commits, the old home's lease is over by its own clock. Then the
faults stop, and the app has to end up running on exactly one node.

The pieces the product uses are small pure functions:
`WriterLease::grant` and `WriterLease::allows` for the lease,
`should_fail_over` for the leader, and `required_margin` for the bound.
Pure functions again, as in Chapter 20, because a function of its inputs is
one you can run a hundred thousand times with made-up clocks. They started
life inside the model; the next section moves them into the product and
points the model at the product's copies.

The interesting tests are the ones that fail. The model has a switch for
each part of the design, and the tests turn each one off and expect a
violation: a lease only Bun enforces, a lease kept across a reboot, a
deposed leader that skips the proof, no margin with clocks 10% apart. Random
faults find every one of them within 256 runs. We also broke the code by hand,
five ways, and every one fails something.

The first version of the model wasn't so sharp, and how it fell short is
worth a paragraph. It let an owner that stopped the app *at* expiry, rather
than before it, pass every test, because the model's kill took no time at
all. Its partitions re-shuffled every 40 seconds or so, too briefly to outlast
an 80-second wait, so a deposed leader never got the chance to do damage. And
it seeded its random generator with `seed | 1`, as S12's model does, which
quietly gave seeds 2k and 2k + 1 the same run: half of every proptest was a
repeat. A model that can't catch a broken design isn't evidence of anything,
so each of those got fixed, and now a kill takes a step, a partition lasts
until it heals, and the seed goes through splitmix64 first. A lease that
counts from the answer's arrival is still hard for random faults to find, so
it has a directed test of its own: a grant held up 150 seconds, landing the
instant the old home reconnects.

And the bound is tight. With the home's clock as slow and the leader's as
fast as the drift allows, a 1 ms step and no message delay, the required
margin keeps the leases apart, and 10 ms less doesn't, at every drift from
0.1% to 20%.

F1 said yes. That's the go.

## The lease in the product

The spike's model proved a design. Group 4's first job was to build that
design into four places that already existed: the workload owner, Bun, the
leader and the placement reconciler. The pure pieces live in
`src/moves/writer_lease.rs`, and each of the four calls them.

### The owner: a lease on the command line

The workload owner is a `bun __process-owner` process that Bun starts for
every workload, once, and that runs until the workload has gone. Chapter 1
built it, and every command runc runs starts under one, the long-lived
`runc run` launcher included, so the same code fences a host process and a
container. The owner gets its lease the moment
it starts, as an argument:

```text
bun __process-owner --directory ... --generation ... --writer-lease-ns 81234567890123
```

Why not in its record, `owner.json`, with everything else it starts from?
Because that file is on disk, and the lease must not be. The record does
carry one new flag, `writer_lease: true` in the workload's `OciSpec`, which
says "this workload runs under a lease". A flag is safe to keep on disk: it
says what kind of workload this is, not how long it may run. An owner whose
spec carries the flag and that got no lease refuses to start the workload at
all. It marks the launch cancelled and exits, and no user code ever runs.

Once running, the owner asks one question on every turn of its loop:

```rust
pub fn verdict(&self, now_ns: u64) -> OwnerVerdict {
    let kill_at = self.expires_ns.saturating_sub(nanos(KILL_BUDGET));
    let stop_at = self.expires_ns.saturating_sub(nanos(STOP_BUDGET));
    if now_ns >= kill_at {
        OwnerVerdict::Kill
    } else if now_ns >= stop_at {
        OwnerVerdict::Stop { kill_at_ns: kill_at }
    } else {
        OwnerVerdict::Run {
            look_by_ns: stop_at.min(now_ns.saturating_add(nanos(OWNER_CHECK_EVERY))),
        }
    }
}
```

Ten seconds before expiry the owner sends the app its stop signal; five
seconds before, it sends SIGKILL to whatever is left. `saturating_sub` is
Rust's subtraction that stops at zero instead of wrapping round: in C,
`3 - 10` on an unsigned type is a number near four billion billion, and a
lease that started near zero would look like it had years to run. Rust
panics on that overflow in a debug build, and a lease check that panics is
no better, so the code says what it means instead.

`OwnerVerdict` is an enum whose variants carry data. `Stop` carries the time
to kill at, and `Run` the time to look again. Go would return a struct with
a kind field and some fields that mean nothing for some kinds; in Rust, a
`Run` simply has no `kill_at_ns` to misread, and a `match` that forgets the
`Kill` case doesn't compile.

The owner sleeps between turns, waiting for a client or its child, so
`look_by_ns` caps the sleep. It's never more than a second, for a subtle
reason: the sleep is measured on `CLOCK_MONOTONIC`, which stops during a
suspend, and the lease on `CLOCK_BOOTTIME`, which doesn't. A machine that
suspended with 50 seconds left on a sleep would otherwise wake and sleep out
the rest of it, lease or no lease.

Bun reaches a running owner over its control socket, the one `relish exec`
already uses. Two new requests join `status`, `exec` and `terminate`:
`lease`, which extends the expiry and never shortens it, and `revoke`, which
ends it at once, for good. The owner refuses both for a workload that started
without a lease. That one is deliberate: a lease that could begin after the
start would let the leader count a home as fenced at a time when its owner
was still running it unfenced. It's also why declaring a standby on a
running app rolls each of its replicas once: the replica that was running
had no lease, and the one that replaces it starts under one.

An extension names its epoch as well as its expiry, and the owner takes only
its own. A replica's ownership epoch moves when a move or a failover hands it
to a node, so two instances of one replica on one node (one being replaced,
one replacing it) never take each other's lease. The owner learns its epoch
the same way it learns its expiry, from its command line:
`--writer-lease-epoch` beside `--writer-lease-ns`.

What if the owner itself dies? It's small and it raises its workload's OOM
score above its own, but the kernel can still kill it, and then nothing would
stop the workload before its lease ran out. So on Linux the owner arms a
*parent-death signal* for a leased workload, `prctl(PR_SET_PDEATHSIG,
SIGKILL)`, in the forked gate just before `exec`: when the owner dies, the
kernel kills the workload. It runs in the narrow window between `fork` and
`exec`, so Rust makes us say `unsafe`: only async-signal-safe calls are
allowed there, and the compiler can't check which calls those are.

That covers a host process, and nothing else. For a container the owner's
child is `runc run`, not the container: the signal kills runc, and the
container's init, which runc reparents to whoever is left, carries on. A
test showed it (#3269): SIGKILL the owner of a leased container with Bun
gone, and ten seconds later the container's shell was still running.

We looked at three ways to close it. The container's own init could watch
the owner through a pidfd, but that means our code as PID 1 in every
image, which may not even have a libc to run it. The container could join
a PID namespace whose init dies with the owner, since the kernel kills a
whole namespace when its init goes; but runc records the PIDs it sees, and
from inside a namespace of its own it would record the wrong ones for every
later `runc kill`. The third uses what already holds every process a
container starts, whatever it forks: its cgroup.

So the owner forks a *guardian* before it starts a leased workload. The two
share a pipe, and only the owner holds the writing end:

```rust
let (guardian_end, owner_end) = nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC)?;
match unsafe { nix::unistd::fork() }? {
    nix::unistd::ForkResult::Child => {
        drop(owner_end);
        watch(guardian_end.as_raw_fd(), &kill_file, &oom_file)
    }
    nix::unistd::ForkResult::Parent { .. } => { /* keep owner_end */ }
}
```

The guardian reads from the pipe and waits. However the owner dies, by a
clean exit, a panic or SIGKILL, the kernel closes its descriptors, the read
returns end of file, and the guardian writes `1` to the container's
`cgroup.kill`, which SIGKILLs every process in the cgroup and below it.
`watch` returns `!`, Rust's *never* type: the compiler knows the child
branch never falls through into code that only the owner should run, and it
can't, since `watch` ends with `_exit`. `O_CLOEXEC` keeps the writing end
out of `runc` and everything it starts, or the container itself would hold
the pipe open. The guardian moves to a session of its own, so a signal to
the owner's process group doesn't reach it, closes every other descriptor
it inherited, so the owner's lock goes when the owner does, and asks the
OOM killer to take it last.

When the workload goes the ordinary way, the owner's retirement kills every
child it has before it publishes the workload as retired, the guardian
included. A guardian can't outlive its generation and kill the next one's
cgroup by mistake, which is the one thing a fence must never do to a
healthy app.

Review then asked who guards the guardian, and found three holes.

The guardian is a process too, and the owner wasn't watching it. Now the
owner, which is its parent, checks it on every turn of its loop, and forks
a new one the moment it's gone. If it can't, it ends the lease, and the
workload is killed rather than left to run unfenced.

The guardian also sat next to the owner, in the cgroup of Bun's systemd
unit. `KillMode=process` keeps the owners alive when Bun's unit stops, but
`systemctl kill`, an operator's `cgroup.kill` or `memory.oom.group` kill a
cgroup as a unit, owner and guardian together, and then the container runs
to the end of its lease. So the owner moves each guardian into the root
cgroup, which no unit's kill reaches, and refuses to start the workload if
it can't. The test moves an owner into a cgroup of its own and kills that
cgroup: the container dies with it.

And the fence was silent when it couldn't work. On cgroup v1, or a kernel
before 5.14, there is no `cgroup.kill`; the guardian's write would fail and
it would exit, having fenced nothing. Now Bun checks the container's
`cgroup.kill` once the container is running, and refuses it, saying why, if
it's missing; the owner checks again on every turn. A rootless node gives
its containers no cgroup at all, so it refuses an app with a standby up
front, and the scheduler keeps such apps off it
(#3284; "What the lease can't promise" below says why we stopped there).

### An exec inside a leased container

The rehearsal of this release's exit test found that `relish exec` into an
app with a standby always failed, with nothing more than `exec command was
interrupted` (#3347). Every command, even `echo`.

An exec runs through the workload's owner, which starts a helper owner of
its own for the command. The helper's record began as a copy of the
workload's:

```rust
let mut launch = parent_record.launch.clone();
launch.spec.process.args = command.clone();
launch.spec.process.env.clear();
launch.spec.port_mapping = None;
```

`clone()` copies every field, and the code then overwrites the ones an
exec does differently. The writer lease flag wasn't one of them, so the
helper's record said it ran under a lease. Nothing gave it one: only the
workload's launcher holds the lease. The owner's own check, the one that
"holds even if Bun didn't", refused to start the command, marked the helper
cancelled and exited. The exec's answer only knew the command had produced
no exit code.

What should an exec under a lease be? An exec lives and dies with its
workload. Its command runs inside the container: `runc exec` puts it in the
container's cgroup and its process namespace. The workload's own fence
already covers it. When the lease runs out, the owner stops the container
and then cancels every exec it's running, and when the container's PID 1
dies, the kernel kills everything left in its namespace. When the owner
dies, the guardian empties the cgroup, the exec's command included. A
second lease for the helper would add nothing. A second guardian would
fence the same cgroup twice. So the fix is one line, `launch.spec.writer_lease
= false`, with the reason beside it, and two tests in each runtime: an exec
into a leased workload answers with its command's exit code, and an exec'd
command that ignores `SIGTERM` is gone before the lease is, whether the
lease ran out or the owner was killed.

The other half of the fix is the message. A helper that its owner refuses
is cancelled with no report from the gate, and the owner has written why to
the helper's log. The exec's answer now reads the last line of that log
and says `exec command never started: ...`, so the next refusal of this
kind names itself.

### Bun: a book, and a gate

Bun keeps its leases in a `LeaseBook`: for each standby-protected replica
the council places on this node, its ownership epoch and its lease. The
placement reconciler tells the book what's placed here after every poll, the
renewal loop applies the leader's answers, and a start of a protected
workload asks the book for an expiry to hand the owner.

That's three tasks sharing one map, and the book is a single value for the
whole process:

```rust
pub fn book() -> &'static LeaseBook {
    static BOOK: OnceLock<LeaseBook> = OnceLock::new();
    BOOK.get_or_init(LeaseBook::default)
}
```

`OnceLock` is the standard library's run-once cell, Go's `sync.Once` and the
value it guards in one type. The `'static` lifetime says the reference lives
as long as the program, so any task can keep it. Inside, the map sits behind
a `std::sync::Mutex`, not Tokio's. The project's rule is to use the
standard mutex only where nothing holds it across an `.await`, and every
method here takes the lock, changes one entry and returns. The guard
releases the lock when it goes out of scope, so there's no `unlock` to
forget.

A fresh Bun has an empty book, so it starts no protected workload until the
leader has both placed the replica here and granted its lease. That is the
F1 rule "never from a checkpoint alone", made structural: the checkpoint
isn't consulted at all. The reconciler holds a protected app back, with one
line in the journal ("waits for its writer lease"), until the renewal loop
has a grant. And the runtime's start asks the book again, so a restart after
a crash goes through the same gate.

The renewal loop runs on its own task, every 10 seconds, or every second
while a protected replica has no lease. It reads the boot clock *before* it
sends:

```rust
let sent_ns = boot_clock_ns();
let request = WriterRenewRequest { node_id: node_name.to_string(), replicas };
match link.renew(request).await {
    Some(answer) => book.apply(&answer, sent_ns),
    None => Vec::new(),
}
```

Swap those two lines and you have the spike's mutant m3, a lease that runs
from the answer's arrival. Each grant becomes an extension for the owners of
that replica's running instances. Only one kind of refusal becomes a
revocation, which kills at once: "this replica is failing over, or has". A
replica scaled in, rescheduled or moved by a planned move is refused too,
but the reconciler stops it with its full grace, as it always has, and the
lease nobody renews any more puts a bound on how long that takes. Killing a
database mid-write because the renewal happened to beat the placement poll by
a second would be a strange thing for a fence to do.

The race can go the other way too. Suppose the placement poll hears of the
failover first and takes the replica out of the book. The renewal loop would
stop asking for it, never hear "failed over", and the thawed home would stop
with its full grace, on a clock that didn't count the pause. So a replica
taken away while its lease still runs stays in the book, unplaced, for one
more renewal: nothing can start under it, but the leader's answer still
reaches its owner.

Whatever the refusal, the book drops its own copy of the lease, even when it
leaves the running replica alone. Otherwise a crash and restart a second
later would start the replica again under a lease the leader has just said
this node shouldn't hold. And a refusal can say something the placement poll
can't: that the council's epoch is now *lower* than the one the book holds.
That happens after `relish council recover --force`, or a restore from a
backup. The book ignores a lower epoch from the poll, since normally that
means a stale answer, so it follows the leader's refusal instead, and the
next renewal leases the replica at the epoch the council has now.

### The leader: memory per term, shared with the failover address

The leader answers `POST /v1/moves/writer-leases/renew` after a leadership
proof that starts after the request arrived, and grants each replica only to
the node the council places it on, at its epoch. Then it writes down when it
granted, in memory: the failover decision needs that, and only the leader
that granted knows it.

The failover address of 0.4.0 keeps exactly this memory for its holders, in
`AddressContacts`, and the spike recommended we not write a third copy (Onion's
`ConsumerContacts` is the first). So the part both need moved into
`src/council/term_contacts.rs`:

```rust
pub trait Answered {
    fn answered_at(&self) -> Instant;
}

pub struct TermContacts<K, V> {
    term: Option<u64>,
    leader_since: Option<Instant>,
    answered: BTreeMap<K, V>,
}
```

`TermContacts<K, V>` is generic: the address side keys it by node and stores
a node's whole report, the writer lease keys it by replica and stores just
the time. `Answered` is a trait, Rust's version of a Go interface, with one
difference that matters here: a type implements a trait on purpose, with an
`impl` block, instead of by having the right method names. The writer lease
stores a bare `Instant`, so this file implements `Answered` for the standard
library's `Instant` type, which Rust allows because the trait is ours. The
methods of `TermContacts` are only available where `K: Ord, V: Answered`;
the compiler checks that bound where the code is written, not when someone
first calls it with the wrong type, which is what Python duck typing would
give you.

The rule it enforces is the one from Chapter 3: a new term forgets every
contact and counts silence from the takeover, so a new leader can fail over
later than a leader with full memory would, never sooner. The flip side is
that leaders changing faster than every 80 seconds delay a failover, since
each one starts counting again. That's safe, and it goes next to the
downtime bound `relish inspect` shows.

On top, `WriterContacts` keeps the failovers it's committing, and refuses
renewals of those replicas until the outcome is known. A refusal of that
kind revokes the home's lease, so a failover that then fails to commit has
still stopped the app. We accept that: it's the safe side, and a home whose
renewals the leader couldn't answer for 80 seconds was in trouble anyway.

Review caught an ordering bug here before anything used it. The first
version of the handler read the placement, then took the contacts lock and
granted. A failover that committed between the two would leave the handler
granting the old home, from a placement that was no longer true, a lease a
minute past the failover. Now the placement is read *under* the lock, by
`renew_locked`, and a failover holds the same lock from its start to its
end:

```rust
let mut contacts = contacts.lock().await;
contacts.observe_term(term, Instant::now());
let views = read().await;
```

`read` is a closure that returns a future, so `renew_locked` takes it as two
type parameters, `F: FnOnce() -> Fut` and `Fut: Future<Output = ...>`.
Holding a Tokio mutex across that `.await` is allowed (the standard
library's must never be, because its guard blocks a whole thread), and
here it's the point.
The failover's side is `try_begin_failover`, which checks the silence and
starts refusing in one call, under the lock. Part (b) must then write the
failover, wait until this node has applied it, and only then call
`finish_failover`. Two tests interleave the two both ways: a failover that
arrives while a renewal is reading waits, then finds the home just renewed;
a renewal that queues behind a failover reads the placement it committed and
is told "failed over".

### A council that comes back from a backup

Counting from the takeover protects a new leader from silences it didn't
see. It doesn't protect it from *grants* it didn't see, and one kind of
leader can't see them at all: the first leader of a council that
`relish council recover` rebuilt, from a backup or with `--force` (#3285).
Recovery throws away the lost council's Raft history. If that council failed
an app over after the backup was taken, the restored state still places the
app on its old home, and the node that council promoted is still running
it, under a lease the restored state knows nothing about. Grant the old
home a lease at once and there are two writers for up to a minute.

The count of how long gossip has called a home dead works the same way, and
we got its reset wrong at first. Each round starts by asking the followers to
confirm that this node leads. Any "no" cleared the count, and followers that
merely answer late are a "no" too, so one slow round made the leader wait its
two minutes again (#3440). The question to ask is whether this node may have
stopped leading in between, and Raft already answers it: nobody loses the lead
and wins it back in the same term. So `HomeWatch::begin_round` clears the
counts when the term changes. A round whose proof fails still
decides nothing, but it does look at gossip, so a home that came back
meanwhile starts from zero if it dies again.

The term alone isn't enough, as a review of that fix showed. Put the home and
its standby on one power strip, and the leader elsewhere. When the strip loses
power for three minutes, nobody is left to stand for election, so the term
stays the same while the leader counts well past its two minutes. Power comes
back, the standby boots a few seconds before the home, and the leader has its
quorum again: it would fail over at once, and throw away writes that were
about to come back with the home. So a leader whose last proof is more than 30
seconds old (`PROOF_GAP`) counts from zero again. It couldn't have failed
anything over in that time anyway.

The fix is the same wait a failover makes. Every recovery records itself
in the restored state, in `enter_recovery_epoch`, which both recovery paths
already call:

```rust
self.recovered_council = Some(crate::moves::writer_lease::RecoveredCouncil {
    recovery_epoch: self.recovery_epoch,
    at_unix_ms: /* the wall clock, for people to read */,
});
```

While that's there, the leader refuses every grant until it has led for a
lease plus the margin, 80 seconds, measured from `leader_since`, the same
takeover instant `TermContacts` already keeps for silences:

```rust
pub fn recovery_hold(&self, recovered: Option<&RecoveredCouncil>, now: Instant)
    -> Option<Duration> {
    recovered?;
    let Some(since) = self.granted.leader_since() else {
        return Some(RECOVERY_GRANT_HOLD);
    };
    let held = now.saturating_duration_since(since);
    (held < RECOVERY_GRANT_HOLD).then(|| RECOVERY_GRANT_HOLD - held)
}
```

`recovered?` is the `?` operator on an `Option` instead of a `Result`: if
`recovered` is `None`, the function returns `None` there and then. And
`bool::then` turns a condition into an `Option`, running the closure only
when it's true. Neither clock is the wall clock, which can jump: the
recovery time is kept only so a person can read it.

The refusal, `RecoveryHold`, says how long is left and doesn't revoke. The
old home's lease just runs out, and its owner stops the app as it would
for any unrenewed lease. A replica that would have been refused anyway is
refused for that reason, so a failover's "you've been failed over" still
reaches its old home and still kills.

Once a leader has held for the whole 80 seconds, the next renewal tells the
handler, and it writes `RecoveryGrantHoldServed` to clear the record. Until
that's committed, every new leader holds again from its own takeover: it
can't know how long its predecessor held. That's the same trade as the
silence rule, waiting longer and never less. The write names the recovery
epoch it's for, so one left over from an older recovery clears nothing.

Each leader asks for that write once: `WriterContacts` remembers it asked,
and forgets on a new term or when the write fails, so a busy cluster
doesn't send one per renewal until the first commits.

The cost is that every app with a standby stops for a while after any
recovery, even one where nothing failed over: for the hold, then for its
own start. A recovery is rare and already an outage, so that's an easy
price for never having two writers.

The hold has one assumption, and review found where it breaks: it assumes
the lost council has stopped. `recover --force` on one side of a partition
leaves the old majority alive on the other, still renewing the node it
promoted. Waiting doesn't help there, because those leases never run out.

### Two councils at once

So now there are two councils, both with a quorum, both sure they lead. Can
a node tell them apart? It can, because the recovery already numbered them.
`enter_recovery_epoch` bumps `DesiredState::recovery_epoch` on every
recovery, and the move fence and the gossip leader hints already use it to
tell councils apart. The old council is at the epoch it had; the recovered one is
one higher. All we have to do is put the number on the wire (#3294).

Every answer names the leader's epoch, and every renewal names the newest
the node has heard:

```rust
pub struct WriterRenewRequest {
    pub node_id: String,
    pub replicas: Vec<ReplicaGrant>,
    pub recovery_epoch: u64,
}
```

Epoch 0 is a council no recovery started. The field is required: a node
from before this change can't join anyway, since 0.4.2's protocol bump
keeps it out, and a default would only hide a renewal that forgot it.

Three rules use the number, one per party:

- **Bun's `LeaseBook`** remembers the newest epoch it has had an answer
  from, and ignores every answer from an older one, grants and refusals
  alike. It doesn't revoke the old council's lease: it simply stops
  extending it, so the lease runs out on its own.
- **The workload owner** remembers the newest epoch it has taken an
  extension from, starting with the lease it was launched under, and
  refuses one from an older council. The owner outlives Bun, so a running
  app keeps the rule through a Bun restart. That's condition 1 of the
  spike again: the part that must hold is the part that survives.
- **The old leader** refuses every replica in a renewal that names a newer
  epoch than its own, with `OlderCouncil`, and records nothing. The node
  would ignore its grant anyway. The refusal is there so the old council's
  own logs say what happened, and so it doesn't count that node as served.

The book holds the two locks in one order, the epoch first and then the
entries, for the whole of `apply`:

```rust
pub fn apply(&self, answer: &WriterRenewAnswer, sent_ns: u64) -> Vec<LeasePush> {
    let mut newest = self.recovery_epoch_lock();
    if answer.recovery_epoch < *newest {
        return Vec::new();
    }
    *newest = answer.recovery_epoch;
    // ... grants and refusals, as before
}
```

`self.recovery_epoch_lock()` returns a `MutexGuard<'_, u64>`, and `*newest`
reads or writes the number through it. The guard lives until the end of the
function, so no other answer can raise the epoch between the check and the
grants. It's a `std::sync::Mutex`, not tokio's: `apply` never awaits, and
the book is shared by synchronous code in the runtime too.

Why ignore the old council's refusals as well as its grants? Because a
recovered council placed the app somewhere, and that's now the truth. If the
old council failed the app over and says "you've been failed over", the
revocation would kill an app the recovered council placed here, and go on
killing it at every renewal for as long as the partition lasts.

A property test, `a_node_never_holds_an_old_councils_grant_after_the_new_ones`,
drives both councils' real `answer_renewal` against one node's real
`LeaseBook` and `OwnerLease`, with answers delayed and reordered, the old
council failing the app over, the new one's hold ending, and Bun
restarting. It checks three things after every answer: the book never takes
an old grant once it has seen the new council, the owner never extends by
one once it has taken a newer grant, and the old council never grants a
node that names the new one. Switch off the owner's check and the test
finds the Bun restart that breaks it.

### Surviving a Bun restart

The book lives in Bun's memory, and the first version stopped there. The
owner covers a running app, but what about one that isn't running yet? A
Bun that restarts on a node reaching both councils starts with an empty
book, asks whoever leads, and if the old council answers first, it grants
a lease the restarted Bun happily starts an app under (#3313).

So the newest epoch goes on disk, in `writer-lease/recovery-epoch.json`
under the data directory, as `RecoveryEpochRecord`. Two details make it
right.

**It's per boot.** A lease never survives a reboot, so the epoch shouldn't
either: after a reboot, the node is as new as its leases. The record names
the kernel's boot identity (`current_boot_id`, the same one a process
owner's record carries: `/proc/sys/kernel/random/boot_id` on Linux,
`kern.bootsessionuuid` on macOS), and one from another boot loads as 0.

**It's written before it's acted on.** `renew_once` stores a newer epoch
before it applies the answer that brought it:

```rust
if let Some(record) = record
    && answer.recovery_epoch > book.recovery_epoch()
{
    let (record, epoch) = (record.clone(), answer.recovery_epoch);
    let stored = tokio::task::spawn_blocking(move || record.store(epoch)).await;
    if let Err(error) = stored.map_err(io::Error::other).and_then(|stored| stored) {
        // log it
        return Vec::new();
    }
}
book.apply(&answer, sent_ns)
```

`if let ... && ...` is a let chain, stable since Rust 1.88 in the 2024
edition: the pattern and the condition in one `if`. The store syncs the file and its directory, so
it's blocking I/O, and goes to `spawn_blocking`, which runs it on tokio's
thread pool for blocking work. `.await` on that gives a `Result` of the
task, wrapping the store's own `Result`; `map_err` and `and_then` flatten
the two. If the store fails, the answer is dropped, as if it never came.
Apply first and a crash between the two would bring Bun back with the old
epoch and a lease from the new council already in the owner's hands; the
owner would hold, but the book wouldn't.

Loading is the other end. `run_writer_lease_renewals` loads the record
before its first renewal, and if the file is there but can't be read, it
asks for no lease at all until it can. A corrupt file might hide a newer
epoch, and guessing 0 is the one guess that could make two writers.

What the epoch can't do is reach a node that never hears from the recovered
council. The node the old council promoted, cut off on the old side, keeps
writing under the old council's leases, and the recovered council will grant
the old home once its hold is over. Nothing in either council can stop
that; only stopping the old voters does. So the manual still says to stop
them, or cut them off from the workers, before `recover --force`. The epoch
closes the case where a node can reach both.

### The model runs the product

The model used to carry its own copies of the lease rules. Now it calls the
product's: `WriterLease::grant` and `allows`, `required_margin`,
`grant_decision` for the leader's answer, `WriterContacts` for its memory,
with each node's microsecond clock mapped onto an `Instant`, and
`should_fail_over`. A change to any of them runs through every fault the
spike threw at its own copies.

To check that the wiring catches something, we broke the product code four
ways, one at a time, and ran the model against each:

| The product code, broken | The model tests that fail |
|---|---|
| `should_fail_over` waits the lease alone, no margin | 4, both proptests among them |
| `WriterLease::allows` lets the app run until expiry, not 10 s before | 8, both proptests and five directed tests |
| `WriterContacts::silence` trusts a silence from before the takeover | 4, both proptests among them |
| `grant_decision` ignores the placement altogether | 4, both proptests among them |
| `grant_decision` ignores only the epoch | none |

The last line is worth a moment. The model's leader still refuses any node
the council doesn't place the app on, and with that check in place, a
renewal at a stale epoch from the right node never put two writers on the
data in any run. The epoch check stays anyway: a node's assignment can lag
the council's, and a lease at an old epoch should never be one Bun could
mistake for the current one. `the_leader_grants_only_the_placed_home_at_its_epoch`
is the test that holds it.

The fifth of the spike's mutants, a lease counted from the answer's arrival,
lives in the renewal loop, which the model doesn't run. Its unit test,
`a_grant_runs_from_before_the_send`, reads the boot clock either side of a
renewal and checks the expiry falls in between.

## A paused VM's clock

The spike left one question open
([#3251](https://github.com/reliaburger/reliaburger/issues/3251)): does a
guest's `CLOCK_BOOTTIME` count while its hypervisor has paused it? If it
doesn't, a home frozen past its lease wakes up believing it still has time.

So we measured. A small static C program in a busybox initramfs prints the
guest's boot, monotonic and wall clocks once a second. QEMU booted it, the
QMP monitor's `stop` paused the whole guest for 90 seconds (longer than the
lease) and `cont` resumed it, and we compared the guest's clocks either side
of the gap:

| Hypervisor | The guest's clocks across a 90 s pause |
|---|---|
| QEMU 10.2 with KVM, arm64, defaults | all three stopped: the guest lost the 90 s |
| QEMU 10.2 with KVM, `-cpu host,kvm-no-adjvtime=on` | all three counted: +90.1 s |
| QEMU 11.1 with HVF on macOS (Apple silicon) | all three stopped |

So the answer is no, by default. QEMU on arm64 holds the guest's virtual
counter still over a pause on purpose, so the guest doesn't see its time
jump, and that takes `CLOCK_BOOTTIME` with it. We had no x86 host to measure;
x86 guests read kvmclock, which QEMU also saves when it stops a guest and
restores when it resumes it, so we expect the same there. A paused home wakes
with its lease frozen at what was left.

The guard is the leader's next answer. The frozen home's renewal loop fires
within ten seconds of the thaw, by its own frozen clock, and the leader,
which failed the app over long ago, refuses it with "failed over". That
refusal revokes the lease, and the owner kills the app at once. So a thawed home writes for at most a renewal
interval plus a round trip, when it can reach the leader, and for at most
the rest of its lease, up to a minute, when it can't. Those writes land on its
diverged copy, which the old home keeps aside.

What would close the gap entirely? A clock the guest can't stop. The guest
has none of its own, by design: the hypervisor owns time. `kvm-no-adjvtime`
on arm64 makes the guest's clocks count through a pause, and we say so in the
manual; on the hardware lane there's no hypervisor to pause anything.

### What the lease can't promise

Two honest limits, and one rule.

A council without quorum for about 40 seconds stops every standby-protected
app. The home can't tell "I'm cut off" from "nobody can answer me", and
stopping is the only safe guess. Raft elections take seconds, so only a real
outage hits it.

And the lease assumes the home's clock counts while the home is paused. It
doesn't, as the measurement above shows: a thawed VM writes until its next
renewal is refused. The model shows both sides of that:
`a_vm_whose_clock_stops_while_frozen_breaks_the_lease`, and with a clock that
counts, an overlap of just the kill itself. Those writes land on the old
home's copy, which we keep aside rather than delete, but they're writes a
client was told had succeeded. The same goes for `relish volumes failover
--yes`, which skips the lease wait on an operator's word that the node is
off: "off" has to mean "not paused" as well.

And the lease fences one container: the app's own. An init container or a
sidecar mounts the same volumes, and nothing leases it, so `relish apply`
refuses either on an app with a standby. The app's main container is its
only writer.

Last, the lease needs an owner that takes its app with it when it dies, and
not every runtime has one. Rootless runc gives a container no cgroup of its
own, so there's nothing to empty when the owner goes, and the container
outlives it (#3284). We could have built one: a cgroup delegated by
systemd's user manager, or one Bun carves out of a subtree it owns. Both add
a setup step that differs on every distribution, for a mode whose users
mostly run development clusters. So a node says what it can do instead, and
the scheduler believes it. Every runtime answers one question:

```rust
/// Whether this runtime can run an app with a standby (#3284) ...
fn enforces_writer_lease(&self) -> bool {
    false
}
```

That's a *default method* on the `Grill` trait. A trait in Rust is close to
a Go interface, but it can carry code: every runtime gets this body for free
and overrides it only if it can do better. Rootful runc answers
`!self.rootless`. The process runtime first answered `cfg!(target_os =
"linux")`, a compile-time constant that's `true` only in a Linux build, on
the strength of the parent-death signal. Review caught what that misses:
the signal reaches only the owner's direct child, so a shell script's
children or a forking server's workers outlive the owner, and the kernel
clears it when the child `exec`s a set-uid binary. So the process runtime
now answers `self.places_host_processes()`: true only where each host app
runs in a cgroup of its own (an owned runtime, Bun as root, cgroup v2), the
same cgroup the guardian empties. Apple Container keeps the default. The mixed
runtime, which runs containers and host processes side by side, answers
`true` only if both of its halves do, because the scheduler judges a node,
not an app's kind.

Bun puts the answer in its capability report as `writer_lease`, beside
`shared_network`, which keeps sidecars off the same runtimes for a similar
reason. The scheduler's filter adds one line, and when no node passes it,
says so by name: `it has a standby, and no ready node can stop it if its
workload owner dies`. That's what `relish wtf` and `relish inspect` print
for the app, and `relish move` to a rootless node refuses and says why. A node that gets the app anyway, from a standalone `relish apply`
or a leader working from an old report, refuses it at admission, before it
allocates a port.

One case the filter can't catch: an app already running on a rootless node
that gains a standby in a later apply. The scheduler would see its
placement no longer fits, but a replica with a managed volume can't just
start somewhere else, and its next start on the old node would be refused.
So the leader refuses that apply, naming the replica, its node and the
`relish move` that fixes it. It judges against the capability reports it
holds; a node that hasn't reported isn't judged.

## A copy that knows how old it is

Back to node-3's PostgreSQL. Before anything can fail over, there has to be
something to fail over *to*: a second node holding a recent copy of the
volume. The app asks for one with a table and a single number.

```toml
[app.db]
image = "postgres:17"

[[app.db.volumes]]
path = "/var/lib/postgresql/data"
size = "10Gi"

[app.db.standby]
max_loss = "5m"
```

`max_loss` is the data-loss window: how many minutes of recent writes the app
accepts to lose if its node dies. That's the whole interface. We thought hard
about a second number, a `max_downtime`, refused at apply time when the
cluster couldn't meet it, and decided against it. Downtime depends on things
we don't control (how long the image takes to pull onto the standby, how long
PostgreSQL takes to replay its WAL), and a promise a slow disk can break is
worse than no promise. So the app states what it can afford to lose, the
copy runs every half of that (why half, and why the number can't be under
three minutes, is [arithmetic we got wrong once](#one-number-not-one-number-and-a-minute)),
and `relish inspect` will *compute* the
downtime bound and show it, without promising it.

The window is a newtype, `MaxLoss(Duration)`, and it parses itself:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct MaxLoss(Duration);
```

Chapter 18 met `try_from = "String"` with `StopSignal`: serde reads the
value as a `String` and hands it to our `TryFrom<String>`, which here parses
`"5m"` and checks it's between three minutes and a day. So a config with
`max_loss = "10s"` fails to *parse*, with the field's line, and no `AppSpec`
ever holds a window we can't keep. Once the type exists, its rules can't be
skipped.

Declaring a standby restarts the app once, and that took a decision. The
copy needs nothing from the running replica, and the first version left
`[standby]` out of what a node receives, so declaring one restarted
nothing. But the writer lease from earlier in this chapter is enforced by
the workload owner, and an owner only takes a lease for a workload it
*started* leased: a replica already running when the standby was declared
would run unfenced. So a node's share of the app now says "this app is
standby-protected", with the window normalised away, and that's part of the
version a rollout compares. Adding or removing a standby rolls each replica
once; moving `max_loss` from five minutes to ten rolls nothing.

Some apps can't have a standby at all, and the spec alone says which. A
standby copies one replica's volumes, so an app with three replicas, a daemon
set or an autoscaler is refused; apps with replicas usually replicate their
own data anyway. So is an app with a host-path volume, whose data was never
ours to copy, and one with no managed volume, which has nothing to copy. One
rule needs the cluster: the volumes must be on Btrfs. A Btrfs snapshot is a
consistent cut of a volume that's still being written, which is the only kind
of copy worth having of a running database; copying a live directory file by
file gets you torn files. The leader holds every node's capability report,
so it refuses the apply when no node has Btrfs volumes, or when the app
already runs on a node that hasn't, and the scheduler only places such an
app where the volumes are on Btrfs. Every appliance node is.

### The record

The leader keeps one `StandbyRecord` per app in the council: the home (where
the app runs), the standby node, the newest complete cut the standby holds,
and a phase.

```rust
pub enum StandbyPhase {
    Seeding,
    Current,
    Lost,
}
```

The plan had four states: seeding, current, *stale* and lost. Only three are
stored. A stale standby is a current one whose cut has grown too old, or
nearly, for the leader to fail over onto by itself, and nothing happens in the cluster to make it so; time just
passes. If the leader wrote "stale" into Raft, every reader would see the
verdict as of the last write, and there'd be a window where the record said
current and the clock said stale. So `StandbyRecord::state(now, max_loss)`
computes it on read, and every reader gets the verdict for the clock it
holds.

Each assignment also gets a **generation**. A new node, a new home after a
move, or a new ownership epoch starts a new one, and every cut names the
generation it was received for. This is the move record's epoch idea from
Chapter 20 again: a slow node's report of a cut for an assignment that's
since been replaced arrives, names generation 1, finds the record at
generation 2, and changes nothing.

The first version counted generations per app, from 1. Review found the
hole straight away: drop `[standby]` from the app and add it back (or
delete the app and apply it again) and the new record starts at generation 1
too, so a cut the old standby reported late lands on the new record as if
it had received it. So the counter is cluster-wide now,
`Standbys::last_generation`, like the move ids, and it never goes back. The
same review moved the record into the app's lifetime: deleting the app, or
applying it without `[standby]`, forgets the record in the same Raft entry,
so there's no five-second window in which the old record still says
"current".

The record is also tied to the replica it copies: its ordinal, its home, and
its *ownership* epoch from Chapter 20. The council admits an assignment, and
every cut for it, only while desired state still places that ordinal on that
home at that epoch. Any change of epoch re-seeds, even when the replica comes
back to the same node (a cancelled move hands it back at a new epoch): the
leader can't tell a volume that came back untouched from one that didn't,
and a full send is the price of never building on a cut of someone else's
data.

And cuts are ordered by a sequence number, not by the clock. Each cut says
when the home took it, which is where the copy's age comes from, but the
home's clock is the home's. Order cuts by it and a home whose clock jumps a
day ahead records one cut "from tomorrow" and every honest cut after it is
refused as older. So the sequence orders them, and when the leader records a
cut it clamps the time it was taken to its own clock: a home running fast
can't make its copy look fresher than the moment the leader heard of it.

### Where the standby goes

Picking the node is a pure function, `standby::place::choose`, which makes it
easy to test. It filters, in order: another node than the home, ready,
carrying the app's required labels, with Btrfs volumes, not cordoned or
retired. Each filter that leaves nothing gives the refusal its words ("no
other ready node with the app's labels has its volumes directory on Btrfs").
Then it ranks:

```rust
open.into_iter()
    .min_by_key(|candidate| {
        (
            same_domain(candidate),
            !candidate.fits,
            cluster.held.get(&candidate.node).copied().unwrap_or(0),
            candidate.node.clone(),
        )
    })
```

`same_domain` is always false for now. The plan has the standby prefer a
node in another failure domain, but "domain" needs a label key the app
names, and that key arrives with the resilience goals of Chapter 9
(`spread_across`). Until then every node is one domain, and the other three
keys decide.

If you're coming from Go, this is the bit to look at. Rust's tuples
implement `Ord` *lexicographically*: compare the first elements, and only on
a tie look at the second, and so on. And `bool` is ordered too, `false`
before `true`. So the key says "prefer another failure domain, then a node
with room, then the one holding the fewest standbys, then the first by name"
in one expression, and the name at the end makes it a total order: every
leader picks the same node from the same view. In Go you'd write a `sort`
comparator with four `if`s, and get the tie-breaking wrong at least once.

The standby reserves nothing on its node. Reserving the app's CPU and memory
there would double the cost of every protected app, which on a three-node
cluster of small boxes is the difference between affording a standby and
not. A node with room is merely *preferred*, so a failover is likely to fit,
and the record keeps a `fits` flag, so `relish inspect` and `wtf` can say when it wouldn't before it matters.

Moving a standby costs a full copy, so the leader is reluctant to. A node
that misses a report keeps its standby. So does one that's cordoned: it's
taking no new work, but its copy is still good. Only a node gossip has
called dead for two minutes (the same bound as the failover's, so a reboot
never triggers a re-seed), or one that's retired, or whose labels or Btrfs
volumes have gone, hands the standby on, and the record says why.

One case needed more care than it looked. After a leader change, the new
leader hears each node's state report and its capability report separately,
and the state report can come first. The first version read a missing
capability report as "no Btrfs", and replaced every standby in the cluster,
with a full copy each, in exactly the seconds after the old leader died,
which is when a failover would want them most. Now a candidate's Btrfs
answer is an `Option<bool>`: `None` until its report arrives. Only
`Some(false)` moves a standby off a node, and only `Some(true)` puts one on.
The type makes the third state impossible to forget, which is most of what
`Option` is for.

### What the tests check

The record's rules are a small state machine, so they're tested as one: every
transition, every refusal, and a property test
(`a_recorded_cut_always_belongs_to_the_records_generation`) that interleaves
assignments, losses, clears and late or repeated cut reports at random and
checks that a recorded cut is always one its own generation's node received,
and that no generation is ever handed out twice.

Placement has its own property test, `an_assigned_standby_always_meets_the_rules`:
random clusters, changing for several rounds under one record, with nodes
ready or not, on Btrfs or not (or not yet reported), cordoned, retired, dead
or unlabelled. After every round the standby must meet the rules for
staying, a new one must meet the rules for being chosen, it's never on its
home, and a second round with nothing changed must write nothing. That last
one found two real bugs in the first version: a lost standby's reason was
rewritten a round later without its "why", and a standby being replaced was
chosen with a different exclusion than its "lost" reason was written with,
so the record flipped twice. Both cases are recorded in
`proptest-regressions/standby/place.txt`, and proptest replays them before
anything random on every run.

`leader_round` itself runs against an in-memory council with real gossip
snapshots and node reports (`src/bun/standby_tests.rs`), including the new
leader that has no capability reports yet.

## Copying a volume that won't sit still

The standby has a node. Now it needs the data, and the data is a database
that's writing as we copy it.

Copy the files one by one, as a cold move does (Chapter 20), and you get a
mess: the table file as it was at 10:00:01 and the write-ahead log as it was
at 10:00:04, which PostgreSQL will refuse to start from, or worse, start from
wrongly. A cold move gets away with it because the app is stopped. A standby
can't stop the app every two and a half minutes. What it needs is a **cut**:
the whole volume as it was at one instant, the way a power cut would have
left it. PostgreSQL is built to recover from exactly that, since a crash is
the same thing.

Btrfs gives us that for free. A read-only snapshot of a subvolume is a
copy-on-write cut taken in one step, and it costs nothing until the live
volume changes. Better still, `btrfs send` can describe a snapshot as a
stream, and `btrfs send -p PARENT` describes only what changed since another
snapshot the other side already holds. `btrfs receive` on the far side turns
the stream back into a snapshot. That's the whole transport: the first copy
(the **seed**) is a full send, and every copy after it is an increment
against the last cut both sides hold.

So the loop, from the standby's side, every half of `max_loss`, counted from
when it last asked:

1. Ask the home for a cut. The home snapshots each of the app's volumes
   under one name, `g{generation}-{sequence}` (the next number in its generation: cuts
   are ordered by it, never by a clock), and answers with it.
2. For each volume, ask for the stream against the parent the leader
   recorded, and pipe it into `btrfs receive`.
3. When every volume is in, write a receipt, durably. Only now is the cut
   whole.
4. Tell the leader. The leader records the cut in the standby's record, and
   from that moment the copy's age, the data a failover would lose, counts
   from when the home took it.

The cuts live apart from `relish snapshot`'s, in `.standby-cuts/` on the home
and `.standby/` on the standby. That isn't tidiness. The snapshot loop prunes
its snapshots past `retain`, and if a standby's parent were one of them, a
nightly prune could delete the only snapshot both sides hold, and every send
after it would have to start again from nothing. Out of its reach, the parent
is pinned by construction: each side keeps the cut the leader recorded and
the newest couple after it, and nothing else.

### Trusting the stream

The stream crosses the network between two nodes, so it has to arrive whole
or not at all. HTTP is bad at saying "whole". A connection that drops
mid-body can look, to the reader, a lot like a body that ended, and there's
no reliable way to send a checksum *after* a body you're still streaming.

So we frame it ourselves:

```text
[u32 len > 0][len bytes] ... [u32 0][32-byte SHA-256][u64 total bytes]
```

Chunks with a length in front, then a zero length, then the SHA-256 and
length of everything before. The home sends the trailer only after
`btrfs send` has exited cleanly. If the send fails half-way, the body just
stops, and the standby, finding no trailer, refuses it.

On the standby, the bytes go into `btrfs receive` as they arrive: we don't
want a 10 GiB seed in memory, or a second copy of it on disk. That means
`receive` has already written part of a subvolume by the time we learn the
stream was bad. The first version received into a staging directory and
renamed the subvolume into place once the stream checked out. It passed
every test on a Mac and failed every one on Linux, with `Read-only file
system`: Btrfs won't move a read-only subvolume to another directory,
because the move would rewrite its `..`, and `receive` leaves what it made
read-only. So each cut gets a directory of its own, the subvolume is
received straight into it, and the commit point is the receipt instead of
a rename. A volume received whole whose receipt never went down is no cut;
a bad stream clears the directory; and only when every volume is in does
the receipt go down. A crash anywhere before it leaves the previous cut
exactly as it was. The test for that cuts the stream at every
byte (`a_stream_cut_anywhere_is_refused`), and the Btrfs one does it for
real, cutting and altering an increment, then checking the cut before it
still reads back.

The reader is a nice bit of Rust. `Deframer<R: Read>` wraps any reader and
is itself a `Read`, so the code that feeds `btrfs receive` is just:

```rust
let mut deframer = super::frame::Deframer::new(stream);
io::copy(&mut deframer, &mut stdin)?;
let checked = deframer.finish()?;
```

`std::io::copy` neither knows nor cares that the bytes are being unwrapped
and hashed on their way through. That's the `Read` trait doing what an
interface in Go does, with one difference worth knowing: `Deframer<R>` is
*generic* over `R`, so the compiler makes a separate copy of it for each
reader type it's used with, and the calls inside are direct, not through a
vtable. The tests feed it a `&[u8]`; the node feeds it bytes from an HTTP
body.

Those bytes start life in an async world (`reqwest`'s body stream) and end
in a blocking one (`btrfs receive`'s stdin, written on a
`spawn_blocking` thread). The bridge between them is a bounded channel:

```rust
let (sender, chunks) = std::sync::mpsc::sync_channel::<io::Result<Vec<u8>>>(16);
```

The async side reads each chunk of the body and sends it; the blocking side
wraps the receiver in a small `Read` that hands the chunks out. The `16`
matters. A bounded channel makes the network wait when the disk is slow,
instead of letting a fast sender pile the whole volume up in memory. Go's
buffered channels behave the same way; Rust just makes you pick between
`std::sync::mpsc` (for threads) and `tokio::sync::mpsc` (for tasks), and
here one end of each kind meets in the middle.

On the home, the same trick runs the other way: `tokio::process::Command`
runs `btrfs send` with its stdout piped, `ReaderStream` turns that stdout
into a stream of chunks, and `futures_util::stream::unfold` frames each one
and adds the trailer once the process has exited cleanly. The response body
*is* that stream, so the home never holds more than a chunk either, and
`kill_on_drop(true)` means a standby that hangs up mid-send takes the
`btrfs send` with it.

### What the review found

The copy loop passed every test we'd written for it, and review still found
two ways it could fail for good. The prune, which runs every minute, deleted
every received volume no receipt named. A cut being received has no receipt
yet, so any copy longer than a minute, which is every first copy of a real
database, was deleted under its own feet and started again, for ever. Now a
standby never prunes an app it's copying. And the receipt went down before
the data did: `btrfs receive` writes through the page cache like anything
else, so a power cut just after the receipt could leave a cut that said it
was whole and wasn't. Now each received volume is `syncfs`-ed before the
receipt is written. Neither showed up in a test, because no test ran a copy
long enough or cut the power at the right instant; both are the kind of bug
a reader of the code finds faster than a test does.

Three smaller things changed with them. The receive runs with `--chroot`
confined to its cut's directory, because the stream comes from another node
and can name paths. The standby dials the home over TLS bound to the home's
own node certificate, not just any node the cluster CA signed. And a failed
incremental send falls back to a full one only when what's missing is the
parent (the home's `404` says so in a header, or `btrfs receive` says it
can't find it), never on any error: a full send of a large volume is too
expensive a way to retry a dropped connection.

The `syncfs` has a cost worth saying out loud. It flushes the standby's whole
volumes filesystem, not just the cut, so every volume copied also writes out
whatever the other apps on that node have waiting, once per volume per copy.
A file-at-a-time `fsync` over every file in the received tree would flush
less, but it would walk the tree, and a database volume can hold a lot of
files. We'll measure what it costs on the Wyse lab before deciding it needs
changing.

Two of the review's points came back in a second read. Matching `btrfs
receive`'s error text for "cannot find parent subvolume" is matching English
a later btrfs-progs could reword, and if it did, a standby that had lost its
own parent would retry the increment for ever instead of asking for a full
copy. So the worker now checks, before it asks for an increment, that every
volume of the parent cut is on its disk; a missing one means it asks for a
full copy straight away. The text match stays as the second line of defence,
with `btrfs receive` run under `LC_ALL=C`, and a Btrfs test that sends an
increment to a standby without its parent pins the match to whatever the
installed btrfs-progs says.

### A receipt it can't read

A third read, months later and for another reason, found the prune's worst
day. We were listing every file a node writes for itself, asking what the
next release does when it can't read one (#3408). The standby's answer was
in two lines of `whole`:

```rust
let Ok(bytes) = std::fs::read(dir.join(&name)) else { continue; };
let Ok(receipt) = serde_json::from_slice::<HeldReceipt>(&bytes) else { continue; };
```

`let ... else` is Rust's guard clause: bind the pattern, or run the `else`
block, which has to leave (here with `continue`). It reads well, and that's
the trap. Both lines turn "I couldn't read this" into "this isn't here",
and the prune then deleted every received volume that no whole cut named.
That rule was written for a crash between a receive and its receipt. It
also matched a receipt that was sound on disk and unreadable for one pass:
too many open files, an I/O error, anything `std::fs::read` can return. And
it matched a receipt from a release with one more field, because
`HeldReceipt` is `deny_unknown_fields`. The recorded cut and the pinned
`keep_cut` were no safer than the rest. Both were kept by name, from the
names of the whole cuts, and a skipped receipt has no name. So one failed
read, during one pass of a loop that runs every minute, deleted the
standby's copy of every volume of the app. If the home was dead by then,
that was the last copy.

The fix is a rule more than it's code. **A node never deletes something
because it couldn't read one of its own files.** `whole` still answers with
the cuts it can vouch for, because a failover and the next increment need
exactly those. Underneath, `look` reads every receipt and keeps two lists:
the whole cuts, and what it couldn't judge, by path and with the reason.
`judge` sorts each receipt three ways with `Result<Option<HeldReceipt>,
String>`: `Ok(Some(..))` is a whole cut, `Ok(None)` is a receipt it read
whose volume isn't there, and `Err(reason)` is "can't say". A `Result`
around an `Option` looks fussy next to the two `continue`s it replaced. It's
the point: the type has a third answer, so the caller can't mistake it for
one of the other two. A `stat` that fails with anything but "not found" is
the third answer too, and so is a directory entry `read_dir` couldn't
return.

`prune` then does three things differently:

- If anything of the app couldn't be judged, it deletes nothing of that app
  in that pass, not even a whole cut the record has moved past. "No receipt
  names this volume" is only known once every receipt has been read.
- It never deletes the recorded cut or the pinned one, whatever their
  receipts say. They're added to the kept names outright.
- It returns `Pruned { removed, unjudged }`, so the caller can say why.

A volume with no receipt at all is still cleared, as before: nothing was
unreadable, so the node knows it's a leftover.

The worker logs the cause once. A prune that runs every minute and a
receipt that stays unreadable for a week would otherwise write ten thousand
copies of one line, which is how a log line stops being read.
`held_back_lines` keeps what it last said for each app and returns a line
only when a cause appears, changes or clears. It's a plain function over a
map, with no clock and no task, so the test calls it six times and counts.

What did we give up? A bound. A receipt that never reads again holds back
the app's prune for as long as it stays, and every cut received after it is
kept too. Each is an increment, so the disk fills at the rate the volume
changes, and only the free-space floor (5%, at most 10 GiB) stops the
copies, at which point the standby goes stale and the alert fires. Dropping
the app's `[standby]`, or the leader moving the standby elsewhere, still
deletes everything after the ten-minute grace, unreadable receipt included:
that's a decision about the whole copy, not a guess about one file. We
chose "keeps too much and says so" over "deletes the last copy and says
nothing". A `relish wtf` finding for a held-back prune is the obvious next
step, and it isn't here yet.

The tests are `a_prune_keeps_the_volumes_of_a_receipt_this_binary_cannot_decode`
and its siblings for a failed read, a receipt naming another cut and a
volume that can't be looked at;
`a_prune_deletes_nothing_of_an_app_while_one_of_its_receipts_cannot_be_read`,
which also checks the prune comes back once the receipt does; two for the
recorded and pinned cuts, with an unreadable receipt and with none; and two
that pin what mustn't change,
`a_prune_still_deletes_whole_cuts_the_record_has_moved_past` and
`a_prune_still_clears_a_received_volume_that_has_no_receipt`. In the worker,
`a_prune_held_back_by_a_receipt_reports_the_file_and_the_reason` and
`a_held_back_prune_is_logged_once_per_cause_and_once_when_it_clears`. The
permission tests skip themselves under root, which reads through a mode of
`000`.

## Seeing the copy

A copy nobody can see the age of is a copy nobody trusts. Four places show
it, and they all start from the same piece of evidence the leader builds for
each app with a standby, `StandbyEvidence` in `src/standby/evidence.rs`:
which node holds the copy, its state (`Seeding`, `Current`, `Stale` or
`Lost`), the window, the copy's age, and whether the app would fit on the
standby today. One `describe` method turns it into the line every view
prints, so `relish inspect`, `relish apps` and `relish wtf` can't drift
apart in what they call a stale copy:

```text
  Standby:   standby on node-2, copy 2m 10s old (max_loss 5m)
```

The alert is the fourth place, and it's the one that has to work when
things are going wrong. Which node should raise it? Not the standby: when
the standby is the node that's cut off, it can't tell anyone. The app's home
keeps hearing the leader, so the home writes the standby's state into its
own metrics. `src/standby/gauge.rs` keeps what the leader last said in a
`LazyLock<Mutex<BTreeMap<...>>>`, the same pattern Chapter 1 used for the
workload groups: the worker stores it once a pass, and Mayo's collector
reads it on its tick. The lock is a `std::sync::Mutex` because neither side
holds it across an `.await`: it guards a swap and a clone. The
`reliaburger_standby_` prefix is reserved, so an app's own metrics can't
take the names and fake or hide the alerts.

The first version of this had two flaws, both found in review, and both
the kind that make an alert lie when it matters. It computed the copy's age
when the leader's answer arrived, and stored the number. A home that lost
touch with the leader then went on reporting the age it last heard, frozen,
while the real copy grew older. Now the worker stores when the cut was
taken and the window, and the collector computes the age as it reads it.
The second flaw: there was only one series, the age of a recorded copy. A
standby being re-seeded on a new node, or lost altogether, has no recorded
copy, so the series vanished, and a firing `standby_stale` alert resolved
itself just as things got worse. Now each phase writes its own series:
`reliaburger_standby_copy_late_ratio` with a copy (`standby_stale` past 1),
`reliaburger_standby_seeding_ratio` while a first copy is on its way, over
the window plus an hour (`standby_seeding_slow` past 1), and
`reliaburger_standby_lost` at 1 while no node can hold one
(`standby_lost`). The hour is `SEED_ALLOWANCE_SECS`: a first copy sends the
whole volume, and holding it to the window alone would flag every large
one. `relish wtf` uses the same deadline for `standby-seeding-slow`, so the
two never disagree about what's slow.

The exit tests of 0.4.2 found the opposite flaw: an alert that wouldn't
stop ([#3364](https://github.com/reliaburger/reliaburger/issues/3364)).
After a home was cut off and its apps failed over, `relish wtf` went on
reporting `standby_stale` for both of them for five to ten minutes, while
`relish inspect` showed copies a few seconds old. Both were right about
different things. `inspect` reads the leader's record of the new home's
standby. The alert was on the *old* home: cut off, it had gone on writing a
ratio that grew past 1, which is the point of computing the age as it's
read. Back on the network, the leader told it it was no longer the home, so
it stopped writing the series. But the alert evaluator doesn't resolve a
firing alert just because its series goes quiet: one missed collection
shouldn't resolve an alert, so it waits ten evaluations with no reading,
five minutes at the default 30 seconds (#2387), and the last stale sample
still counts as a reading for 90 seconds before that.

The fix is in the gauge, not the evaluator. `samples_after` remembers which
alerted series it wrote last time, and for each one it no longer writes,
it writes a single 0. The evaluator sees an in-range reading from that same
series and resolves the alert at its next evaluation, and the series then
ends as before. It applies to every series a rule reads, so a standby that
goes from current to seeding ends its age ratio the same way. The age in
seconds, which no rule reads, just stops: a 0 there would read as a copy
taken this instant.

The review of that fix asked what a restart does to it. Bun saves its
firing alerts and restores them when it starts (#2478), so a resolve isn't
lost while it's down. A former home restarted after the failover comes
back with `standby_stale` firing and an empty record of what it wrote, so
there's no series to end, and the alert lingers its ten evaluations again.
`AlertEvaluator::firing_series` gives each firing alert's series (its
rule's metric with its labels), and Bun hands them to
`gauge::remember_written` at startup. The second review caught a trap in
the first version of that: a restarted node doesn't know which apps it's
the home of until it hears the leader, so on its first tick it wrote
nothing, and a node that *was* still the home, with a copy that really was
stale, ended its own alert: a false all-clear, re-fired a minute later with
a new start time, and none at all if the leader stayed out of reach. So the
remembered series wait in a separate map until the first `record` for the
node, the moment the leader has said what it's the home of, and only then
does the tick end the ones it doesn't write.

`relish wtf` gains a finding that isn't about standbys at all, but about
apps without one. The whitepaper has promised since 0.1.0 that a volume app
isn't lost with its node, and until now nothing said when that promise
didn't hold. `volume-unprotected` names every app that runs one replica with
a managed volume, has no `[standby]`, and lives on a node whose snapshot
schedule uploads no archives. It's judged only from evidence: each node now
says in its diagnostics whether it uploads archives, and a node that didn't
answer isn't taken to be one that doesn't.

### Deleting a copy

Last, the copies a node no longer needs, and the hardest call in this part:
when may a node delete data? Our first answer was "when no order has named
the app for ten minutes", and review showed what that costs. A standby
drops out of its orders at exactly the wrong moments: when the leader
replaces it with a new node, which may seed for hours; when the leader
writes `Lose` because no node is ready; or when gossip loses it one way. In
each case, if the home died next, the copy just deleted was the only one.
Absence from the orders is not evidence that a copy is unneeded.

So the leader now says so in words. Every placement poll carries a
`StandbyStanding` beside the orders: `unsettled`, every app with `[standby]`
whose standby doesn't yet hold a recorded whole cut of its current
generation, and `homes`, which the gauges read. A node deletes the copies
it received of an app only when that app is in none of its orders *and* not
unsettled: the app is gone, its `[standby]` is gone, or another node holds a
complete copy of the current generation. The decision is one pure function,

```rust
pub fn keeps(
    side: Side,
    node: &str,
    (namespace, app): &(String, String),
    orders: &[StandbyOrder],
    standing: &StandbyStanding,
) -> bool {
```

The parameter `(namespace, app): &(String, String)` destructures the
borrowed tuple in the signature itself, the way a `let` would, so the body
names its two halves directly. `Side` is an enum with two variants, `Home`
for the snapshots a home took to send and `Held` for the copies a standby
received, because the two follow different rules: a home's own snapshots
are only a means of sending, and may go ten minutes after it stops being
the home. `orphans_due` then applies the ten-minute wait to whatever `keeps`
doesn't want, with the time passed in, so its tests walk the clock forward
without sleeping. It uses `Instant`, the monotonic clock, for the same
reason the copy schedule does: a wall clock that jumps shouldn't decide
when data is deleted.

The sweep had a door that only orders opened. To spare the agent a question
on nodes that never touch a standby, the worker did nothing until some
order named it, and it remembered that in memory (`had_orders`). The Wyse
exit test found the hole
([#3368](https://github.com/reliaburger/reliaburger/issues/3368)): a former
standby that comes back from a power cut after the standby has moved is in
no order, so it never swept the copies it still held. Now a node that has
had no order since it started looks once on disk (`look_on_disk`), and
any cut it finds there, on either side, counts as work.
`a_former_standby_that_restarted_with_no_orders_still_sweeps_its_copy` is
that node: no orders, a received copy on disk, a leader that has released
it, and the copy gone once the grace has passed. The grace itself is still
counted in memory, so a restart starts its ten minutes again: a node that
restarts every few minutes never deletes, which errs on the side of keeping
data.

Review also asked a question we hadn't: when a standby-protected app's
home dies, can the scheduler start the app somewhere else with an empty
volume, so that the standby re-seeds from nothing and prunes the last good
copy? Not by itself: a replica with a managed volume stays placed on its
node, dead or not (`keeps_volume_home` in the scheduler), and waits for it.
But an operator can write the node off, by decommissioning it or changing
the app's labels, and then the scheduler does start it afresh. The leader
can tell, because a move that carries a volume always hands the replica a
new ownership epoch: a replica on another node at no later epoch is on a
new volume.

The first guard we wrote for this took a second review to get right, and
its holes are worth listing, because each one deleted the only copy. It
was checked after the rule for a replica that lands on its own standby, so
a fresh start *on* the standby node slipped past it. It applied only while
the record was `Current`, so a fresh start while a new standby was still
seeding, or while none could be found, slipped past it too: the record
had already forgotten the old copy, since a new assignment cleared
`last_cut`. And it said nothing about a volume made again on the *same*
node, a replaced disk, which the full-send fallback would happily copy.

The fix starts with what the record remembers. `StandbyRecord` gains

```rust
pub last_whole_cut: Option<WholeCut>,
```

the newest whole cut recorded for any generation, with the node that holds
it and the generation it was received for. A new assignment and a loss
carry it over; only a newer whole cut replaces it. `last_cut` stays what it
was, the current generation's newest cut, the parent of its next
increment. Two methods read the new field: `settled()`, true once the
current generation's standby holds a whole cut, which is what the
placement poll's `unsettled` list is now made of; and `usable_cut()`, the
copy a failover could start from, which no longer goes blank while a new
standby seeds. The guard, `new_volume_elsewhere`, became "the replica is on
another node at no later epoch, and some node holds a whole cut", and
`place::next` checks it before anything else, since every other rule
assumes the replica's volume is the one the record copies.

The same-node case needs something the epoch can't give: a way to tell one
volume from another at the same path. Each managed volume now gets a random
128-bit identity when it's created, kept in the provisioning record beside
it (`VolumeManager::identity_of`). `relish snapshot restore` swaps the
subvolume but keeps the record, so a restore in place keeps the identity;
a wiped volumes directory, a new disk or a reinstalled node makes a new
one. The home sends each volume's identity with the cut, the standby writes
it into its receipt, and the council refuses to record a cut whose
identities differ from the last whole cut's at the same epoch, with
`StandbyRefusal::OtherVolume`. A move's new epoch skips the check, since
the move carried the data.

A refusal alone left a loop, though: the standby kept asking for a full
copy of the new volume every half window, and the council kept saying no.
So a refused cut of a volume made again in place now changes the record as
well, setting `new_volume_in_place`, and `Standbys::apply` returns
`StandbyApplied::HeldBack(refusal)`, which the state machine answers as the
refusal it carries. It's the one change that both refuses and records: the
Raft entry is applied the same way on every replica, so the note is
deterministic, and the standby still hears the reason. Each order now
carries `held_back`, and a held-back order copies nothing until the
operator drops `[standby]`, which clears the record. The order also names
`keep_cut`, the last whole cut, when its standby holds it, so the prune
never takes the copy a failover would use, whatever generation it's of. And
a cut that leaves out a volume the last whole one has is refused outright,
unless the app no longer declares it: a cut that's missing half a database
isn't a copy of it.

### Advice is code too

Everything above keeps a good copy. Then a power-cut test pulled the plug on
an app's node, and `relish wtf` told us to throw the copy away. The standby
held data under three minutes old, and the top finding said to write the node
off, which "lets the app start on another node with an empty volume". The
right command was there too, in a warning two findings further down
([#3452](https://github.com/reliaburger/reliaburger/issues/3452)).

Four findings gave that advice, each written before standbys existed, and each
fine on its own. So we didn't fix four sentences. The words now come from one
module, `standby/advice.rs`, whose main function returns an enum:

```rust
pub enum WayOut {
    /// The leader fails it over by itself: wait.
    ByItself(String),
    /// A person can fail it over.
    ByHand(String),
    /// Nothing can be failed over now; the words say why.
    None(String),
}
```

Each variant carries its own sentence, and a finding that `match`es on it has
to say what it does in all three cases, or it doesn't compile. In C or Go
you'd return a string and a flag, and trust every caller to read the flag.

Which variant it is isn't decided there. The leader already knows whether it
will fail the app over, and the council already knows whether it would accept
a failover by hand, so the evidence carries both answers (`withheld` and
`no_failover`, from `failover::withheld_all` and `failover::manual`). A second
rule in the CLI would have been shorter, and wrong the first time either
changed.

The same run showed two sums for one copy: one finding said the failover
would lose 3m 39s, another 6m 56s. A node that's off writes nothing, so a
copy's age stops mattering when the node was last heard from. The leader
counted that way and `standby-stale` counted to now. The evidence now carries
the leader's age and the leader's sum, and every line prints those.

### Remember it while you can still tell

`new_volume_elsewhere` had a hole. It worked the answer out each time, from
"another node, at no later epoch". Every move raises the replica's epoch, even
one you cancel, and from then on the answer was no. The leader gave the app a
new standby, and ten minutes later the only copy of the old volume was gone
([#3453](https://github.com/reliaburger/reliaburger/issues/3453)). For one
release our advice said so: take the files out before you move the app. A
warning isn't a guard, so now the council keeps the copy.

The epoch can tell a fresh start from a move only at the moment the replica is
placed. So that's when the council asks, and it stores what it hears:

```rust
pub fn note_placement(
    &mut self,
    app: &AppId,
    home: &NodeId,
    epoch: u64,
    moves: &Moves,
) {
    if let Some(record) = self.records.get_mut(app)
        && record.new_volume_on.is_none()
        && record.starts_afresh(home, epoch, moves)
    {
        record.new_volume_on = Some(home.clone());
    }
}
```

The three conditions joined with `&&`, one of them a pattern, are a *let
chain*: `record` is bound by the first and used by the others, and the body
runs only if all three hold. In Go you'd nest two `if`s.

`starts_afresh` needs the moves because "no later epoch" was too simple, as a
reviewer found. Retire a node while a move is taking its app away, and the
app's placement goes first. The leader then sees that the move has nowhere to
start from and cancels it, and a cancelled move raises the epoch too. The app
starts empty on another node at epoch 1, with the record still at epoch 0, and
our first version took that for a move that had brought the data along. So now
it looks for the move itself: the last one since the record's epoch that
wasn't cancelled. And that move must have gone to the node the app is starting
on. Restore a stopped app onto one node, write that node off too, and the app
starts empty on a third, with a finished move on record that says nothing about
the disk it's on now.

The council forgets all but the last 50 finished moves, so sometimes there's
no record to find, and it has to guess. A failover already had that question,
and there a forgotten move proves nothing, so the copy isn't used. Here the
careful answer is the opposite one: it keeps the copy
([#3473](https://github.com/reliaburger/reliaburger/issues/3473)). Guess wrong
that way and an app runs without a standby until someone reads `relish wtf`.
Guess wrong the other way and the last copy of somebody's database is gone.

The state machine calls it in the one function that writes a placement, so
every replica of the council applies the same entry and stores the same
answer, and a snapshot carries it. There's no way to clear the field. It goes
with the record, when you drop `[standby]` or delete the app, and not before.

Should it clear itself when the app goes back to its old home? It looks safe,
and our first draft did it. But a node that lost its disk comes back under the
same name with an empty volume, and the council can't see the difference. So
the copy stays, and `relish wtf` says only what we know: the app runs there
again, and nothing has copied its volume since.

Going back home opened another door. The record's home and the app's home
agree again, so `relish volumes failover` would have taken the old copy and
thrown away everything written since. We drew up a second flag for that, to
accept the loss by name. It came to 140 lines for something nobody had asked
for. Refusing took one condition in `usable_for`, the function every failover
asks for its cut, so the leader, the council, the CLI and the resilience
assessment all stopped counting the old copy at once. If you want that data,
copy the files out.

One way to lose the copy is left, and it's yours to choose: retiring the node
that holds it. The answer to `relish decommission-node` then names each app
whose old volume went with it.

### What the tests check

- `a_stale_or_lost_standby_is_a_warning_and_a_current_one_is_ok` and
  `an_unprotected_volume_app_is_a_warning_unless_its_node_archives` drive
  `relish wtf`'s diagnosis from fixed evidence.
- `a_standby_app_says_where_its_copy_is_and_how_old` pins `relish inspect`'s
  line, and `a_stale_or_lost_standby_is_a_note_and_a_current_one_is_not`
  the note under `relish apps`.
- `standby_stale_fires_past_the_window_and_clears_after_a_new_copy` runs
  the alert rule against a ratio that crosses 1 and comes back, and
  `the_stale_rule_fires_on_a_late_copy_without_a_hold` pins which ratio, and
  that it doesn't wait.
- `a_series_the_home_stops_writing_ends_on_zero_once` and
  `the_old_homes_stale_alert_resolves_once_it_isnt_the_home` are #3364's: a
  series the home stops writing ends on one 0, and the old home's firing
  `standby_stale` resolves at the next evaluation, not five minutes later;
  `a_restored_standby_alert_ends_on_zero_when_its_series_isnt_written`
  does the same after a restart, and
  `a_restored_standby_alert_on_a_node_still_the_home_keeps_firing` checks
  the trap above stays shut.
- `the_leader_refuses_a_standby_by_what_the_nodes_report` applies a standby
  app through a real leader's API, once with no Btrfs node and once with one.
- `copies_stay_until_another_node_holds_a_recorded_whole_cut` checks what
  the leader lists as unsettled through assignment, a cut, a replacement, a
  loss and a dropped `[standby]`; `a_received_copy_waits_for_the_leader_s_release`
  keeps a replaced or lost standby's copy for as long as that lasts and
  deletes it once released;
  `a_home_s_cuts_go_after_the_grace_once_it_is_no_longer_the_home` and
  `after_a_role_change_each_side_is_judged_on_its_own` cover the rest, and
  `forgetting_an_app_takes_every_cut_and_receipt_and_leaves_the_others` the
  deleting itself.
- `a_replica_started_afresh_elsewhere_never_reseeds_over_the_last_copy`,
  `a_replica_started_afresh_on_its_standby_keeps_the_copy` and
  `a_replica_started_afresh_while_reseeding_or_lost_keeps_the_copy` write a
  home off in each of the ways review found, and check the record, and so
  the copy, stays; `the_last_whole_cut_outlives_a_reseed_and_a_loss` and
  `a_cut_of_a_volume_recreated_in_place_is_refused` pin the record's side,
  and `a_volume_made_again_at_the_same_path_has_another_identity` the
  volume's.
- `seeding_and_lost_standbys_have_their_own_series`,
  `the_age_grows_between_polls` and
  `a_slow_seed_and_a_lost_standby_fire_their_own_rules` cover the alerts'
  two fixes; `a_first_copy_is_fine_until_an_hour_past_its_window` the
  matching `wtf` finding.
- Two new Btrfs tests: `btrfs_receive_s_missing_parent_error_is_recognised`
  pins the error text, and
  `btrfs_standby_an_increment_after_a_restore_in_place_is_the_restored_volume`
  restores a volume in place on the home with `relish snapshot restore`'s
  code, which doesn't move the ownership epoch and so doesn't re-seed the
  standby, and checks the next increment brings the standby the restored
  volume.

## Failing over

Back to node-3, its power lead on the floor. Everything so far was
preparation: a lease the old home keeps for itself, and a copy on node-2
that knows how old it is. Now the leader has to act on them, and the
interesting part is how little it gets to decide. Spike F1 already wrote
the rule, `should_fail_over`: gossip has called the home dead for two
minutes (the policy), the leader hasn't renewed the home's lease for the
lease plus its margin (the safety), the leader has just proved its quorum,
and the standby holds a whole cut. The leader's loop,
`bun::failover::run_failover_leader`, only gathers those four facts every
two seconds and asks.

```rust
pub fn decide(
    candidates: Vec<Candidate>,
    in_flight: usize,
    quorum: bool,
    timings: &FailoverTimings,
) -> Vec<Candidate> {
```

`decide` is pure, so the storm rule is easy to test: of the apps whose
homes are dead, the ones dead longest go first, at most two failovers in
flight across the cluster. A switch that drops half the rack shouldn't have
the survivors activating and starting ten databases in the same second.

### One entry, every change in it

A cold move takes a replica through eight phases because its source is alive
and has to stop, fence and hand its volume over. A failover's source is
dead (or, as far as anyone can tell, behaving as if it were), so there's
nothing to wait for. It's one Raft entry, `RaftRequest::Failover`, and the
state machine applies all of it or none:

- the replica's ownership epoch goes up by one, and the council places it
  on the standby node at that epoch;
- a move record in a new mode, `MoveMode::Failover`, is written already at
  `activation-authorised`, the one-way door of Chapter 20, so `relish move
  status` shows it, and the ordinary move loop walks it to `completed` once
  the new home says the app is healthy;
- `Moves::failed_over` remembers the epoch it handed the replica on at,
  which is what makes the old home's next renewal come back as
  `FailedOver`, the one refusal that kills at once;
- the standby record is rewritten for the new home: a new generation, the
  old home as its standby, and the cut the failover started from as its
  `base`.

Putting the standby record in the same entry matters more than it looks.
Group 3's record pins a copy when a replica turns up on another node at no
later epoch: that's how a home written off by an operator, its app started
afresh elsewhere, never has its last copy re-seeded away. A failover also
puts the replica on another node, but at a new epoch and with the record
already rewritten, so nobody reading the council between two entries ever
sees "the app is on node-2, the record says node-3".

`admit` checks the entry against desired state on every replica of the log:
the app still has its standby, the replica is still on the home the leader
named at the epoch it named, no move holds it, and the cut is the newest
the council recorded, on the node the leader named. The leader built the
change from the same state a moment earlier, so a refusal means something
changed in between, and the next round plans again.

### The write the leader doesn't hear back from

Spike F1's model committed a failover in the step the leader decided it.
Raft doesn't. `write_within` can time out, and the leader can lose its
leadership while it waits, and in both cases the entry may still commit a
minute later. Review of the lease's first PR spelled out what that means
for the lease: the leader marks the replica as *committing* before it
writes, and refuses every renewal of it while the mark stands; if it
cleared the mark on a timeout, the old home could ask again, be granted
sixty fresh seconds, and then the entry would commit under it. So an
unknown outcome keeps the mark, in `PendingFailovers`:

```rust
pub fn resolve(
    &mut self,
    contacts: &mut WriterContacts,
    term: u64,
    applied: impl Fn(&C) -> bool,
    now: Instant,
) -> Vec<(Replica, C)> {
```

`resolve` runs right after the leader proves it leads, and that proof is
what makes the answer knowable: openraft's `ensure_linearizable` waits
until this node has applied every entry committed before its term. So a
failover found applied is done, and one *not* found applied in a later term
than its own never will be. Either way the mark goes, and the replica's
silence starts counting again from now, which can only make the next
failover later. One of the same term that's been waiting half a minute is
proposed again, which is safe because the change is idempotent (`admit`
answers "already applied" for the same failover) and the replica has been
refused all along.

`C` there is a generic: `PendingFailovers<C>` doesn't care what a change
is, only that it can be cloned (`C: Clone`) to propose again. The product
keeps `FailoverChange`s in it; the model keeps the epoch a failover started
from, a `u64`. If you know Go's generics this is the same idea, with one
difference worth seeing: the bound is checked where `PendingFailovers` is
defined, not where it's used, so `resolve` can call `.clone()` without the
compiler having seen a single caller.

The lock follows the order of the review too. `commit` takes the contacts
lock to check the silence and set the mark in one step, lets it go, writes
and waits, then takes it again to settle. Holding a `tokio::sync::Mutex`
across a five-second Raft write would have made every node's renewals queue
behind one failover. The mark does the lock's job for exactly the replica
that needs it.

### The model, extended

`lease_model_tests.rs` now runs the leader's side as the product does. A
failover's entry takes up to two seconds to commit, or (three times in ten)
longer than the leader waits; a leader steps down more often while one is in
flight; and a leader that steps down leaves its entry to Raft, which commits
it with the next leader's first entry or loses it, a coin toss. Each node
keeps its `WriterContacts` and `PendingFailovers` across its own terms, as
the product's `CouncilNode` does, and loses them with its Bun. I3 is checked
at the moment the entry commits, wherever that falls.

Both proptests hold with all of that, and
`an_unknown_outcome_keeps_the_old_home_refused_until_it_is_known` shows the
model catches the mistake the review warned of. It cuts the home off until
the leader decides, then heals it while a twenty-second write is still on
its way. With the product's rule, the home's renewals are refused until the
entry commits. With a knob that clears the mark on the timeout, the home is
granted a fresh lease and starts its database, and the entry lands on top
of it: I3 fails.

### On the new home

Node-2 hears of the failover in its next placement poll, as the target of a
move whose order carries `failover_cut`. Before anything deploys,
`standby::activate` makes that cut the app's live volume. The cut itself is
read-only and has to stay that way, because it's the base the old home will
later be brought up to date against, so the live volume is a *writable*
snapshot of it: `btrfs subvolume snapshot` without `-r`, which shares every
block until the database writes. The steps reuse the cold move's switch,
so a crash anywhere is finished by the next pass: snapshot to the move's
staging name, write its receipt (naming `standby-cut:g4-31` where a move's
names a manifest digest), switch the staging in, record the volume as
provisioned. Until all of that is done the replica is left out of the
pass, so it never starts on an empty volume. And in case the order stops
being listed before then, the new home writes a record of the copy it owes
beside the volume first, and the volume layer refuses to make that volume
empty until the switch deletes it (#3320, told in "A refusal that
remembers" in Moving Day).

Which cut, exactly? The failover names the newest whole cut the council
recorded, `last_whole_cut`, which a standby being replaced keeps until its
successor holds one, so a failover can still start from the copy kept for
it. But the node may have pruned that cut and kept a newer one. Then
`activate` takes the newest whole cut there that's no older than the one
named and copies the same volume (each cut carries the home volume's
identity, a random id in its provisioning record), says so in its log, and
the live volume adopts that identity: it *is* the volume the standby
copied, so the new home's next cut isn't refused as another volume's. The
record keeps the named cut's age as what the failover lost, an upper bound:
a newer cut only loses less. Then the app starts the
ordinary way, under a lease the leader grants at the new epoch.

The ordinary way has a step that could undo the copy. The first time a
container mounts a volume, Bun hands the volume to the container user:
`plan_ownership` asks the record who it was last handed to, and with
nobody there it plans `HandOver`, a `chown` of every file to the container
user and mode 0755 on the root. A Btrfs receive keeps every file's owner,
but a switched-in copy's record named nobody, so the first start on the
new home flattened what the receive had kept. PostgreSQL's entrypoint gives
its data directory to user 999 and sets the root to 0700; after the
failover both were gone, and PostgreSQL refuses a data directory with the
wrong mode. So the home now writes the container user each volume's record
names into the cut (`TakenVolumes::owners`, beside the identities), the
standby keeps it in its receipt (`ReceivedVolume::owner`), and activation
puts it in the move's receipt, which the switch writes into the new
record. The first start plans `Keep`. It comes from the record, not from
the volume's root: that root belongs to 999 while the record names the
image user, and taking 999 would plan a `Rehome` from 999 that hands
PostgreSQL's own files to the image user. A restore and a cold move carry
the owner the same way, in their own receipts.

### When node-3 comes back

Its Bun starts with an empty lease book, so it starts nothing protected
from its checkpoint. Its first renewal is answered `FailedOver`, which
would kill the database if anything were still running it. The move it
hears of as the source fences the replica at the old epoch, on disk, even
though the failover has long since completed: a source normally fences
only while a move is live, and a failover's source is never there for
that. Its volume is renamed aside, `data.move-tombstone-m7-e0`, and unlike a
cold move's tombstone it's never deleted after a day: it may hold the writes
the failover lost (question 8), so it stays listed in `relish volumes` until
an operator removes it.

`relish volumes` has to say so. It first explained every tombstone as a cold
move's, gone a day after the move (#3353), because it only had the name to go
by, and a failover's tombstone is named like any other. The node knows
better: when it sets a copy aside it notes the tombstone in its ledger, and
the note now carries `failover: true` when the order had a failover's cut.
The move guard publishes the ledger in a small map keyed by node name, a
`static` built on first use with `LazyLock` (the standard library's lazy
static, like a `sync.Once` around a Go package variable), and the node's
`GET /v1/volumes` marks each tombstone it finds there as `move` or
`failover`. `relish` then says a failover's is kept until you remove it with
`relish volumes delete`, since it may hold the writes the failover lost. A
tombstone the ledger doesn't know (the node has only just started) gets a
note that covers both cases.

And then it's the standby. Its first copy goes against the base: node-2
sends `btrfs send -p` with the cut it received as the parent, and node-3
receives it against the cut it took itself, which `btrfs receive` finds by
UUID (a received subvolume remembers the UUID it was sent from). Node-3
keeps its own old cuts for exactly as long as that first copy needs them.
If it doesn't come back within two minutes, the leader hands the standby to
another node, which seeds in full.

### A home that's only cut off

The QEMU rehearsal of this chapter's exit test pulled the link on a home and
left it running. The failover went as planned: the standby took both apps
within the minute. Then `relish wtf` called both apps critical. `crashloop`:
`app ex-db/default restarted repeatedly … 8 restarts … run relish rollback
ex-db`. Both were running healthy on their new home.

The eight restarts were the old home's. Its lease ran out, its owner stopped
the app, as it should, and Bun saw an exit. An exit means a restart, so Bun
tried one, the lease book refused it (`default/ex-db-0 is standby-protected
and has no writer lease to start under`), the runtime cleaned up, and the
backoff came round again. Each try recorded a `restart` event, and `wtf`
counts those. A rollback would have changed nothing
([#3351](https://github.com/reliaburger/reliaburger/issues/3351)).

A start the lease refuses isn't a crash, so it shouldn't look like one. We
also didn't want the node to give up on the app: if the link comes back
before the leader fails it over, the same node is still its home, and it
has to start it the moment the lease is granted again. So `retry_restart`,
the one place every restart goes through, now asks the lease book first:

```rust
let leased = instance
    .oci_spec
    .as_ref()
    .is_some_and(|spec| spec.writer_lease);
let refusal = leased.then(|| writer_lease_refusal(id)).flatten();
let Some(refusal) = refusal else {
    self.writer_lease_waits.remove(id);
    return false;
};
let (app, namespace) = (instance.app_name.clone(), instance.namespace.clone());
let created_at = instance.created_at;
if self.writer_lease_waits.get(id) == Some(&created_at) {
    return true;
}
```

`leased.then(...)` gives an `Option<Option<String>>`: `None` if the app has
no lease at all, `Some(None)` if the book would start it, `Some(Some(why))`
if it wouldn't. `flatten` folds the two layers into one, since both kinds
of `None` mean the same thing here: go ahead. The instance stays `Stopped`
with its restart still owed, so the next tick asks again, and a lookup in
an in-memory book costs nothing. Nothing is counted, so `relish apps` shows
no restarts and `wtf` sees no `restart` events.

`writer_lease_waits` is a `HashMap` from the instance to when it was
created, and that's what makes "record it once" one `if`. The first wait
logs `waits for a writer lease to start again` and records one `stop`
event with a new decision, `restart.awaits_writer_lease`, so `relish agent
explain` can say what it means. Every later tick returns quietly. The
entry goes when the book allows the start, and that start is a real
restart, counted as one.

The first version kept a `HashSet` of names. The review of that version
pointed out the hole: an instance retired mid-wait leaves its name behind,
and a later instance under the same name, the replica placed here again
and cut off again, would wait in silence. Keyed by name and creation time,
a note belongs to one instance. Before a new note goes in, notes whose
instance has gone go out, so the map can't grow without bound.

We thought about a `wtf` finding of its own for a node holding such a wait,
and didn't write one. While the node is cut off, `wtf` can't reach it to
ask; once the link is back, the leader's "failed over" answer retires the
instance there. By the time `wtf` could see the wait, it's over.

The rehearsal's second complaint was the old home's journal
([#3352](https://github.com/reliaburger/reliaburger/issues/3352)). Its last
line was from 22:43:55; the next, at 22:48:16, when the link came back.
The owner had stopped the app on time and said so, in `owner.log` beside the
workload, where nobody reading `journalctl` would look. Bun knew too: its
lease book holds every expiry. Nothing in Bun looked, because the only
thing that ever pushed a lease to an owner was a leader's answer, and a
cut-off node gets none.

So the book learned to say when a lease has run out unrenewed.
`take_lapsed` returns each lease that no longer lets its replica run, once,
and a grant clears the mark. The renewal loop calls it after every attempt,
answered or not, and hands the result to the agent with the other pushes as
a third kind, `LeasePush::Lapsed`, which reaches no owner: the agent logs
`writer lease on default__ex-db-0 runs out in 10 s and no leader has renewed
it, so its owner stops it now` and records a `stop` event. To log it on
time, `next_renewal` never sleeps past the next lease's stop moment, and the
loop hands the lapses to the agent *before* it asks the leader. On a cut-off
node that request waits out its timeout; the first version asked first, and
the review caught that the line then lagged the stop by the timeout. Now
the line lands within a second of the owner's own.

Recording the event meant `push_writer_leases` had to `.await` the event
store's lock, so it became an `async fn`, and its one caller, the command
handler, gained an `.await`. Rust makes that ripple visible: calling an
`async fn` without `.await` builds a future and drops it, and the compiler
warns that the future is unused.

The same journal had a stray line after each stop: `container … state
unavailable: the runtime role has no bound command`. That was the leader's
revoke, when the link came back, going to an instance whose workload had
already exited. The rehearsal saw the line once at a start too: an
extension that reached a container between its create and its start, before
its launcher was bound. Both are harmless. A start takes its lease from the
book, and an exited workload has nothing left to fence.

We could have stopped pushing to instances in those states, but the state
Bun holds lags the owner's: an instance still `Starting` in the supervisor
may already have an owner that needs its extension. So every instance still
gets the push, and the runtime says what it found. `role_writer_lease` now
returns `io::Result<Option<u64>>`: `None` when no launcher is bound, or when
the push failed and the launcher's state turns out to be `Prepared`,
`Cancelled` or `Retired`. Only a failed push pays for that state request,
so a normal renewal still costs one request. The runc grill turns `None`
into a new error variant, `GrillError::NoLeaseHolder`, and the agent's
`push_outcome` logs nothing for it.

Why a variant and not a check on the message? The message is for people,
and the next person to reword it would silently bring the noise back. A
variant is part of the type: `match` sees it, and if someone removes it,
the agent's code stops compiling.

Quiet has a cost, though, and the review named it. A start reads its lease
from the book, then binds and starts the launcher. A failover's revoke that
clears the book in that gap finds the launcher `Prepared`, which now means
"nothing to do", and the container starts under the old lease and runs
until that runs out. We could have made a revoke that finds `Prepared` log
loudly, but a log line fences nothing. Instead the runc start reads the
book again once the launcher runs. If the book no longer grants the lease,
`confirm_writer_lease` ends the launcher's lease at once, the owner kills
the container, and the start fails saying why. The order makes it sound: the
revoke cleared the book before it found the launcher `Prepared`, and the
second read comes after the launcher started, so it can't miss the change.
The failed start then takes the path above: no lease, so the instance waits.

The tests: `a_start_the_writer_lease_refuses_waits_and_is_no_restart`
exits a leased instance with no lease in the book, drives the restart loop
three times, and checks no restart was counted or recorded and one
`restart.awaits_writer_lease` event was; then it grants the lease and
checks the instance runs, after one restart.
`a_writer_lease_that_runs_out_is_recorded_when_it_does` pushes a lapse and
checks the `stop` event. In the book,
`a_lease_that_runs_out_unrenewed_is_noted_once_when_its_owner_stops` pins
the once-per-lease rule, and in the renewal loop
`a_lease_that_runs_out_cut_off_is_reported_once` and
`the_next_renewal_comes_by_the_next_stop` pin the timing.
`a_push_to_no_lease_holder_logs_nothing` checks the agent stays quiet, and
`runc_lease_push_with_no_running_launcher_is_no_lease_holder`, under `make
test-linux`, pushes to a real container before its start and after its
lease stopped it. The review's fixes have theirs:
`a_wait_for_the_writer_lease_is_recorded_despite_an_earlier_instances_note`,
`a_lapse_is_reported_before_a_leader_that_never_answers` (a leader that
never answers, and the lapse still arrives within a second), and
`runc_lease_revoked_as_the_container_started_stops_it`, which clears the
book under a running container and checks the second read stops it.

### What the second read mustn't mistake for a revoke

The review of that fix (#3359) found the second read too eager. It asked
the book the same question the start did, `start_lease`, and that refuses a
replica the last placement poll didn't place. A poll can leave a replica out
for one pass while the leader still grants it: the move guard strips a
replica from the poll's answer when it can't switch a moved volume in, and
it checked a moved volume again on every pass, even one it had made live an
hour earlier. One failed check, and a fresh start the leader still granted
was killed, waited out its retry, and started again on the next pass.

There were two fixes, one at each end. At the source, the guard no longer
strips a replica whose moved copy it has already made live in this Bun's
life: the copy is live, and a check that fails later doesn't make it less
so. Leaving the replica out did more harm than the lease: with the app's
only replica gone from the answer, the reconciler retired it. The guard
remembers what it made live in memory only, so a restarted Bun checks
again, and a check that keeps failing there still leaves the replica out
and retires it. Making that memory durable without ever calling an empty
copy live is its own job
([#3398](https://github.com/reliaburger/reliaburger/issues/3398)).

At the other end, the second read asks a different question. `start_lease`
asks "may this replica start here now?", and needs the replica placed.
The new `confirm_lease` asks "has anything ended the lease this start is
running under?":

```rust
pub fn confirm_lease(&self, replica: &Replica, now_ns: u64)
    -> Result<WriterLease, StartRefusal> {
    let entries = self.entries();
    let entry = entries
        .get(replica)
        .ok_or_else(|| StartRefusal::NotPlaced(replica.clone()))?;
    Self::lease_of(replica, entry, now_ns)
}
```

It differs from `start_lease` by one missing `.filter(|entry|
entry.placed)`. The reason that's sound is in how the book treats an
unplaced entry. Any refusal drops the entry's lease, and any answer that
names a replica while it's unplaced removes the entry. So an unplaced entry
that still holds a lease has heard nothing from the leader since its last
grant: no revoke has passed it by. And the lease still runs out on its own
clock, enforced by the owner, as every lease does.

It's conservative, though, not exact. If a renewal answer lands while the
replica is left out, even a grant, the book drops the unplaced entry, and
the next poll places it again with no lease. The second read then refuses,
and the start is killed and retried. We could keep a granted entry across
that answer, but it would mean an unplaced replica renewing for as long as
the leader grants it. A kill that the retry undoes is cheaper than that
second rule.

The process runtime had no second read at all. `ProcessControl::start_leased`
read its lease from the book, launched the owner, and returned. Now it does
what the runc start does, with `confirm_book_lease`: if the book no longer
holds the lease, it asks the owner to revoke it, and the start fails with
`its writer lease ended as it started`. The launch runs in a blocking
closure through `spawn_blocking`, which returns the record. It now returns a
tuple, `(record, from_book)`, because only a start that took its lease from
the book has anything to check: a caller that passes a lease in, as runc's
launcher does, makes its own check. A tuple is the simplest way to bring
two values out of a closure in Rust, and the `let (record, from_book) = ...`
pattern unpacks it in one line, as a Go function's two return values would.

The test for the race holds the owner at its launch. The grill's owner
executable is a shell script that touches a file and waits for a second
file before it `exec`s `bun`. By the time the first file appears, the start
has read its lease. The test revokes the lease in the book, then releases
the script: `a_lease_revoked_while_its_owner_launches_stops_the_workload_and_fails_the_start`
checks the start fails and the workload stops within seconds, and
`a_pass_that_leaves_the_replica_out_while_its_owner_launches_ends_nothing`
takes the replica out of the placement in the same gap and checks the start
goes on. Without the second read, the first test's start succeeded.

The review's third point we kept as it is, with a test to pin why. A grant
that arrives past its own stop moment, more than 50 seconds after its
renewal was sent, records a lapse, and the next such grant records another.
A slow leader can't cause that, because a renewal request gives up after
2 seconds. Only a Bun that stalled between send and answer (a frozen process
or VM) sees one, and then the note is true: that lease had run out before it
arrived. `a_renewal_gives_up_long_before_its_grant_could_arrive_lapsed`
fails if anyone lengthens the request's timeout towards the lease.

### A wait that renews itself

A restore on the operator's word that the home is off waits out the home's
writer lease, and notes the wait's end on the move record
(`MoveChange::WriterLeaseWait`) for `relish move status`. The leader noted
it again whenever the end moved more than 5 seconds. A home that's only cut
off from the operator, not from the council, keeps renewing, and each
renewal pushes the end out by 10 seconds. That was one Raft entry per
renewal, about 60 before the ten-minute deadline cancelled the restore
(#3335).

The fix uses a fact the plan already had: `LeaseCount::renewed`, which says
this leader has granted the home a lease since it took over. For a renewing
home, the wait is noted again only once the noted end has passed:

```rust
noted.is_none_or(|noted| {
    until_unix_ms > noted.saturating_add(LEASE_NOTE_SLACK_MS)
        && (!count.renewed || context.now_unix_ms >= noted)
})
```

That's about one entry per 80 seconds, seven or eight before the cancel.
The cost is a status that can show an end up to a minute early, for a wait
that has no real end anyway while the home keeps renewing. A wait that
lengthens for another reason, a new leader counting from its own takeover,
is still noted at once. Raising the slack to one renewal period, the
issue's first suggestion, wouldn't have done it: the end moves on with
every renewal, so any fixed slack only divides the 60 entries by a
constant. `a_renewing_homes_wait_is_noted_about_once_a_lease_not_once_a_renewal`
replays ten minutes of leader rounds against a home renewing every 10
seconds and counts the notes; before the fix it counted 60. The slow
cluster test that drives a real leader through the same ten minutes counts
them too.

### By hand

`relish volumes failover db --yes` is the same `commit`, with the
operator's name in `requested_by` and gossip's two minutes skipped: the
operator has seen the node is off. The lease's wait isn't skipped (see the
reviews, below), and the home must be dead in gossip's roster. Spike F1 was
blunt about the rest: a paused VM isn't off, and if it's paused for longer
than the lease and then thawed, it writes until its next renewal is
refused.

### What two reviews changed

Two independent reviews of the first version found no way for the
automatic path to make two writers, and five places where it was too
eager or too stuck.

The manual path was the dangerous one. `relish volumes failover --yes`
used to skip the writer lease's wait altogether, on the operator's word
that the home was off, and the only check was that this leader's gossip
table didn't list the home as alive. A leader that had just restarted has
an empty table; a home cut off by a partition is "suspect", not dead, and
still writing for up to a minute. So `--yes` now skips only gossip's two
minutes. The lease's 80 seconds always hold, counted as the automatic path
counts them, and the refusal says how many are left. The home must be dead
or gone in the node's own gossip roster, and the standby alive.

The automatic path was too willing to lose data the app never agreed to
lose. A standby that was dead for a week and came back for a minute could
be failed over onto, losing a week. So the leader now asks, in
`standby::failover::withheld`, how old the copy was when the home was last
heard from (now minus the home's silence, on the leader's own clock) and
leaves anything too old to the operator. We gave it a minute of slack past
`max_loss`, for the time a copy takes to arrive and be recorded, and that
minute was a mistake we shipped
([below](#one-number-not-one-number-and-a-minute)). It also leaves a cordoned home alone: a node someone is draining, or an OS
rollout is rebooting, is planned downtime, and failing over would trade a
known wait for up to `max_loss` of lost writes.

Then the case nobody had thought of. A drain asks for a cold move; the
move is cancelled (the target refused, say), which hands the replica back
to its source at the *next* epoch; and then the source dies. Its standby
holds a perfectly good copy, but it was taken at the old epoch, and
`usable_for` insisted on the current one. The copy was right to be
suspicious of: an epoch change usually means the volume moved. But a
cancelled move never activated, so the volume never left.
`bridged_by_cancels` checks exactly that, epoch by epoch, from the move
records: every epoch between the cut's and the replica's came from a move
that ended cancelled. A forgotten record proves nothing, so it doesn't
bridge.

A failover whose new home can't start the copy (it was pruned, the disk
failed) is held for recovery by the ordinary move loop after ten minutes,
which also stops it counting against the two-at-a-time limit; `relish wtf`
now says `failover-needs-recovery`. And a home whose failed-over volume
wasn't live yet could still answer a standby's "take a cut" with whatever
was at the live path, so the cut handler now refuses until the switch is
done.

One more came from the gate's own lanes. The first version judged the loss
by the cut's age when the failover *activated*, which includes the two
minutes the leader waits before calling the home dead. Nothing is written
in those two minutes, so any app with a window under about three and a half
minutes would have every failover flagged as breaking its promise. The loss
is now measured from the cut to the home's last contact with the leader,
both on the leader's clock, plus the lease a home cut off at that moment
could still write under (`FailoverFacts::loss_bound_ms`): a bound, so the timeline says "up to".
The age at activation stays only for display.

A re-check found three more. A home gossip had forgotten (it reaps a dead
member after a minute) couldn't be failed over by hand by any leader
started since: the roster check refused a node it didn't know. The lease's
wait from the leader's takeover is the real guard, so an unknown home is
now taken as gone. A standby that hadn't said whether it can fence the app
is refused by hand as well as automatically. And deleting an app now forgets
its moves, failover included: the failover's order used to outlive it, so a
new app of the same name landing on the failover's target would have been
handed the old app's copy as its volume.

### What the exit test found

The 0.4.2 exit test cut the power of a home that was also the leader. Seconds
later the new leader logged that the app "won't fail over by itself" because
the standby's node "hasn't said it can stop the app", and told the operator
to run `relish volumes failover` once they knew the home was off. Two
minutes later it failed the app over by itself, as it should have
([#3363](https://github.com/reliaburger/reliaburger/issues/3363)).

It's the same mistake the standby's placement made (["Where the standby
goes"](#where-the-standby-goes)), one layer up. A new leader hears each
node's capability report afresh, and the aggregator drops every report from
an earlier leadership epoch, so for the first few seconds of a term every
node's `writer_lease` answer is missing. The failover loop already had it as
an `Option<bool>`, but `withheld_all` checked `target_fences != Some(true)`,
which folds `None` into `Some(false)`. The check now matches all three:

```rust
match target_fences {
    Some(true) => {}
    Some(false) => reasons.push(Withheld::TargetCannotFence(change.to.0.clone())),
    None => reasons.push(Withheld::TargetNotReported(change.to.0.clone())),
}
```

Both still hold the failover back, so nothing fails over onto a node that
might not be able to fence. What changes is what the leader says.
`Withheld::waits_for_report` is true only for the new variant, and
`withheld_line` in `bun::failover` builds the log line from it: a wait for a
report reads "default/ex-db waits to fail over: lab-2 hasn't reported yet
whether it can stop the app ...", with no command in it. Advice to fail
over by hand is for a reason an operator can act on, and a report due in
seconds isn't one; acting on it would race the leader's own failover. The
manual path makes the same split: `relish volumes failover` onto a node the
leader hasn't heard from yet is refused with "try again shortly", not with
the "can't stop the app" a rootless node gets.

`match` is the reason this is hard to get wrong a third time: with no `_`
arm, adding the variant made the compiler list every place that has to say
something about it.

The fix's review found the other side of "wait for the report": a wait with
no end. A node alive in gossip whose reports never reach the leader (its
Bun wedged, its API port blocked) would have been "not reported yet"
forever, and the log would have promised "within seconds" for a day. So
the `Option<bool>` became an enum of four, `TargetFencing`: `Fences`,
`CannotFence`, `NotReportedYet` and `Overdue { overdue_secs }`. The
aggregator already gave each member a deadline for its state reports,
`stale_since`: one report timeout after its last report this term, or after
the leader started listening or the node joined. The first version of
`Overdue` read that, and the next review pointed out that it answers the
wrong question: a node whose state reports arrive but whose capability
reports don't would never be overdue. So the aggregator now keeps the same
bookkeeping for capability reports alone (`capability_freshness`, cleared
with the term, seeded for each member as it appears) and publishes
`capability_overdue_since`. `fencing_map` reads the capability reports and
those deadlines into one map, copied out of the `watch` in a single
statement, and every caller (the leader's round, the manual failover, the
evidence `relish inspect` and `relish wtf` read) looks nodes up in it. Past
the deadline the reason is `TargetReportOverdue`: "node-2 hasn't sent the
leader its capability report (1m 35s past its deadline) ...; check its
Bun". Still no failover, by itself or by hand.

`relish resilience` and `relish wtf`'s assessment of what a node's loss
would do used to read fencing from the scheduler's cache, which can't tell
"never reported" from "overdue"; the assessment now takes the same map, so
it names an overdue standby exactly as the leader's log does.

Two smaller things came out of the same review. `Withheld::by_hand_possible`
says whether `relish volumes failover` would take the failover despite a
reason; the fencing reasons are the ones it wouldn't, so neither the log
line nor the resilience assessment offers the command when one of them
holds. And the evidence `relish wtf` builds its `failover-withheld` finding
from had passed `Some(true)` for fencing, a placeholder from before there
was anything to pass, so a standby that couldn't fence never showed up
there. It now passes the map, and leaves out only the short wait.

### One number, not one number and a minute

An app says `max_loss = "5m"`. How much can it lose? In 0.4.2 the honest
answer was: almost seven minutes. Not on a normal day, but nothing in the code
stopped it, and the manual said "plus a minute" where it should have said
sorry ([#3385](https://github.com/reliaburger/reliaburger/issues/3385)).

Two minutes had crept in, each for a good reason. The leader allowed a copy to
be a minute older than the window, because a copy takes time to send and
report. And it judged only the copy's *age*, when a home that's cut off goes
on writing until its lease stops it, which is up to a minute after anyone
last heard from it. We'd already counted that second minute in the failover's
record. We just hadn't asked whether it still fitted.

So let's do the sum properly. What can be lost is everything the home wrote
after the cut:

```text
loss <= (when the leader last heard the home - when the cut was taken) + the lease
```

```rust
pub fn loss_bound_ms(taken_unix_ms: u64, heard_unix_ms: u64) -> u64 {
    let lease_ms = u64::try_from(LEASE.as_millis()).unwrap_or(u64::MAX);
    heard_unix_ms
        .saturating_add(lease_ms)
        .saturating_sub(taken_unix_ms)
}

pub fn within_window(taken_unix_ms: u64, heard_unix_ms: u64, max_loss_ms: u64) -> bool {
    loss_bound_ms(taken_unix_ms, heard_unix_ms) <= max_loss_ms
}
```

It's three lines of arithmetic, and it's worth being fussy about them. The
lease runs from when the home *sent* its renewal, which is before the leader
heard it. And the owner kills the app five seconds before the lease ends, yet
we count all sixty. Those five seconds are for what the sum can't see: a clock
drifting over the lease, a kill that takes a moment, and wall clocks on two
nodes that NTP keeps close but not equal. We assume they're within about three
seconds of each other. If yours aren't, fix NTP first.

`withheld_all` asks `within_window` before the leader decides. The council
asks again in `admit`, for automatic failovers only: someone may have lowered
the window while the entry was on its way, and a promise that one node checks
is a habit, not an invariant. An operator can still fail over past the window.
Losing six minutes of writes may well beat losing the evening, but that's a
person's call.

Now, a stricter rule is easy to write and easy to make useless. If a healthy
standby's copy doesn't fit, no app ever fails over by itself again, and we've
"fixed" the loss by removing the feature. How old does a healthy copy get? A
new one starts every half of `max_loss`. It's picked up on a two-second poll,
sent, and reported on the next poll. And when the home was *also* the leader,
its successor can't know when it was last heard from, so it counts from its
own takeover, a few seconds later. The other half of the window has to hold
all of that and the lease:

| | |
|---|---|
| Polls and the report | 5 s |
| Sending the copy | 15 s |
| A new leader takes over | 10 s |
| The writer lease | 60 s |
| **Half the window** | **90 s** |

Twice 90 seconds is three minutes, and that's the new minimum. It was one
minute, which couldn't work: a 60-second lease alone filled it. The constant
is written as the sum, so changing the lease changes the minimum:

```rust
pub const MIN_MAX_LOSS: Duration = Duration::from_secs(
    2 * (COPY_POLLS.as_secs() + COPY_SEND.as_secs() + LEADER_TAKEOVER.as_secs() + LEASE.as_secs()),
);
```

That works because `Duration::from_secs` and `as_secs` are `const fn`:
functions the compiler can run while it compiles, so their results can
initialise a constant. In C you'd reach for a macro here, and in Go or Python
you'd compute it at start-up. Rust checks the arithmetic at build time, and an
overflow is a compile error.

The sum also found a bug in the copy loop. It counted the interval from when
the last copy *arrived*, so a copy that took 15 seconds to send made the next
one 15 seconds late, and then took 15 seconds itself. The sending time counted
twice. `CopySchedule` now counts from when the copy was asked for. It keeps
the *first* ask when one fails, because the home hands a retry the cut it
already took:

```rust
.unanswered
.get_or_insert(asked);
```

`Option::get_or_insert` fills the option only if it's empty and leaves it alone
otherwise: Python's `setdefault`, for one value.

The warning had to move as well. It used to say a copy was stale once it was
older than `max_loss`, which is now a minute after the app has already lost
its automatic failover. `late_copy_ms` picks an age at least 70 seconds before
that, because that's how long an alert can take to fire: ten seconds to
collect, then two evaluations thirty seconds apart. Under five minutes there
isn't room. Seventy seconds before a three-minute window's copy is too old,
a healthy copy is only 50 seconds old. We first split the difference, at 110
seconds against 120, and the review asked what that bought. Nothing: an alert
ten seconds early is still a minute late, and a send of 16 seconds would have
put a note under `relish apps` at every copy. So with a short window, late
means too old, and the manual says so.

The review found two more things, and both were about *whose clock*.

The leader clamps a cut's time to its own clock when it records it, so we'd
written that a home with a fast clock could only gain the seconds a copy takes
to arrive. True, unless the home is the leader. Then both stamps come from
the same wrong clock. Say it's ten minutes fast, its copies have failed for
nine minutes, and it dies. The next leader reads a cut dated a minute into
the future, works out a loss of under a minute, and fails over, losing nine.
There's a third clock to ask, though. The standby knows when it asked for
that cut, and it asked *before* the home took it. So it reports the earlier of
the two:

```rust
pub fn reported_taken_ms(home_unix_ms: u64, first_asked_unix_ms: Option<u64>) -> u64 {
    first_asked_unix_ms.map_or(home_unix_ms, |asked| asked.min(home_unix_ms))
}
```

`map_or` takes the value for `None` first and the function for `Some` second.
It reads backwards until you've seen it a few times. The minimum can only make
a copy look older, which is the safe way to be wrong. "First asked for *that*
cut" took some care: the home hands out the same cut again for up to an
interval and then takes a new one, so the schedule remembers which name the
home answered with, and starts afresh when the name changes. It also holds on
to an ask while its copy is arriving, even if the order is missing from a poll
in between. One fast clock can't hide a loss now. Two can, if they're the
home's and the standby's. So can a new leader whose clock is slow, and so can
a standby that forgot when it asked, because its Bun restarted in the middle
of the copy, or because the copy finished during a poll where the order was
missing. We wrote those down in the manual rather than add a clock protocol.

The other was ours to find, and we found it writing the test for the notice.
`relish wtf` judged a copy by its age *now*. While the home is up that's the
same thing. Once it's dead, nothing is being written, yet the copy goes on
ageing, and within a minute or two of the crash wtf announced that the leader
wouldn't fail the app over and suggested doing it by hand, while the leader sat
there about to do it. A stricter limit made the false alarm more likely.
It's the leader that answers that question, so now it gives its own number:
when it last heard from the home.

Our first version of that had a bug of its own. To read the number it called
`observe_term`, which starts the count if the term is new, and the failover
waits from that same count. So someone typing `relish wtf` could start the
clock, a moment before the node had really won the term. A read mustn't do
that. `silence_in_term` takes `&self`, not `&mut self`, so the compiler now
refuses any write inside it, and a term nobody has counted in yet reads as
"heard from just now".

What does it cost? Lose the home, and then lose the leader while it's waiting
out the two minutes, and the new leader counts from its own takeover, up to two
minutes late. With a short window the sum no longer fits, and the app waits
for a person although its copy was fine. 0.4.2 would have failed it over. We
could have the council remember when each home went quiet, so that a new leader
needn't guess, but that's a new thing to keep in Raft and to get right, for the
second fault in a row. An app that cares can state eight minutes or more.

The proof is in the lease model from the start of this chapter, extended
rather than copied. The standby now copies the volume the way the product
does, the nodes' wall clocks disagree by up to three seconds, and the model's
app writes for as long as it runs, so the model knows the *true* loss of every
failover. A fourth invariant, I4, compares three numbers: the true loss is no
more than the record says, and the record says no more than `max_loss`. A
second property kills the home of a healthy cluster at a random moment, leader
or not, at exactly three minutes, and insists that it fails over. The two pull
in opposite directions, which is the point: one rule that never fails over
satisfies the first, and one that always does satisfies the second.

- `no_automatic_failover_loses_more_than_the_window` is I4 under every fault
  the model has, with random windows and sending times.
- `a_healthy_standby_always_fails_over_at_the_shortest_window` is the other
  property.
- `one_clock_minutes_ahead_never_hides_a_loss` is I4 again with one node's
  clock up to twenty minutes fast, leading or not, and
  `a_leading_home_with_a_fast_clock_cant_pass_off_an_old_copy_as_fresh` is the
  review's example. Without the standby's own time it loses 600 seconds
  against a record of 70.
- `a_minute_of_slack_loses_more_than_the_window` puts 0.4.2's slack back and
  checks that the model objects. `the_window_is_reached_and_held` checks that
  the runs have failovers, withheld ones, and losses near the limit, so the
  first property isn't true for want of trying.
- `the_leader_fails_over_only_when_the_whole_possible_loss_fits_the_window`
  and `the_council_refuses_an_automatic_failover_that_may_lose_more_than_the_window`
  pin the edge to the millisecond.

### What the tests check

- `a_failover_activates_the_standbys_cut_in_one_entry` and its refusals
  (`a_failover_without_a_usable_cut_is_refused`,
  `a_cut_of_an_earlier_epoch_is_no_use`) apply the entry to desired state;
  `the_same_failover_twice_changes_nothing` is the idempotence a retry
  rests on, and `a_failover_is_not_a_new_volume_elsewhere` the pin above.
- `after_a_failover_the_old_home_is_told_so_and_the_new_one_is_granted`
  runs the writer lease's grant decision on the result.
- `the_leader_fails_over_only_onto_a_copy_within_its_window`,
  `a_planned_downtime_waits_rather_than_fail_over`,
  `a_cancelled_move_leaves_the_copy_usable` and
  `a_failover_that_never_starts_needs_recovery_and_stops_counting` cover the
  reviews' items, and through the API
  `a_failover_by_hand_waits_out_the_lease_and_needs_the_home_dead` and
  `the_leader_leaves_a_week_old_copy_to_its_operator`.
- `the_leader_fails_over_the_longest_dead_first_a_few_at_a_time` is the
  storm rule, and `a_held_back_standby_is_failed_over_only_by_an_operator`
  keeps the leader away from a copy kept for a volume the app no longer
  runs on.
- `an_unknown_outcome_keeps_refusing_until_it_is_known` and
  `a_renewal_during_a_failover_is_refused_and_after_it_reads_what_it_committed`
  test the lock order and the pending outcomes directly.
- Through a real in-memory council and the API,
  `the_leader_fails_over_a_dead_silent_home_onto_a_live_standby` runs the
  leader's round against gossip states, and
  `a_failover_by_hand_needs_the_operators_word_and_a_whole_cut` the manual
  path, down to the old home's renewal being refused.
- `a_fresh_leader_waits_for_the_standbys_report_and_never_advises_a_failover_by_hand`
  runs two rounds of a new leader that has no capability reports, checks it
  wrote nothing and logged a wait with no command in it, then hands it the
  report and checks the next round fails over;
  `a_standby_not_heard_from_yet_is_a_wait_not_a_refusal`,
  `a_standby_whose_reports_are_overdue_is_named_as_a_problem` and
  `the_fencing_map_reads_reports_and_their_deadlines` check the reasons and
  where they come from; `the_withheld_line_advises_a_failover_by_hand_only_when_one_would_work`,
  `a_standby_that_cant_fence_or_hasnt_reported_isnt_offered_by_hand` and
  `failover_evidence_names_a_standby_that_cant_fence` and
  `a_standby_whose_capability_report_is_overdue_is_named_by_the_assessment`
  what each reader says;
  `capability_reports_are_overdue_only_past_their_deadline` runs the real
  aggregator through a fresh leader, a late joiner and a node whose state
  reports arrive without capability reports; and through the API
  `a_failover_by_hand_onto_a_node_that_cant_fence_or_is_silent_is_refused`.
- `standby::activate`'s tests crash it after each step with plain
  directories, and `a_pruned_cut_gives_way_to_a_newer_one_of_the_same_volume`
  checks the fallback and its refusal of another volume's cut, and `btrfs_failover_activates_the_received_cut_and_sends_back_against_it`
  runs it on real Btrfs: a seed and an increment, the failover's writable
  snapshot, a write on the new home, and the incremental send back to the
  old home against the base.
  `btrfs_a_failed_over_volume_keeps_its_files_owners_through_the_first_start`
  copies a volume whose files belong to a service user through the home's
  API, fails it over, and checks the first start keeps every owner and the
  root's 0700, and that a volume never handed over is still handed over.

## Restore: a move whose source is an archive

Picture the standby gone too. The home node is a smoking Wyse, the node that
held the standby copy has a dead eMMC, and all you have left is last night's
archive in a bucket. Before 0.4.2 that archive was write-only: the snapshot
schedule uploaded it, and getting it back meant downloading it, finding the
key, unpacking it by hand on some node and hoping you'd put it where the app
would look. Group 1 made archives readable. This part makes them useful:

```sh
relish stop db
relish snapshot restore db --from s3://backups/volumes --to node-2
```

The interesting thing about restore is how little of it is new. Chapter 20
built cold moves: a record in the council that walks through phases, a target
that fills private staging beside the volume, a receipt once the copy is
whole and durable, and an activation that switches the staged copy in by
rename and hands the replica a new ownership epoch. Every hard question about
a move (what if the target crashes mid-copy? what if the old home comes back?
what if the leader changes?) has an answer already, tested by a model and a
pile of crash tests. A restore asks exactly those questions. The only thing
that's different is where the bytes come from.

So a restore *is* a move. `MoveMode` gains a second variant, and the record
gains the archives:

```rust
pub enum MoveMode {
    #[default]
    Cold,
    Restore,
}

pub struct RestoreSource {
    pub from: String,                   // the object store
    pub archives: Vec<RestoreArchive>,  // one per volume
    pub failure: Option<String>,        // the reader's code, if it failed
}
```

The record's `source` stays: it's the volume's old home, whose copy becomes a
tombstone once the restore activates, the same as a move's source copy. For
an app that never ran on this cluster (the clean-machine restore, group 7)
there's no home, and the source is the target itself.

### What changes, phase by phase

The council admits a restore with its own rules. A cold move needs its
replica placed on its source and a node transport to pull the volume over; a
restore needs neither. Instead it needs an app with managed volumes and one
replica (each replica keeps its own copy, and an archive is one copy), one
archive for every volume, and nothing running the app. The council decides
from desired state alone, so it can check "stopped" but not "dead": whether
the home is alive is gossip's to say, and the leader checks it before it
proposes. That's why the admission and the API split the rule between them.

The admission picks its rules with a `match` on a tuple:

```rust
let fingerprint = match (mode, restore) {
    (MoveMode::Restore, Some(restore)) => {
        self.admit_restore(replica, source, target, restore, admission)?
    }
    (MoveMode::Cold, None) => self.admit(replica, source, target, *transport, admission)?,
    _ => return Err(MoveRefusal::RestoreMismatch),
};
```

Matching on `(a, b)` builds a tuple on the spot and matches both halves at
once, which reads better than two nested `if let`s. The last arm, `_`,
catches the two combinations that make no sense (a restore with no archives,
a cold move with some), and since `match` must be exhaustive the compiler
wouldn't let us forget them.

The leader's plan (`moves::plan::next`) changes in three places:

1. **Before activation, the app must stay quiet.** A cold move is cancelled if
   its replica leaves its source. A restore is cancelled if the app is
   started again while its home is alive, or placed on some other node:
   either way something could be writing to the copy we're about to replace.
2. **A dead home needn't fence, on your word.** A cold move whose source
   dies before it fenced the replica is cancelled, because the source holds
   the only copy. For a restore, a dead home is the whole point, and that's
   exactly where the opening of this chapter bites: "dead" to gossip only
   means gossip can't see the node. A home behind a broken switch looks the
   same, and it keeps running PostgreSQL for the clients on its side. These
   apps have no writer lease (that's for standby-protected apps), so nothing
   would stop it. Our first version took gossip's word, and the review
   caught it. Now the leader goes on without the home's `Fenced` report only
   when the operator has said the home is powered off:
   `relish snapshot restore db ... --node-is-off node-1`. The statement must
   name the home, the API refuses it for a node gossip still sees, and the
   record keeps it, as do the audit trail and the timeline, so the
   post-mortem knows whose word let the restore go on. A live home (an app
   you stopped) still fences first, as a cold move's source does, so its
   runtime has really let go of the volume.

   The API and the leader also have to agree on when a node is dead. The
   API asks gossip, which loses a node in seconds; the leader's move loop
   calls a node down only after watching it for 30 seconds of its own. A
   restore requested in between was admitted and then cancelled with "its
   home is up". So the leader now holds a running app's restore for up to
   two minutes (`RESTORE_HOME_GRACE_MS`, which a test keeps above the
   leader's `DOWN_AFTER`) before it believes the home is really back.

   The clean-machine drill then timed it. Each restore from a dead home sat
   in `requested` for 30.4 seconds before its target took it, while the
   download, the check and the unpack together took two to four. The
   homes had been dead for minutes. But the leader's clock for "dead for
   30 seconds" only started when a move first named the node, so every
   restore from a new dead home waited the whole delay again (#3310).

   Our first fix had every node note, once a round, which members gossip
   calls dead, and start a node's clock there. It made the test pass in
   1.8 seconds, and it was wrong. The move loop read the membership watch
   the scheduler uses, and that watch lists only live members: a node
   that goes Dead simply drops out of it. So the loop never saw anyone
   die. Every missing node fell back to "gone since this Bun started", and
   on any Bun up for 30 seconds a single fresh Dead verdict made a node
   down at once. The review caught it before it merged. Our own test was
   the clean-machine case, a home dead for a long while, so it couldn't
   tell the two apart.

   The second version reads gossip's roster instead, which still lists
   Dead and Left members until gossip reaps them. `Watch::watch_members`
   times a node from the round gossip first calls it dead. For a node the
   roster no longer lists at all, it uses the last time this Bun saw it
   alive or suspect. Gossip removes down members after its cleanup
   timeout, and sometimes at once, so the roster alone can't be trusted
   to remember a death. Only a node this Bun never saw alive, as a
   recovered council's lost machines aren't, counts from the Bun's first
   look at a roster that lists anyone. An empty roster, before gossip
   starts, starts nothing, and until the loop has seen a roster it calls no
   node down at all (`Watch::on_gossip`). The clocks also outlive a change of leader,
   since they're the Bun's view of gossip, not of its lead.

   Two cluster tests pin the difference down. In the first, a restore is
   requested five seconds after its home died, on Buns that have run for
   longer than 30 seconds. It waits out the rest of the delay. In the
   second, the two surviving nodes restart, so neither Bun ever saw the
   home alive. Once they've watched gossip for 30 seconds, a fresh node
   takes the restore in under two seconds: one pass of the target's
   reconcile loop (every two seconds) and one leader round (every second).
   An app with a standby is the exception, and it cuts the other way. Its
   home runs it under a writer lease, so a cut-off home *does* stop it, but
   only once the lease runs out, up to a minute after the last renewal.
   Gossip calls a node dead in seconds and the leader calls it down 30
   seconds later, so with a small archive the target used to activate and
   start the app 30 to 40 seconds after the home's last renewal: two
   writers, on the operator's honest word. The statement can't be safer
   than that word, but it doesn't have to be less safe than the lease. So a
   restore that skips its home's fence, for an app under a writer lease,
   now waits in `state-ready` until the leader has granted the replica
   nothing for the lease and its margin (80 seconds), counted from its last
   grant or from the leader's own takeover, exactly as a failover counts.
   The target unpacks the archive meanwhile, so a big archive hides the wait
   entirely.

   The check and the refusals are one step. `WriterContacts::try_begin_restore`
   calls the same `try_begin_failover` a failover does, under the lock the
   renewal handler holds: if the silence is long enough, every renewal of
   that replica is refused as failing over from that moment, so the home
   can't slip a renewal in between the check and the activation. The
   refusals end only when applied state says how the activation ended
   (`settle_restore`), and the fence lives in the writer contacts on the
   council node, so it outlives the lead: a leader whose write timed out
   keeps refusing until it has read the answer.

   That memory needed one more step, which the review found. Say a leader
   begins the activation, loses its lead before the write's outcome, and
   another leader cancels the restore. The app runs on its home again.
   When the first node leads again, the home's next renewal can arrive
   before the move loop's first round, find the old fence and be told the
   replica is failing over, which revokes a healthy home's lease. So the
   renewal settles its own replica's fence from the state it reads after
   the leadership proof (`PlacementView::latest_move`), before it answers.
   A node's applied state only moves forward, so that read can't drop a
   fence for an activation that might still commit. Failover's own pending
   writes keep their stricter rule.

   The plan stays pure: it gets a `LeaseCount` in its context, holds while
   there's time left, and notes the end on the record once
   (`MoveChange::WriterLeaseWait`) so `relish move status` can say
   "waiting 42s for node-1's writer lease to run out". A home that keeps
   renewing isn't off, whatever anyone said, and the ten-minute deadline
   cancels the restore saying exactly that. The wait can also outlast the
   deadline with no renewal at all, when leaders keep changing (each counts
   from its own takeover) or a recovered council's hold runs; then the
   reason says so, and to try again.

   Two smaller things came out of the same review. The target must report
   the `writer_lease` capability, which the restore's fit check already
   asks the scheduler (`NoWriterLease`); a handler with no scheduler to ask
   refuses an app with a standby by name rather than skip the check. And a
   restore onto the app's own
   standby makes the old home the new standby seeded in full, not from the
   last common cut: the volume is the archive's now, and descends from no
   cut either node holds.
3. **A failed archive cancels with its code.** The target reports
   `RestoreFailed { code, reason }`, and the leader cancels the restore with
   `MoveChange::RestoreFailed`, which records the reader's code on the
   record. `relish move status -o json` shows `restore.failure: "wrong_key"`,
   say, and an agent can tell a missing key from a corrupted archive without
   parsing English.

Everything after activation for a running app is the cold move's code,
untouched: the target switches the staged copy in before the replica can
start, reports `Started` and then `Healthy`, and the old home renames its
copy to a tombstone.

A stopped app is different. Our first version un-stopped it at activation,
reasoning that you only stopped it to protect the old copy. The review
pushed back, and it was right: a restore that quietly starts a database
you stopped is a surprise, and surprises during a recovery are how a bad
day gets worse. So a restore leaves the app in the run state it had.
Activation makes the target the stopped app's home (its
`last_placed_nodes`) and places nothing. With nothing to start, the target
has nothing that would report `Started`, so it reports `Switched` once the
restored copy is at the live path, and the restore completes on that. The
completion message, `relish move status` and the manual all say the same
thing: apply the app again to start it, and it starts on its new home.

### Unpacking into a volume that already exists

Group 1's reader restored into a directory it created itself, and refused to
touch one that already existed. That's the right rule for a person running a
restore by hand, but a move's staging isn't a plain directory. On a Btrfs node
it's a subvolume carrying the volume's quota; on a root node with a sized
volume it's a mounted loop image. The target has to make it the way it makes
the volume, or the restored copy would land without its size limit. So the
reader grew a second entry point, `restore_into_staging`, which unpacks into
an *empty* directory the caller made, and checks that the manifest is for the
volume the caller expects (`other_volume` if not). On failure it empties the
staging and leaves it for its owner, the move, to discard.

The target runs it in the background, one task per restore, as a cold move's
import:

1. Make the staging (`prepare_move_staging`) and empty it. An earlier attempt
   that crashed before its receipt left nothing worth keeping.
2. Check before trusting anything: the store URL (no credentials, no
   presigned query, since the move's record is readable by any unscoped
   token), then
   the archive's header and the manifest's authentication, from a ranged
   read of at most a few hundred bytes. Only then do the manifest's sizes
   mean anything, so only then does the target check the archive fits: its
   files in the volume's size (`volume_too_small`), the spool and the files
   in the free space (`no_space`). A full disk doesn't empty itself, so
   neither is retried. The review caught both orders the other way round: a
   tampered manifest's `archive_bytes` used to size the download before its
   tag was checked.
3. Download the archive beside the staging, check its length and digest,
   then unpack it, counting bytes as it goes, so the leader's stall deadline
   sees a large restore making progress rather than a stuck one. It counts
   the files, directories and links it makes as well, into the same
   `ImportProgress` a cold move's copy uses, whose two counters are each an
   `Arc<AtomicU64>`: the archive reader runs on a blocking thread and holds
   its own clone of each, so neither side needs a lock. Before it did, a
   restore's note read "0 entries" all the way through.
4. Sync every file and directory, then write the receipt, durably.

A store that keeps failing makes the copy start again, from zero, as a cold
move's does, and the sixth start cancels it. For a restore the reason names
the store and says to check it and run the restore again, since a flaky
bucket, not the target, is the usual cause.

The receipt is the commit point. Without one, the staging is nothing, and the
next pass starts again. With one, the restore is done here, and activation
may switch it in. A restore killed anywhere leaves the old volume or the new
one at the live path, never a half-unpacked one: that's exactly the guarantee
the cold move already had, for the same reason.

The receipt also carries the archive's `owner`, the container user the volume
was last handed to, into the volume's record. Without it, the first start
would see a volume that had never been handed to anyone and chown the whole
tree to the container user, flattening any per-file owners PostgreSQL had set
inside it.

### Where the key comes from

Archives are sealed with the master key, so the target needs it. Bun already
derives an `ArchiveSeal` at start for the snapshot schedule; now it also
registers it for restores:

```rust
fn seals() -> MutexGuard<'static, BTreeMap<String, ArchiveSeal>> {
    static SEALS: OnceLock<Mutex<BTreeMap<String, ArchiveSeal>>> = OnceLock::new();
    SEALS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
```

A `static` in Rust must be built at compile time, and a `BTreeMap` behind a
`Mutex` can't be. `OnceLock` fills that gap: `get_or_init` builds the value
the first time anyone asks and hands everyone the same one after. It's the
standard library's answer to what Go does with `sync.Once` and C does with a
pthread once-control. The map is keyed by node name, so the several nodes of
an in-process test cluster each get their own seal. This is one of the few
places a `std::sync::Mutex` is right: every use is a short read or write that
never waits on anything, so it's never held across an `.await`.

A node with no master key can't open an archive, and never will. It says so
before anything stops, with the code `no_master_key`, and the leader cancels
the restore.

### Which archives

Without `--archive`, `relish` picks the archives itself: the newest snapshot
with a readable archive for every volume, so the volumes come back from one
moment. The first version took "every volume" to mean every volume the store
holds archives of. The QEMU rehearsal of the exit test showed why that's
wrong (#3350). After a failover, the old home's copy sits beside the volume as
`data.move-tombstone-m1-e0`, with its provisioning record, so it looks like a
volume to anything that lists the node's volumes by their records. The
snapshot schedule does exactly that: it has no spec to go by, only the disk.
So every five minutes it snapshotted the tombstone and uploaded it as one of
the app's volumes, and the restore then wanted an archive of the tombstone
too, which no snapshot of the live volume had. The default restore failed in
the one story 0.4.2 is about: a node dies, the app fails over, you restore.

Two fixes, one at each end. The node has `VolumeManager::own_volumes`, the
provisioned volumes less every copy a move kept aside (a tombstone, a leftover
staging named `.move-orphan-`, a restore's `.move-displaced-` copy), and the
schedule and `relish snapshot create` take only those; naming a kept-aside
copy to `relish snapshot create --volume` is refused. Leaving copies out by
name only works if no real volume has such a name, so `relish apply` now
refuses a managed volume whose mount path ends like one: it would otherwise be
an app's volume that's never backed up and never restored, without a word. And `relish` now asks
the cluster for the app's spec and picks one archive per volume the spec
declares, ignoring archives of anything else. That second half matters even
with the first: a store written by an older build still holds the tombstone
archives, and a volume the app no longer declares leaves its old archives
behind too. `choose_archives` takes the declared volumes as a slice,
`&[String]`, a borrowed view of the caller's `Vec`, so the tests hand it a
literal list and the command hands it the spec's.

The same rehearsal caught the error's prefix. `relish snapshot restore
--from` reported its failures through the `Recovery` variant of `RelishError`,
whose message starts "council recover failed:", because the two commands were
written side by side. Each now has its own variant, so the message names the
command you ran. And because `relish` now reads the spec first, an app that
isn't applied answers 404 there; `relish` says what the cluster's own refusal
says, "apply it first, stopped if you like", rather than the bare 404.

### An archive from a home that had moved on

The Wyse exit test found the next hole (#3367). We pulled the cable on
`wyse-2`, and the leader failed `ex-db` over to `wyse-3` within the minute.
`wyse-2` didn't know. Its snapshot schedule kept going, every five minutes,
of a volume nobody wrote to any more, and when the cable went back in it
uploaded the lot. `relish snapshot list` showed `wyse-2` archives taken at
20:51:52 and 20:56:52, after the failover. A restore picks the newest
snapshot, so a restore run in the 40 seconds before `wyse-3`'s first sweep
would have put the stale copy back and thrown away every write the new home
had taken. That run got lucky: the new home's archive was already there when
the stale ones arrived. A cut shorter than the snapshot interval wouldn't be.

A scheduled snapshot is a claim: this was the app's data at this moment.
Only the app's home can make it. Again there are two fixes, one at each end.

The node now asks before it snapshots. The placement reconciler, after every
poll it acts on, records which apps the leader places on the node and which
of them has a standby, and the sweep checks each app against that before it
touches its volumes:

```rust
pub enum SnapshotScope<'a> {
    Everything,
    Placed {
        placed: Option<&'a PlacedApps>,
        leases: &'a LeaseBook,
        now_ns: u64,
    },
}
```

`'a` is a lifetime parameter: the enum holds references, and the compiler
needs to know they outlive it. Bun builds one for each sweep from the
reconciler's latest record and the process's lease book. A Bun with no
cluster gets `Everything`. A cluster node gets `Placed`, and snapshots an app
only if the leader placed it there and, for an app with a standby, only while
`LeaseBook::leases_app` says a replica of it holds a lease that would still
let it run. That last check is the one that matters for a cut-off home. Cut
off, it hears nothing from the leader, so its record of the placement goes
stale and still says the app is its own. But its lease runs out 40 to 60
seconds after the cut, before the leader may fail the app over, and the
snapshots stop when the writes do. A Bun that has just started has no record
at all (`None`), and snapshots nothing until the leader has answered.

The sweep does its disk work inside `spawn_blocking`, whose closure must be
`'static`: it may outlive the function that spawned it, so it can't borrow
anything from it. A `SnapshotScope<'a>` borrows, so it can't go in. Instead
`settle()` turns it into an owned `SettledScope` first, a verdict for every
app placed here, taken at one instant. The sweep takes that, and a clone of it
moves into the closure. It also means a sweep that takes a while judges every
app by the same moment.

Our first version left it there, and the review found what that cost. The
example schedule is daily. If the leader happened to be unreachable for a
minute when the sweep fell, the lease had run out, and the app had no archive
that day although its node was healthy again seconds later. So each
`SkipReason` now says whether it may pass (`may_pass()`: no lease, or no
answer yet), and the loop keeps those apps in a set and looks again every
minute:

```rust
let regular = tokio::select! {
    biased;
    _ = shutdown.cancelled() => break,
    // ... a stopped app's last snapshot, below ...
    _ = ticker.tick() => true,
    _ = tokio::time::sleep(SWEEP_RETRY), if !waiting.is_empty() => false,
};
```

`select!` normally polls its branches in a random order, so that a busy one
can't starve the others. `biased` makes it go top to bottom. We need that
here: when the regular sweep and a retry fall due together, the regular sweep
must win, since it takes the waiting apps too, and the other order would
snapshot them twice. The `if` after a branch is a precondition: with nothing
waiting, that branch is off. A retry sweeps only the apps that waited, so no
app gets a second snapshot.

#### The last snapshot of a stopped app

A stopped app isn't placed anywhere, so the same rule dropped it from the
sweeps. We wrote that off as harmless, "since nothing writes to it". The
review disagreed, and it was right: with a daily sweep, an app stopped 23
hours after the last one has 23 hours of writes in no archive, and used to get
them archived an hour later. Now its node takes one last snapshot.

The hard part is knowing that it may. The node sees only that the app has left
its placement, and it can leave for many reasons: a stop, a move, a failover
while the node was cut off, a delete. The writer lease can't tell either,
since a stopped app has none. So once the replica has stopped, the reconciler
asks the leader for the app's row in `/v1/diagnostics/apps`, and takes the
snapshot only if the app is stopped, this node is still the home of its
volumes, and no move holds the copy. A cut-off home can't get that answer. A
home that comes back after a failover gets one that names another node, even
if the app has been stopped there since.

It also had to survive a restart of Bun between the stop and the snapshot, and
that came down to order. The reconciler keeps a checkpoint of the apps it
owns, and forgets one only when its retirement is confirmed. We put the
snapshot between the two:

```rust
if confirmations.is_empty()
    && self
        .final_snapshot(leader_url, &id(&key), last_snapshots)
        .await?
        == LastSnapshotStep::Unsettled
{
    forget_convergence(applied, key, self.checkpoint_path).await;
    continue;
}
let mut next = applied.clone();
next.remove(&key);
```

`final_snapshot` returns `Option<LastSnapshotStep>`. The `?` deals with the
`Option`: `None` means Bun is shutting down, and the function returns. What's
left is one of two values. `Unsettled` means the leader couldn't be asked, or
the snapshot failed, so the app stays in the checkpoint and a later cycle
retires it again, which does nothing to a stopped app and leads back here. A
Bun that restarts finds the app still in its checkpoint and does the same. No
new file, and no new field in an old one.

#### The stop that wasn't called one

`relish stop` isn't the only way to stop an app where it is. `relish drain
--force` does it to every app whose data can't leave the node, and the second
review found that those had lost their archive altogether. The scheduler drops
the placement, so the sweep skips the app, and the council doesn't call it
stopped, so there was no last snapshot either. Before our fix the sweep had
still taken it.

Dropping the `stopped` test wouldn't have been enough. Take an app with two
replicas and drain one of their nodes by force. The app's placements and homes
then name the other node only, and from the drained node that looks exactly
like having been moved away. The council does know better: the drain's record
lists each replica it stopped. So the leader's row for an app gained a field,
`force_stopped_on`, and the node checks that as well.

A drain can stop a replica for more than one reason, and only data left on the
node deserves a snapshot. `Blocker`, the enum that names the reason, answers
that itself:

```rust
pub fn leaves_data(self) -> bool {
    match self {
        Blocker::ManagedVolume | Blocker::HostPath => true,
    }
}
```

There's no `_ =>` arm, on purpose. Rust refuses a `match` that doesn't cover
every variant, so whoever adds a third blocker can't build until they've said
which kind it is. A wildcard would have answered for them.

The drain's record had a blind spot of its own. It said what the drain did,
and kept saying it until the node was uncordoned, even if an operator had
restored the app onto another node meanwhile. The copy here is then an old
one. At first we had the leader look through its list of moves, and leave out
a node that the latest one took the replica from.

Writing that down raised a worse question: what else reads that record? The
scheduler does. It takes the stops away from the count the app asks for, so
that nothing starts the app again on an empty volume. One replica wanted, one
stopped, none to run. So restore the app onto another node while the drain is
on, and the scheduler's next pass stops it there too. We wrote the test before
believing it, for a restore, a cold move and a failover, and all three ended
with the app on no node at all.

The stop has to end when the replica is handed on, and the obvious way was to
ask the list of moves again, after every entry the council applies. We tried
that against the tests, and it was wrong twice. The list has a move from the
moment it's asked for. The stop went with the request, so nothing held the app
stopped while its archive was still being fetched, and a restore that was
cancelled left it that way. And an old move looks like a new
one: an app that moved off a node last month, came back when its new home was
decommissioned, and is now stopped by a drain has "left this node" as its
latest move, so the drain couldn't hold it at all.

So we end it in the one entry where the replica changes hands, next to the
line that writes its new placement:

```rust
if let crate::moves::Applied::Activated { replica, target } = applied {
    crate::cluster::drain::end_forced_stop(&mut self.state, &replica);
    // ... place the replica on the target ...
}
```

`if let` with a pattern on the left both tests and takes apart: the block runs
only for the `Activated` variant, and `replica` and `target` are its fields.
There's no moment at which the app is placed on the new node and still counted
as stopped, as every council member applies an entry whole or not at all. And
the leader no longer has to look at any moves to say which nodes hold a
stopped replica. The record is now right by itself.

One more order of events needed care. `relish drain --move-volumes` stops a
replica to carry its data away, and the operator may lose patience and add
`--force`, which cancels the move. The node had looked once, seen a move, and
forgotten the app. Now a move that holds the copy means "not settled": the
node looks again each minute until the move has ended one way or the other.

#### When the last snapshot fails

A failed sweep is no great matter: the next one tries again. A stopped app has
no next one. Our first version logged the error and forgot the app, so a disk
that was full for a minute cost everything since the last sweep.

`LastSnapshots` in `bun/last_snapshot.rs` now keeps the apps that wait, each
with its count of failed tries, the volumes still to do and the time it's due.
Five tries, a minute apart. Only the volumes that failed are tried again, as a
second snapshot of the others would use the space the failed one needs. A
volume that isn't on Btrfs is tried once, since no number of tries will help.

What matters more is when *not* to try. Between two tries the operator may
have started the app again, or restored it on another node. The first puts the
app back in the node's assignments, which drops it from the list. For the
second we ask the leader again before every try, not just the first.

A snapshot can also hang, on a disk that has stopped answering. The work runs
in `spawn_blocking`, which can't be cancelled, so timing out and starting
another would leave two at once on a sick disk. Instead we keep the task:

```rust
let error = match tokio::time::timeout(patience, &mut running).await {
    // ...
    Err(_) => {
        waiting.running = Some(running);
        "it is still running".to_string()
    }
};
```

`timeout` takes ownership of the future you give it, and drops it when the
time is up. Passing `&mut running` lends it instead: a mutable reference to a
`JoinHandle` is a future too, so `timeout` drops only the reference, and we
still hold the handle to look at next time.

The wait has one more trap in it. We wait up to a minute for a snapshot, and
the apps of one pass wait their turn, so a forced drain that stops ten apps on
a hanging disk held the node's reconciler for ten minutes. All ten are on the
same disk, so the second minute tells us nothing the first didn't. The minute
now belongs to the pass: each app's wait comes out of what's left, and once
it's gone the remaining snapshots are started and looked at next time.

After the fifth failure the node gives up and records an event, which
`relish wtf` turns into a warning that names the node and what to run. The
count lives in memory, so a Bun that restarts starts again from five. We could
have put it in the checkpoint, but a restart is often what an operator does
after fixing the disk, and then five fresh tries are what they want.

A deleted app leaves no last snapshot. The council forgets an app's homes and
moves when it's deleted, so nobody can say whether this node's copy was the
current one, and a stale archive is worse than a missing one. The manual says
to stop an app before deleting it.

#### Choosing past a stale archive

The other end is the restore. Even with the node fixed, a store can hold an
archive a node took after it had handed the app on: one a node of an older
build uploaded, one from a node whose clock ran fast, or from an app with no
standby, cut off and restored elsewhere on the operator's word that the node
was off. So `relish` now asks the leader for the cluster's move records too, and
turns the app's moves, failovers and restores past activation into
`Handover`s: from, to, and when it was asked for. An archive is left out if
the last handover before it that involves its node took the app away from
that node:

```rust
handovers
    .iter()
    .filter(|handover| handover.at_unix_ms <= taken_ms)
    .filter(|handover| handover.involves(&manifest.node))
    .max_by_key(|handover| handover.at_unix_ms)
    .filter(|last| last.took_it_off(&manifest.node))
```

`max_by_key` gives an `Option`, empty when the node took part in no handover
before the snapshot. `Option::filter` keeps the value only if the closure says
yes, so what comes out is the handover that took the app off the node, or
`None`: a node that never handed the app on, or got it back, took a current
copy. We return the handover rather than a `bool` because the operator needs
to hear about it. `newest_whole_snapshot` picks from the archives with no such
handover, and `relish` prints every newer one it skipped, with the move that
made it stale. If only stale archives are left, the error lists them and
points at `--archive`, which still takes any archive you name: an operator who
wants the old home's copy back can have it.

"Asks the leader" was the worst bug of the first version. `GET /v1/moves`
answered from the state of whichever node you asked. That looks harmless, as
every node runs the council's code, but only up to seven of them are members.
On the others the state is empty, so a restore sent to a worker got an empty
list, concluded that the app had never moved, and took the stale archive:
the original bug, with nothing to warn you. The route is now a leader read
like the app's spec. A node that isn't the leader forwards it, and when no
leader can answer it's a 503. An empty list and "I don't know" are different
answers, and an API that says the first when it means the second will
eventually be believed.

The records have a second limit: not every change of node is a move. When an
app's home is decommissioned, the scheduler places the app afresh, and no
`MoveRecord` is written. Say `db` failed over from `a` to `b`, `b` died for
good, and the scheduler put `db` back on `a`. The last record still says `a`
gave it away, so all of `a`'s new archives would be skipped and `b`'s old one
restored. So `relish` also reads the app's present home, and when the last
move on record didn't lead there, it refuses to choose and asks for
`--archive`. We thought about guessing from the times instead, and didn't: a
restore that stops and asks costs a minute, and one that picks wrong costs the
data. The price is that a scheduled rehearsal of such an app needs its
archives named by hand until the app next moves. Naming one in the schedule
itself would be worse than the failure: it would rehearse the same archive for
ever, and pass.

A handover counts from its request, not from activation, because the record
keeps only the request time and the time of the last phase change. That can
err both ways. The source runs, and snapshots, until it's fenced, which waits
for the target to pull the image, so archives it took in those seconds or
minutes are skipped though they were current. And the new home counts as
current from the request, so a stale archive that it took before it became the
home again passes. After this change that takes an older build, or a cut-off
home with no standby. The two times also come from two clocks, the archive's
from its node and the move's from the leader, so a clock that's off by a
minute can put an archive on the wrong side. Printing what was skipped is how
an operator catches these.

We didn't put the placement epoch in the archive manifest, which would have
ordered archives without asking the cluster: the manifest is authenticated
over its exact fields, so a new field is a format change, and a council
recovered from a backup can hand out epochs it has already used. The records
aren't complete either. The council keeps the last 50 finished moves, deleting
an app drops its own, and a recovered council has only those in the backup.
Where there's no record, an archive is judged by its time alone, as before.

### Picking a node

`--to` is optional. Without it, the API handler asks the leader's scheduler,
node by node, whether the app fits, and takes the first that does, starting
with the live nodes that have the fewest placements. The handler holds that
question in an async closure:

```rust
let fits = async |target: &NodeId| match &capacity {
    Some(capacity) => capacity.move_fit(&subject.replica.app, target).await,
    None => Ok(()),
};
```

`async |x| ...` is a closure whose body is a future: calling it returns
something you `.await`. Before Rust 1.85 you wrote `|x| async move { ... }`,
a closure returning an `async` block, which can't borrow from its own
arguments across the await. The async closure can, which is why `target` can
stay a reference.

### What we didn't do

We could have read the archive on the leader and streamed it to the target,
the way a cold move streams from its source. That would put every byte of
every restore through the leader, which is also the node running the council.
The target talks to the object store directly instead, with the credentials
in its own environment, the same ones its snapshot schedule uses.

We also don't restore apps with several replicas. Each replica keeps its own
copy of its volumes, archived separately, and they diverge from the moment
they're written. Putting one archive back into three replicas would be
wrong, and putting three archives back would mean three restores whose cuts
were taken at three different moments. The standbys of the next part make
the same choice for the same reason.

### Testing it

The plan's unit tests (`moves::plan`) drive each new rule: a stopped app's
restore waits for its live home to fence; a dead home's goes on only with the
statement that it's off, naming it, where a cold move is cancelled; a restore
requested five seconds after the home died holds instead of being cancelled;
a stopped app's restore completes once the target says it switched; a failed
archive cancels it with the reader's code and a hint. For an app under a
writer lease, a restore on the operator's word holds in `state-ready` until
the lease has run out, notes the wait once, activates at zero, needs no wait
when the home fenced, and is cancelled, saying the home isn't off, when the
home keeps renewing, or says to retry when no renewal came. The writer
lease's tests drive the fence on `WriterContacts`: the wait from the last
grant and from a new leader's takeover, a recovered council's hold, the
renewal refused from the check on, the refusals settled only by how the
move ended, and a re-elected leader's first renewal settling a stale fence
instead of revoking the home. The council's tests
check that the admission refuses a running app without the statement, a
statement naming another node, a source URL with credentials or a query, and
a restore missing a volume, and that activation moves a stopped app's home
while it stays stopped. The API's tests check the same rules against what
gossip says of the home.

`cluster::move_guard`'s tests run the target half against a real exported
archive in a `file://` store: a staging half-filled by a crash is emptied and
filled again, the live volume is untouched until the switch, and the switch
keeps the old copy aside. An archive sealed under another key, or by another
cluster, or whose manifest is gone, fails with `wrong_key`, `other_cluster`
or `manifest_missing`, and leaves nothing that could be switched in.

Two more run under `make test-cluster`, because they take real minutes. A
macOS test cluster can't place a standby-protected app (its standby needs
Btrfs), so they put the app's spec and placement into one in-process council
directly and play the nodes, while the leader's move loop and its renewal
path are the real ones. In the first, the home renews once and the restore,
unpacked at once, sits in `state-ready` and activates 80 seconds after that
renewal, not sooner. In the second, the home renews every ten seconds, as
Bun does; the restore never activates, and ten minutes later it's cancelled
as "isn't powered off", with the home still granted its lease.

`make test-cluster` runs the whole thing on two in-process nodes: the restore
is refused while the app runs, then the app is stopped, the restore unpacks
the archive onto the other node and completes with the app still stopped,
applying the app starts it there on the archive's data, and the old home keeps
its copy as a tombstone. `make test-linux` runs the target half as root onto
a Btrfs subvolume with a quota, a loop-ext4 image and a plain directory, and
checks that a cancelled restore's staging goes on each.

## Losing every machine

A restore onto another node assumes there's another node. The worst day
doesn't leave you one. The building floods, or someone closes the wrong
cloud account, and every machine of the cluster is gone at once, disks and
all. What's left is whatever you kept somewhere else: the council's sealed
backups and the volumes' sealed archives in a bucket, and the keys.

Issue #2115 asked for that day to be rehearsed and written down, and the
0.4.2 plan made it a gate lane: `scripts/release/qualify-clean-restore.sh`.
It builds a three-node quickstart cluster on the Mac, with council backups
and volume archives going to an S3 bucket (SeaweedFS, the same pinned server
`make test-s3` uses, which the VMs reach as `host.lima.internal`). It runs a
PostgreSQL, a Redis and a BusyBox app holding a tree of awkward files, writes
known data into each, waits for a backup and an archive taken after the
writes, writes once more, and then pulls the power on all three VMs and
deletes them. Then it builds three new VMs and gets the data back using only
the bucket and the quickstart's bootstrap directory.

### What the operator has to keep

Writing the script forced a question the manual had never answered: what do
you need, besides the bucket? The master key, obviously: it unseals both the
council backups and the archives. Then you recover the council with `relish
council recover --from` on the first new machine and start Bun, and Bun
refuses to start. It needs a node identity, a certificate the cluster's CA
signed, and a brand-new machine has none.

On a running cluster a new machine gets one with a join token, from a member.
With no member left, there's nobody to ask. When the drill was written, the
root CA backup couldn't help directly either: nothing in `relish` signed a
node certificate offline. What did work was the identity of a node that
existed. A quickstart keeps node 1's in its bootstrap directory, the one the
setup report tells you to back up, so the first new machine took node 1's
name and identity, recovered the council, and started as node 1 come back. The other two join it with join tokens under
new names, exactly as they'd join any cluster.

That works, and it's a trap. The quickstart keeps that directory, but a
cluster built with `relish init` keeps it nowhere unless you think of it, and
you find out you didn't on the worst day. Issue #3308 asked for a way that
doesn't depend on keeping anything a node had.

### A certificate only recovery accepts

What the operator does keep is the root CA backup, and the root signs
everything else. So the obvious answer is to sign a node certificate offline
with it. The obvious answer is also dangerous. A node certificate the root
vouches for is accepted by anything that trusts the root, and an operator
who mints one for `node-02` while `node-02` is actually alive (wrong cluster,
wrong day, a partial loss mistaken for a total one) has just made a second
`node-02`.

So we asked what a live cluster checks, and built something that fails every
one of those checks on purpose:

- Every node verifier anchors on the Node CAs, not the root (PKI2, from
  "Locking It Down"), so it accepts only certificates a Node CA signed
  directly. The root signs the recovery identity itself, with no Node CA in
  between.
- `relish`'s own verifier does trust the root, because it has to talk to
  whichever node it's pointed at. It recognises a node by the
  `spiffe://reliaburger/node/NAME` URI in the certificate. The recovery
  identity names its node as `urn:reliaburger:recovery-identity:NAME`
  instead, so `relish` doesn't take it for a node either.
- It carries no DNS name and no IP address, so nothing that checks a
  hostname accepts it as a server. And it says `CA:FALSE`, so it can't sign.

The first version shipped the certificate with its private key, and a
security review found the hole in that list. `trust::workload_ca_bundle`
puts every trusted root in each workload's `ca.pem`, so any workload that
accepts "chains to `ca.pem`" as a client check anchors on the root too. A
certificate with no extended key usage counts as good for anything, so the
file was a perfectly valid client certificate for every such workload.
Two changes closed it. The file no longer holds a key: `mint` signs the
certificate over a throwaway key pair and drops the private half before it
returns, so the file is a signed voucher nobody can complete a handshake
with. And the certificate's extended key usage now names one private OID
and nothing else, so rustls and webpki refuse it for server and client auth
whatever they anchor on. A test builds exactly that workload's verifier,
anchored on the root, and checks it says no.

`relish council recovery-identity` runs on the operator's machine, where the
backup lives, and never talks to a cluster. The heart of it is a handful of
certificate parameters:

```rust
params.is_ca = IsCa::ExplicitNoCa;
params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
params.serial_number = Some(RcgenSerial::from_slice(&serial.0.to_be_bytes()));
let uri = format!("{RECOVERY_URI_PREFIX}{node_id}")
    .try_into()
    .map_err(|e: rcgen::Error| RecoveryIdentityError::SignFailed(e.to_string()))?;
params.subject_alt_names = vec![SanType::URI(uri)];
```

That `|e: rcgen::Error|` is worth a second look. `try_into` returns whatever
error the conversion defines, and Rust works out which conversion you mean
from where the result goes: here, into `SanType::URI` two lines later. But
the compiler checks the closure first, and calling `e.to_string()` on a value
whose type it doesn't know yet is an error ("type annotations needed"). Naming
the argument's type settles it. In Go you'd never meet this, because the
error is always `error`; in Rust every conversion brings its own.

rcgen can describe an extended key usage it knows, but our OID is a UUID OID
(`2.25.` followed by a 128-bit number), and rcgen's `Other(Vec<u64>)` can't
hold a 128-bit arc. So the extension is a `CustomExtension` whose bytes we
encode ourselves: a DER `SEQUENCE` holding one `OBJECT IDENTIFIER`, 24 bytes
in all, with the OID's content as a `const` byte array. It's the one place in
the codebase that writes DER by hand, and the test that reads the certificate
back with x509-parser is what keeps it honest.

The one command that accepts the file is `relish council recover
--recovery-identity`. It already runs offline on the new machine with the
master key, so it has everything it needs to turn the recovery identity into
a real node identity on the spot. `exchange`, in
`src/sesame/recovery_identity.rs`, checks that a root in the restored state
signed it, that it's inside its hour, that the state doesn't already
record it as used, and that nobody decommissioned the name. Then it unwraps
the Node CA with the master key, signs a leaf for a key it makes there and
then, and changes the restored state the way a join would: the next serial,
the node's leaf record. Before recover writes the state, `exchange` also
revokes two certificates: whatever leaf an old machine of the same name held,
and the recovery identity itself.

That second revocation is the cluster's durable record that someone spent a
recovery identity. We thought about a new field in the security state, and a
revocation list entry does the job without one: the council replicates it,
every later backup holds it, and a recovery from such a backup refuses the
same file as `AlreadyUsed`. Recovery serials are random numbers between 2^62
and 2^63. The council's counter starts near 1 and moves by one per
certificate, so it would never get there, but "never" rests on nobody
hand-editing a state, so the counter now refuses outright at 2^62
(`SecurityState::next_serial` returns a `Result`, and every place that
bumped the counter by hand goes through it). The CRL entry can't revoke a
real certificate by accident. The record people read is an audit entry,
`council.recovery-identity-used`, which recover writes straight into the
node's audit log before Bun starts, so `relish audit` and `relish timeline`
show it from the recovered node's first minute. That log is the node's own;
only the revocation travels with the council.

Now the honest part. None of these checks is a security boundary. Whoever
holds a council backup and the master key can unwrap the Node CA and sign
node certificates with no recovery identity at all; that's what recover
itself does. What the recovery identity adds is the operator's explicit,
root-signed consent, and a trace of it. "Revoked" means this recovered
council won't take it again, nothing more: a council restored from an older
backup, from before the revocation, takes the same file again until it
expires, and the recovering machine's clock is the one that decides when
that is. That's why the default lifetime is an hour, not the day the first
version had. And nothing stops someone with the root backup and its
passphrase from minting, because the root key signs anything it's asked to.
The design is about the file that gets copied around on a bad day: if it
leaks, its holder can't complete a TLS handshake with it, and has at most an
hour before it's useless.

So the manual's "Restoring onto a clean machine" now asks you to keep three
things: the bucket, the master key, and the root backup with whatever opens
it. The drill throws node 1's identity away with the VMs, mints a recovery
identity on the Mac instead, and checks the recovered node's audit log for
the use.

Taking node 1's name has a consequence the drill also shows. The recovered
council still thinks node 1 is the home of whatever volume app ran there, and
now a node of that name is alive again, with an empty disk. The drill's first
runs started the app there, on a new, empty volume. Nothing already archived
was lost, but the app served an empty database, and anything written to it
before the operator restored would have gone when the restore replaced the
volume. That's issue #3309, and the next section is its fix. Apps whose homes
were node 2 and node 3 are the other case: those names never come back, so
the council keeps them waiting, and `relish snapshot restore --node-is-off`
releases each one onto a new node.

### Holding what the council can't vouch for

The council's record says where each volume lives. After a recovery, that
record is a claim about machines the council hasn't heard from since, and
the claim can be wrong in exactly one dangerous way: the name is back, the
disk isn't. Who knows which? Only the node itself. The council has no report
of which volumes a node holds, and the volume identity that would let it
compare (#3288, a random id in each volume's provisioning record) was still
on its own branch when this was written.

So the fix splits the work along that line. Entering a recovery epoch records
a hold on every managed-volume app's homes, in a new field of the desired
state:

```rust
/// The managed-volume apps a council recovery holds, each with a node
/// that held its data (#3309). ...
#[serde(default)]
pub volume_holds: std::collections::BTreeSet<(AppId, NodeId)>,
```

A `BTreeSet` of `(AppId, NodeId)` tuples is the simplest shape that fits: a
set because a pair is either held or it isn't, ordered so two replicas
serialise the same state byte for byte, and tuples because Rust compares and
orders them field by field for free (`AppId` and `NodeId` both derive `Ord`).
In JSON it's a list of two-element arrays, which `serde` writes without help.

`enter_recovery_epoch`, the function `relish council recover` already calls
to bump the epoch, fills it from `volume_homes`, the same function the
scheduler uses to send a stopped app back to its data:

```rust
pub(crate) fn recovery_holds(desired: &DesiredState) -> BTreeSet<(AppId, NodeId)> {
    desired
        .apps
        .iter()
        .filter(|(app, _)| !crate::testkit::lease::valid_test_namespace(&app.namespace))
        .flat_map(|(app, spec)| {
            crate::cluster::orchestrate::volume_homes(desired, app, spec)
                .into_iter()
                .map(|node| (app.clone(), node))
        })
        .collect()
}
```

`flat_map` turns each app into zero or more pairs (none for an app without a
managed volume, one per home for the rest), and `collect` builds whatever
collection the return type names, here the set. Doing this inside the state
machine, rather than as a later write from the leader, means every replica
of the recovered council holds the same apps from the first entry on.

The leader then marks the assignment it hands a held node,
`existing_volumes_only: true` on the `/v1/placements/{node}` answer, and the
node's placement reconciler checks its own disk before it deploys:

```rust
pub fn missing_volumes(volumes_dir: &Path, assignment: &NodeAssignment) -> Vec<String> {
    if !assignment.existing_volumes_only {
        return Vec::new();
    }
    let held = crate::grill::volume::VolumeManager::new(volumes_dir)
        .provisioned_volumes(&assignment.namespace, &assignment.name);
    crate::bun::volume_retirement::declared_managed_volumes(&assignment.spec)
        .into_iter()
        .filter(|volume| !held.contains(volume))
        .collect()
}
```

`provisioned_volumes` reads the provisioning records Bun writes beside every
volume it makes, the same ones a restore's switch-in writes. A machine that
kept its disk has them, so nothing changes for it: the recovery onto the old
machines that most recoveries are runs every app where it ran. A new machine
under an old name has none, so it logs which volume it lacks and leaves the
app alone. The check reads the disk, which blocks, so the reconciler runs it
under `tokio::task::spawn_blocking`, as it does every other volume check.

The hold comes off when the operator says so, and the word for that is a
command they already know: `relish stop`. Stopping an app is taking charge
of it, and the restore needs the app stopped anyway (it refuses to replace
the volume of an app placed on a live node). After the stop, `relish
snapshot restore --from ... --to node-01` and an apply bring the data back,
or the apply alone starts the app on an empty volume, for the cache that
never needed one. The state machine drops the app's pairs on `AppStop` and
on delete, with `retain`, which keeps the elements its closure returns
`true` for; `|(held, _)|` takes each tuple apart in the closure's argument,
ignoring the node.

A hold that never ended would be a trap. Picture the home that kept its
disk: the app runs there, and months later someone adds a second
`[[volumes]]` to it. The node, still told to start the app only on volumes
it has, never makes the new one, so the new spec never deploys, and nothing
says why, because the app is running. So the leader ends holds on its own.
Each pass it proposes `VolumeHoldsReleased` for every pair whose node now
reports the app running (proof it had the volume) or that is no longer one
of the app's homes, because a restore, a move or a failover took the app
somewhere else:

```rust
.filter(|(app, node)| match desired.apps.get(app) {
    None => true,
    Some(spec) => {
        runs_there(app, node)
            || !crate::cluster::orchestrate::volume_homes(desired, app, spec).contains(node)
    }
})
```

The state machine only removes the pairs it's given, so a release planned
from a slightly old view can't hold anything new. On the empty machine the
app never runs, so its hold stays until the operator acts.

What about a move or failover whose target is the machine that came back
empty? That one doesn't need the hold. Past activation, a target switches in
the copy it received, and when there's none on disk it leaves the replica
out of what it deploys, every poll, rather than make a volume for it. A test
in `move_guard` pins that down for a cold move, and the failover's
activation of a standby's cut does the same when the cut isn't there.

`relish wtf` reports a held app that isn't running as the critical finding
`volume-held-after-recovery`, and `relish inspect` adds a `Held:` line, both
naming the held node and the two ways out. A held app that runs (its home
kept the disk) has nothing to report.

The tests in `src/cluster/volume_hold.rs` walk the three cases the issue
named, each through the real recovery and the real placement index: a
recovered council's app on a home with an empty volumes directory is handed
`existing_volumes_only` and is missing its volume; the same app on a home
where `VolumeManager` already made the volume is missing nothing; and in
`council::state_machine`, an apply alone keeps the hold while a stop and an
apply lift it, so the next assignment starts the app. Another follows the
trap above to its end: a home that kept its disk runs the app, the leader's
release clears the hold, and a spec with a second volume then deploys there.
Each was seen failing against stubs before the code went in.

### What we didn't do

The issue suggested comparing the volume's identity with the one the council
last recorded. That's the more precise check: it would also catch a node
that kept its disk but lost one volume and remade it. It needs the identity
on every volume, reported to the council, and the council recording it at
every placement; the standby work adds the identity, but not yet the
reporting. The node-side check needs none of that, and catches the case that
happened. When the identity lands, it can tighten the hold, not replace it.

We also considered the leader judging from node reports: hold the app until
its home reports the volume. Right after a recovery, though, the leader has
heard from nobody, and an assignment withheld from a node that hasn't
reported yet tells a node that kept its disk to stop a healthy app. Letting
the node decide avoids that race entirely.

Daemon sets aren't held either, even with a managed volume. A daemon set
runs a copy on every eligible node, each with its own volume, and nothing
records a home for it: the scheduler places it on whatever nodes exist, and
a copy on a new node starts on a new volume by design. Its volumes are each
node's own working state, not one database with one home. Holding it would
keep it off every new machine until someone stopped it, which is a worse
failure than the one it prevents.

And we didn't add a flag to `relish apply` for "empty is fine". GitOps
re-applies on every sync, and anything an apply can lift, a sync lifts
without anyone deciding. A stop is a person's act.

### The bug only PostgreSQL had

The drill's first full run failed before anything was destroyed. It waited
for an archive of every volume taken after the writes, and PostgreSQL's never
came. Bun's log said each sweep had uploaded it. `relish snapshot list
--from` listed every one of them as `manifest_mismatch`: "it names
default/cr-pg on node-3 (/var/lib/postgresql/data), not the place it's
stored."

The archive's object key files a volume under one key segment, so a mount
path with slashes in it is escaped first: `/var/lib/postgresql/data` becomes
`var%2Flib%2Fpostgresql%2Fdata`. Then the writer joins that segment into an
`object_store::path::Path`, and `Path` escapes it again, because `%` isn't
allowed raw in a key part: `var%252Flib%252F...`. That's fine on its own;
the key is unique and the writer and the bucket agree. But the reader checked
the manifest's place by comparing the key's parts, still escaped, with the
slug, unescaped. `/data` has no slash and no `%`, so for every volume the
tests used the two spellings were the same. For PostgreSQL's default path,
which is the app the plan names, they never were.

Two more lines had the same mistake in the other direction. A restore turns
the manifest key the listing printed, and the archive key the manifest names,
back into paths with `Path::from`, and `From` escapes too: it can't fail, so
it has to accept any string, and the only way to make any string a valid key
part is to escape it. Given an already escaped key, it escapes the escapes,
and names an object that isn't there. The method that takes a key as stored
is `Path::parse`:

```rust
fn stored_key(key: &str) -> Result<object_store::path::Path, String> {
    object_store::path::Path::parse(key)
        .map_err(|error| format!("{key} isn't an object key: {error}"))
}
```

This is a pattern worth knowing in Rust APIs. `From` and `Into` are for
conversions that can't fail, so a type that has rules about its contents can
only offer `From` by making the input fit, here by escaping it. A conversion
that checks rather than changes returns a `Result`, and is spelled `parse`,
`try_from` or `new`. When you hold a string that's already in the type's own
format, you want the checking one. The fix compares escaped parts with
escaped parts in the reader, parses stored keys, and adds a test that exports,
lists and restores a volume at `/var/lib/postgresql/data`.

Nothing here was hard. It was simply never run with a real database's
default path, which is the argument for the drill in one paragraph.

### What the record says

The first record of a whole run is
`docs/qualification/2026-12-27-clean-machine-restore.md`. From the moment the
three VMs lost power to the moment the script had checked the last app's data
took 203 seconds: 25 to boot three new VMs, 12 to install them, 3 for `relish
council recover`, 2 for the recovered node to lead, 7 for the other two to
join, and the rest in four restores done one after another. Those took 14 to
57 seconds each, and very little of that was the archive: downloading,
checking and unpacking took 2 to 4 seconds every time. The rest was the
cluster's own pace, mostly a wait of up to 30 seconds before a node took its
first restore, and PostgreSQL's image being pulled onto a machine that had
never seen it.

What it lost was exactly what it should have. The script writes a table, a
key, a file and an app after the newest archive and backup, and cuts the
power seconds later. None of the four came back; everything before them did,
the file tree identical down to its holes and hardlinks. That's the promise
the release makes in miniature: you lose what changed since the last copy,
and you know how old the last copy is. Here it was 5 to 28 seconds, because
the drill cut the power just after a sweep. On a real bad day it's anything
up to the interval you chose.

A person in the loop will take longer than 203 seconds, reading the manual
and provisioning machines. The script's value isn't the number. It's that
every release now proves the whole path still works, from an empty Mac to
data checked byte for byte, and that the manual's walk-through is the one the
script ran.

## Rehearsals: a restore you throw away

A restore you've never done is a hope. You find out whether last night's
archive brings the database back at three in the morning, with the database
down, and that's the worst time to learn that the bucket holds archives sealed
under a key you rotated, or that PostgreSQL won't start on a crash-consistent
copy because someone turned `fsync` off. So 0.4.2 lets you do the restore on a
Tuesday afternoon, into a copy nobody uses, and throw the copy away:

```sh
relish snapshot rehearse db --from s3://backups/volumes --validate pg_isready -U postgres
```

The rule that shaped everything here: a rehearsal must never touch
production. Not the volume, not the instances, not the service name, not the
payment provider the app calls. Restore (the section above) replaces an app's
volume, which is the last thing we want, so a rehearsal doesn't use it. It
uses something older: the test leases that `relish test` has used since
chapter 15.

### Borrowing `relish test`'s sandbox

A test lease is a council record that owns a namespace called `rbtest-*` and
everything in it. Apps applied under the lease live in that namespace, their
volumes are test storage (provisioned fresh, journalled, never shared), and
when the lease is released or expires the council stops every app it owns,
removes every volume, and only then forgets the lease. "The lease is gone"
already means "everything it owned is confirmed gone". That's exactly the
cleanup evidence #632 asks for, and we didn't have to build it.

So a rehearsal is two requests and a wait. `POST /v1/rehearsals` asks the
leader to start one: it checks that the caller may deploy the app, builds
the scratch copy's spec from the app's spec in desired state, creates a
lease for it, records the rehearsal as running and writes the copy into the
lease's namespace. `relish` waits for the copy, runs the check and releases
the lease, and `POST /v1/rehearsals/{id}/finish` records how it went.

Our first version had `relish` apply the copy, like any `relish test` case
applies its apps. The review caught what that meant: isolation was
`relish`'s promise, not the council's. A client could apply the copy with
its own command, its secrets back in and its egress open, and still get the
archives unpacked into it. So now the council writes the copy itself, and
the rehearsal's record keeps a SHA-256 of the spec it wrote
(`copy_digest`, over the spec's JSON, which is the same bytes on every
replica because every map in a spec is a `BTreeMap`). Any later write of
that app under the lease has to match it.

The copy is the app with everything that could reach production taken out.
`scratch_copy` in `src/rehearsal/mod.rs` is a pure function, so its tests
need no cluster:

```rust
let mut copy = spec.clone();
copy.namespace = Some(scratch_namespace.to_string());
copy.replicas = Replicas::Fixed(1);
if let Some(ingress) = copy.ingress.take() {
    untested.push(format!("the ingress route {}", ingress.host));
}
copy.env.retain(|_, value| !secret(value));
copy.egress = Some(EgressSpec {
    allow: vec![DENIED_EGRESS.to_string()],
    allow_franchise: Vec::new(),
});
copy.restore_from = Some(restore_from);
```

`Option::take` (new here) moves the value out of an `Option` and leaves
`None` behind, in one step: we get the ingress route to name in the report,
and the copy loses it. `retain` keeps only the map entries its closure says
yes to; the closure borrows `secret`, another closure, which is fine because
both only read.

Each thing taken out goes in `untested`, so the report says what the
rehearsal didn't prove. The copy has no secrets because they belong to the
app's namespace, and #632 is firm that a drill uses its own credentials. Its
egress allowlist holds one entry, `127.0.0.1:9`, the copy's own loopback:
Reliaburger has no "deny everything" allowlist, but an allowlist that names
only yourself is one. (The node's DNS responder stays reachable, as it does
for every allowlist, so the app can still resolve names. It just can't
connect to what they point at.) An allowlist only runs on a node with the
eBPF data path, and that same data path keeps every namespace from every
other, so the copy can't reach the live app's database or queue inside the
cluster either. `--allow-egress` gives that up on nodes without eBPF, and the
report says so.

The `--validate` command gets the same suspicion. A check like `psql
postgres://user:password@db/app` carries a credential, and the council's
rehearsals are readable by every token that may read the app. So the record
keeps the program and a SHA-256 of the command line, and the command itself
never leaves `relish`.

### Filling a volume that the lease owns

The copy's volumes have to start out holding the archive. A cold move fills
private staging and renames it into place, because the live path might be in
use. Here nothing is in use: the volume is brand new, owned by the lease, and
nobody has started the copy yet. So the node unpacks straight into it, in
`rehearsal::seed::fill_volumes`, between provisioning the test storage and
starting the container.

`AppSpec` gains one field to carry the archives to the node, `restore_from`,
and that field is dangerous: on an ordinary app it would mean "fill my volume
from this archive", which is a restore without any of restore's safety. The
council refuses it on any app outside a test lease. Inside one it accepts it
only for the copy a rehearsal running under *that* lease owns, byte for byte
the copy the council built (`Rehearsals::copy_refusal`), so a lease can't be
used to pull another namespace's data into a copy its owner controls.

Which fields does a copy keep? Every field of `AppSpec` is listed in
`rehearsal::COPY_FIELDS` with what the copy does with it (keep, change,
strip, or refuse the rehearsal), and a test fails when a field isn't
listed. That's the only way to be sure the next field someone adds to a spec
(a standby, say) gets thought about before it reaches a scratch copy, rather
than copied over because `spec.clone()` copies everything.

Unpacking uses the reader from group 1 (`restore_into_staging`), so every
check and every failure code is the restore's: `wrong_key`, `corrupted`,
`truncated` and the rest. A node that fails writes the code into the deploy
failure's reason, `rehearsal restore failed (wrong_key): ...`, and `relish`
reads it back out of the instance's status. Then the journal that already
records the lease's volumes marks each one `seeded`, after a `sync` of the
whole tree, so a copy that restarts doesn't get unpacked over again, and a
node that crashed half-way through unpacking sees an unmarked volume, empties
it and starts over.

### Never passing without proof

The rule we cared most about: a rehearsal whose copy isn't confirmed gone
never reads as passed. The council enforces it twice. `RehearsalRecord::refusal`
refuses a passed record whose cleanup isn't `Confirmed`. And the finish
handler doesn't take `relish`'s word for the cleanup at all: it looks for the
lease in desired state. Gone means confirmed. Still there means the pass
becomes a failure with the code `cleanup_unconfirmed`.

What if `relish` dies half-way? Then nobody posts the finish, and the record
says "running" for ever. Instead of a sweeper, the reader works it out:
`RehearsalRecord::as_seen` takes the leases and returns what the record means
now.

```rust
match leases.get(&self.lease_id).map(|lease| &lease.state) {
    Some(TestLeaseState::Active) => return seen,
    Some(TestLeaseState::Cleaning { .. }) => seen.cleanup = Cleanup::Pending,
    None => seen.cleanup = Cleanup::Confirmed,
}
```

A running rehearsal whose lease expired reads as `abandoned`, and its cleanup
as confirmed once the lease is gone. Nothing is written, so nothing can race.

### Seeing it

`relish inspect db` gets a `Rehearsed:` line from the council's desired-apps
answer, which now carries each app's last rehearsal, and `relish wtf` warns
with `rehearsal-failed` when that one failed. The start and the end are
`rehearsal` events in the timeline, recorded by the leader that admitted them.

### What we didn't do

Application-consistent rehearsals. A snapshot of a running volume is what a
power cut would leave, so a rehearsal proves the app recovers from a crash,
not that a `pg_dump` is whole. Pre- and post-snapshot hooks would change the
snapshot path every volume uses, and they're for a release that can test them
on their own. Council-state rehearsals (restoring a council backup somewhere
harmless) are a separate follow-up, by #632's own words.

We also didn't build a scheduler for rehearsals. A cron job running `relish
snapshot rehearse` already has retries, timeouts, overlap control and a
history, and `relish` exits non-zero when the rehearsal fails, so the job's
own record says so too.

### Testing it

The pure parts have unit tests: the scratch copy (isolation, secrets left
behind, refusals for host paths and daemon sets), the record's rules (passes
need confirmed cleanup, a rehearsal ends once, five per app), the read-time
view of an abandoned one, and the council's admission of a copy only for a
running rehearsal under its own lease. `rehearsal::seed`'s tests fill a test
volume from a real exported archive in a `file://` store, find it filled on
a restart, empty and refill one a crash left half done, fail with
`wrong_key`, `no_master_key`, `manifest_missing`, `corrupted` and
`truncated`, and leave a production volume and its snapshots byte for byte
alone.

`make test-cluster` runs a whole rehearsal on two in-process nodes: the copy
starts on the archive's data in its own namespace while the app keeps
running, the lease's release removes it, the report says passed with the
cleanup confirmed, and the production volume, its snapshots and its instance
are unchanged. Then it swaps the master key and rehearses again: `wrong_key`,
cleaned up all the same. `make test-linux` fills a copy's volume as root on a
Btrfs subvolume with a quota, a loop-ext4 image and a plain directory, and
retires each.

## Asking before it happens

Chapter 9's resilience assessment answers "what if node-3 dies?" for every
app, and until now it gave node-3's PostgreSQL the gloomiest answer: it
stops, and waits for node-3, the only copy of its volume is there. With a
settled standby on node-2 that's wrong. The leader would fail it over two
minutes later, and the gate's resilience lane duly recorded the prediction
as pessimistic every time it pulled the plug (#3305).

The fix could have been a second set of rules in the assessment: "has a
whole cut, the cut is young enough, not manual, ...". We'd have had two
copies of the failover policy, and the next review that tightened one
would have left the other telling people their database comes back when
it doesn't. So the assessment asks the leader's own functions. For the
home it imagines losing, `standby::failover::manual` finds the copy a
failover could start from and runs the council's own admission checks on
it (the copy is of this replica's volume at this epoch, no move holds the
replica, the standby isn't retired). Then `withheld_all` gives every reason
the leader would leave it to an operator, and the assessment adds the two
facts only it has to imagine: whether the standby is alive in gossip, and
whether the loss leaves the council a majority to commit the entry.

`withheld_all` is the leader's `withheld`, turned inside out. The leader
needs only the first reason, to log; the assessment owes the reader all of
them, since fixing the first and finding the second is a bad afternoon. So
the checks now push onto a `Vec<Withheld>`, and `withheld` is one line on
top:

```rust
withheld_all(state, change, home_heard_unix_ms, target_fences)
    .into_iter()
    .next()
```

`into_iter()` turns the vector into an iterator that owns its items, and
`next()` hands back the first as an `Option`, `None` when the vector is
empty: exactly the old signature, from the same checks, in the same order.
The assessment passes "now" as the moment the home was last heard from, as
if it died this second, so the copy's age is today's age. The leader, when
it really happens, counts to the home's last renewal instead, so a copy
right at the edge of its window can be judged one way by the forecast and the other by the leader. That's why the gate's lane
shouldn't read the edge strictly.

The first review of this PR tightened three more things. "About two
minutes" became "at least about two minutes": gossip has to call the home
dead before the clock starts, and the leader fails over two apps at a time,
so a node holding five databases brings them back in three rounds. A
council whose voters aren't known can't be promised a commit, so that's
named as a reason too, never quietly assumed. And a council refusal is
shown as a clause after "its standby doesn't take over, as", so
`NotPlaced`, whose message names epochs and could say "on nowhere", gets
its own wording there.

What comes back is a new `Replacement::FailsOver` with the standby, the
leader's wait (`FAILOVER_AFTER`, two minutes) and the app's `max_loss`, and
the sentence `relish inspect` prints:

```text
if node-3 dies: it stops serving: every replica is there, and node-2, its standby, starts it at least about 2m later, once gossip calls node-3 dead and the leader fails it over, losing up to the last 5m of writes (the copy there is 1m 40s old now)
```

It still says "stops serving", because it does, for two minutes or more
and a start. So `survive_node_loss` isn't met by a standby, and we kept it that
way on purpose: the goal means keeps serving, and a failover is a short
outage, not none. `relish wtf`'s OK row names such an app apart ("would
stop until its standby takes over"), so it doesn't sit in the same list as
an app that's gone until someone carries node-3 back.

When the standby wouldn't take over, the replica still waits for its home,
and `WaitsForVolume` now carries `no_failover`, every reason, and
`by_hand`, the `relish volumes failover` an operator could run when there's
a copy and a majority to commit it. The data half changed too: a volume
whose standby holds a usable copy on a node that's left is
`DataOutcome::StandbyCopy`, with the copy's age, not `OnlyCopy`.

The tests are one per case: a settled standby comes back
(`a_settled_standby_brings_the_app_back_when_its_home_dies`); a standby
still seeding, a copy past its window, a whole copy only an earlier standby
holds, `failover = "manual"`, a held-back standby, a home down on purpose,
a standby that can't fence, one gossip doesn't list alive, and a lost
majority each leave it waiting and say so; and
`every_reason_the_standby_doesnt_take_over_is_named` stacks three. Chapter
9's property test grew a second half. Beside its stateless apps it now
generates standby apps with every one of those knobs turned at random, and
checks the assessment says "fails over" exactly when the leader's own
`candidates`, `withheld` and `decide` would fail the app over, and names a
reason whenever it says "waits". If the policy changes and the assessment
doesn't follow, that's where it shows.

## Proving it in the soak

Unit tests, a model and a cluster test prove the pieces. The release gate
has to prove the promise: that over hours of other faults, an app whose home
loses power comes back, loses no more than its window, and never has two
writers. Four soak lanes do that, one per piece of this chapter: the copy
(`standby`), the failover (`failover`), the archive you rehearse
(`rehearsal`) and the assessment that says what a node's death would cost
(`resilience`). They join the soak the way every lane since 0.4.0 has, as a
feature with its own hooks and checks
([chapter 15](15-ready-for-production.md)), and they start on probation: a
failure is recorded, and the release doesn't fail on it until a fast pass
has measured what the bounds should be.

### A ledger that names its writer

"Never two writers" is easy to say and hard to check from outside. A
writer the lease failed to stop doesn't announce itself. It writes to its
own copy, on a node the cluster has written off, and nobody reads that copy
until somebody needs the data.

So the soak's app keeps evidence in its own data. `soak-standby` is a
BusyBox loop that appends one line a second to its volume and syncs it:

```text
SEQ BOOT RUN EPOCH
```

`SEQ` counts up with no gap. `BOOT` is `/proc/sys/kernel/random/boot_id`,
which a container shares with its host, so it names the node without any help
from the product. `RUN` is a nonce the writer draws each time it starts, and
`EPOCH` is the node's clock. On start, the writer drops a torn last line (a
line cut short by the power going, which is why a line must have four fields
and a ten-digit time) and carries on from the last whole one.

From that file, three questions have plain answers. Did anything get lost
that shouldn't have? Every line written before the failover's cut was taken
must be on the new home. How much was lost? The time the power went, minus
the last line the old home wrote that the new home holds. Were there two
writers? A run that writes again after another run started, or two runs
whose times overlap, can't happen with one. The old home's copy, which the
failover keeps aside as `*.move-tombstone-m<ID>-e<EPOCH>`, answers the same
question from the other side: nothing in it may be newer than the moment the
leader decided the failover.

The harness never moves the whole file. An awk program sums it up where it
lives, one `RUN` line per writer with its first and last line and times, and
the checker reads that. The awk program had its own lesson for us: an
`exit` inside a rule still runs the `END` block, and an `END` that sets its
own exit status throws away the verdict. The rehearsal's validation had
exactly that bug, and its test, which runs the real command over a broken
file, caught it.

### What the record says, and what the ledger says

The failover's record carries two numbers. `cut_age_ms` is the cut's age when
the failover activated. It includes the two minutes the leader waited for the
home to be declared dead, when nothing was written, so it's only for display.
`loss_bound_ms` is the promise: from the cut to the home's last word, plus the
lease it may have written under after it. The lane reads the real loss from
the ledger, checks that the record's numbers are never smaller, and fails any
automatic failover whose `loss_bound_ms` is over `max_loss`, even when the
ledger lost less. The promise is what the leader *allowed*, not what it got
away with.

### A daemon set's missing copy

The resilience lane's first failure in a gate was the lane's own. In the
0.4.2 gate's V02 fast rerun the failover lane kept node 1 off for 322
seconds, and the lane failed twelve apps for it: the assessment had said
each needed no replacement (`not_needed`), and each ended at 2 of 3. All
twelve were daemon sets. A daemon set runs one copy per node, so on three
nodes, losing one leaves two, and nothing replaces the third: there's no
node left without a copy. That's exactly what `not_needed` says. The check
had lumped it in with `restored`, which promises the app gets back to the
count it had before, and held the daemon sets to that count too (#3388).

The fix is in the checker, not the product. For `not_needed` it now expects
the count before less the copy on the lost node (one, when the assessment
lists that node among the app's), so a daemon set passes at 2 of 3 and
still fails if a survivor's copy goes too. Replayed on the run's evidence,
the same loss judges 22 apps and finds nothing optimistic. The test that
pins it is the failing case itself: a daemon set on three nodes, node 1
lost for 322 seconds, two copies left.

A wording question hid in there. The assessment's `Replacement` enum is
documented as "whether the survivors can restore an app's replica count",
and a reader who takes "replica count" as the count before the loss reads
`not_needed` as a promise of 3 of 3. For a daemon set the count *is* one per
node that's up, so the promise holds; the manual now says so in the same
place it shows the line.

### Lanes that wait for their feature

The lanes landed before every feature they test. Each one checks at setup
that the candidate has its feature: the standby lane's apply fails on
`[app.x.standby]`, the failover lane asks `relish volumes failover --help`,
the rehearsal lane `relish snapshot rehearse --help`, and the resilience lane
gets a 404 from `/v1/resilience`. A lane on probation whose setup fails is
dropped for the run, with the reason in the record, and its inventory shows
as `MISSING (probation)`. So the same harness runs against any candidate,
and judges only what it has.

One more thing the lanes needed: Btrfs. A standby copy is an incremental
Btrfs send, and so is a snapshot, but the quickstart's Lima guests keep their
volumes on ext4. The lanes give nodes 1 and 3 a Btrfs filesystem in a loop
file, mounted from `/etc/fstab` before Bun starts at every boot
(`x-systemd.required-by=reliaburger.service`, so Bun can't start on the bare
directory underneath and find every volume empty), and node 2 keeps ext4 so
the soak's original writer still covers loop volumes.

## Breaking the failover on purpose

The soak's failover lane cuts the power and waits. That's the easy case: the
home is gone, cleanly, and everything else keeps running. The failures that
break failover systems are the ones in between. A process dies halfway
through the one step that mattered. A leader changes while it's counting. A
node that everyone has written off is still alive, and still writing. The
0.4.2 plan asked for a profile that does those on purpose, in the shape of
0.4.1's planned `move-recovery`: Bun killed at each phase, a leader change,
the zombie home, and the home coming back mid-failover. Spike F1 added one
more, its mutant m3: a grant delayed past the whole silence, landing on a
home the instant it's back in touch.

### Why a script, not `relish test --chaos`

The obvious home for it was `relish test --chaos --profile
failover-recovery`, next to the chaos scenarios from
[chapter 8](08-breaking-things-on-purpose.md). We didn't put it there,
because that suite can't do any of the faults it needs. It works through
Bun's own API, under the cluster's test policy, and that's the point of it:
a cluster can say which faults it accepts. But Bun can't `kill -9` itself
at a moment chosen from outside, it can't power off its own VM, and
Smoker's `node-kill` doesn't kill anything. It closes the node's gossip and
Raft transports and leaves Bun running, so the home's writer-lease renewals,
which go over HTTPS to the leader, keep arriving. A home that renews its
lease is never failed over. That's the right answer for a node that's
still talking to the leader, and the wrong fault for this profile.

So `scripts/release/qualify-failover-recovery.sh` is a release lane, like
the clean-machine restore before it. It builds its own three-node
quickstart cluster, gives nodes 1 and 3 Btrfs volumes, and runs
`failover-ledger`, the soak's ledger writer under another name, with a
standby. It has a shell on every VM, so every fault is the real thing:

| Fault | How |
|---|---|
| Bun crashes | `kill -9` of `reliaburger.service`'s main process. `KillMode=process` keeps the containers, and systemd restarts Bun, as after a real crash |
| Power cut | `limactl stop --force` |
| Partition | an nftables table on the home that drops everything to and from its two peers, leaving the Mac's own connections alone |
| Hung Bun | `SIGSTOP` |
| Late answer | `tc` netem holding the home's traffic to the leader's API back 1.5 s |

`failover_recovery.py` lists the fourteen scenarios and says what each one
proves, and it judges what the script records. The scenarios run back to
back on one cluster, each from wherever the last one left the app, so the
home and the standby swap sides as it goes.

### Fourteen ways to break one failover

The phases are few, because the failover is one Raft entry. Before it, the
leader waits: two minutes of gossip calling the home dead, 80 seconds of
silence. Then the entry commits, the standby makes its cut the live volume
and starts the app, and the record runs through `active` to `completed`.
Then the old home comes back and becomes the standby. A crash can land in
each, on each node that has a part in it:

- **`standby-crash-waiting` and `standby-crash-activating`.** The standby's
  Bun dies while the leader waits, and again the moment the record
  appears, mid-activation. The activation is built to finish after a crash
  from its receipt, and a new home never starts on an empty volume; this is
  where that gets tested with a real process and real Btrfs.
- **`leader-crash-waiting`.** A leader change mid-failover: the leader's
  Bun dies 100 seconds into the wait, 20 seconds before it would have
  decided. Spike F1's m4 says a new leader must not trust a silence it
  didn't see, so the check is a number: the failover must come at least
  `failover_after` after the crash. A leader that carried the old count
  over would decide within seconds.
- **`home-leads` and `leader-lost-waiting`.** Both came with the
  [three-minute window](#one-number-not-one-number-and-a-minute). The home
  loses power while it leads, and the app must still fail over by itself:
  that's the ten seconds the sum allows for a takeover, so the record also
  says how long each one really took. Then the leader is lost during the wait,
  at the same window, and the app must *not* fail over. It waits for a
  person, and `relish wtf` has to say so with the sum. No command hands the
  lead to a node, so the script stops whoever else leads, until the home wins
  an election. At first it only killed the leader's Bun. systemd had that Bun
  back in about eight seconds, and it went on leading in the same term:
  fifteen kills made one election, and the home never got its turn.
- **`leader-crash-committing`.** The leader dies the moment its entry is in
  the log, before it learns the outcome. The next leader reads the entry and
  writes no second one: the scenario counts the app's failover records.
- **`new-home-crash-serving` and `old-home-crash-rejoining`.** After the
  decision, the crash moves to the nodes doing the work: the new home once
  it serves, and the old home while it's being made the standby again.
- **`home-returns-waiting` and `home-returns-committing`.** The home comes
  back 30 seconds into the wait, when nothing should fail over, and again
  the instant the failover commits, when its placement checkpoint still
  names it and it must not start the app.
- **`zombie-partitioned` and `zombie-hung-bun`.** The home is cut off with
  its container running, once with its Bun alive and once with its Bun hung
  as well. Here the ledger earns its keep: the old home's own copy, read
  from its disk while it's still cut off and again from the copy it keeps
  aside, must hold no write later than 60 seconds after the cut. The lease
  ran from a renewal sent before the cut, so that's its longest life.
- **`late-grant`.** Spike F1's m3. The home's renewals are held back
  1.5 seconds, Bun is frozen, and `ss` is asked whether Bun's connection to
  the leader has sent data more recently than it received any: if so, a
  request was in flight when it froze, and its answer is now sitting in
  the socket. Bun stays frozen through the whole failover and wakes the
  moment the record appears, before it can have heard of the new placement.
  The answer it reads first was sent more than two minutes ago. Because the
  lease runs from the send, that grant has already expired, and nothing
  restarts. `ss` can't tell a renewal from any other request, and tokio may
  poll the request's two-second timeout before the answer, so the record
  says whether a request was caught in flight, and the deterministic half
  of the check is a unit test on the product's own book and owner,
  `a_grant_that_lands_after_the_whole_silence_starts_nothing`.

Every scenario that fails over is then judged the way the soak's lane
judges one, by the same function: served again within its bound, the loss
by the ledger within `max_loss` and within what the record names, every line
written before the cut present on the new home, no write in a copy kept
aside after the decision, and the old home the standby again. On top of
that, exactly one node writes at the end (read from the ledgers' newest
lines, not from the reports, because a partitioned node's last report still
says `running`), exactly one failover per loss, and the fault landed where
its scenario says. A crash meant for the activation that found the record
already `completed` missed its phase, and fails rather than passing a test
it never ran.

### What it found

Its first power-off found a bug in the harness, not the product, and it
was in the soak's lane too. The old home came back from the power cut and
its Bun wouldn't start: `cannot retire artifacts for
default__failover-ledger-0: Read-only file system`. The Btrfs loop file
had been mounted read-only. systemd had started the mount from
`/etc/fstab` before it remounted the root filesystem read-write, and
`mount -o loop` on a file it can't open for writing quietly makes a
read-only loop device. The kernel logged nothing wrong, because nothing
was. One more option, `x-systemd.after=systemd-remount-fs.service`, fixed
both lanes, and a test keeps it there.

Its second scenario explained a number. With the home off and the
standby's Bun killed as well, only one of three council voters is left, so
the leader can't prove it leads and steps down. The next leader counts
`failover_after` from its own takeover, exactly as spike F1 asks, and the
app served again after 210 seconds instead of 135. That's the price of a
three-node cluster losing two Buns at once, and it's within the bound.

The third scenario found a product bug, on both platforms
([#3341](https://github.com/reliaburger/reliaburger/issues/3341)). The
scenarios run back to back, so by then the app had failed over from node 1
to node 3, back to node 1, and now to node 3 again. Node 3 never started it.
Its log said why, in two lines that took a while to connect:

```text
moves: default/failover-ledger-0 can't start here yet: the standby's cut it failed over to isn't live (/data's copy from cut g1-1 isn't in place)
orchestrator: deploy of failover-ledger/default failed: volume /data already exists with size none, so it can't take size 128Mi
```

`g1-1` was the first failover's cut. The council tells a target about a
move past activation for as long as the replica is placed on it, so the
copy is always switched in before the replica starts. That's right for
one move. With the replica back on node 3, node 3 heard of both failovers.
The first one's staged copy was long gone, its switch failed, and the guard
did what it's built to do and left the replica out of that pass. Then the
third failover, later in the same loop, looked for the app's spec in that
pass to size its volume, found nothing, and made the copy live with no size.
Every deploy after that refused it. Nothing was lost and nothing wrote
twice: the app simply stayed down until the failover was held for recovery.

The fix is two conditions. A target hears only of a replica's latest move
that wasn't cancelled, because a later one has taken the replica on since
(a cancelled one never did, so it doesn't count). And a failover's
activation waits for a pass that carries the app's spec, rather than record
a volume it can't size. A unit test pins each, and neither needed a crash:
the crash only happened to land on the third failover. That's why the
profile chains its scenarios on one cluster rather than building a fresh
one for each. A clean cluster for every scenario would have tested twelve
first failovers.

The review of that fix found the same mistake on the other end, and it was
worse ([#3345](https://github.com/reliaburger/reliaburger/issues/3345)). A
source also hears of a move after it ends, so it can label its old copy as
the move's tombstone. It heard of every such move, for good. When a replica
left a node and came back, and the first move's tombstone was gone (a cold
move's expires after a day, and an operator can delete a failover's), the
next pass found no tombstone, took the copy at the live path for the old
one and renamed it aside. That copy was the live one, freshly switched in by
the move back. The app kept writing into the renamed directory, which the
node would age and delete. This had been possible for cold moves since
0.4.1. Now the council stops telling a source about a move away once a
later move has brought the replica back to it, and the node's guard also
skips such a move itself, in case a leader's state lags. Our first fix went
further, and only told a source about the replica's latest move; the
re-review caught that it was too much. A replica that fails over from a to
b and then moves on to c still owes a its failover: when a comes back, it
must fence the replica and set its diverged copy aside, and it can only do
that if it hears of the move. "Superseded" means "came back here", not
"moved again". The test runs the outgoing pass on a node that a cold
move, and then a failover, brought the replica back to, and checks the live
copy is still there with its writes.

### Twelve out of twelve, twice

With the fix, the whole profile (twelve scenarios then) passed on both
platforms on 29 December 2026, against development binaries from the train: on the Mac, where the
quickstart's VMs run under Apple's Virtualization framework, and on Linux,
where they run under QEMU with KVM (inside a Lima VM, with nested
virtualisation). Each run took about 40 minutes. The numbers agree to
within a few seconds:

| Scenario | Served again (Mac / Linux) | What else it showed |
|---|---|---|
| `power-off` | 134 s / 133 s | 6 s of writes lost by the ledger; the record's bound says 59 s |
| `standby-crash-waiting` | 211 s / 213 s | the lost quorum restarts the count |
| `standby-crash-activating` | 157 s / 160 s | the crash landed in `activation-authorised` both times |
| `leader-crash-waiting` | 252 s / 251 s | decided 147 s after the old leader died: no inherited silence |
| `leader-crash-committing` | 160 s / 158 s | one failover record, not two |
| `new-home-crash-serving` | 134 s / 133 s | the app kept running through its Bun's restart |
| `old-home-crash-rejoining` | 131 s / 129 s | killed while `seeding`; current again afterwards |
| `home-returns-waiting` | 39 s / 51 s | nothing failed over |
| `home-returns-committing` | 129 s / 133 s | the old home's new boot never wrote a line |
| `zombie-partitioned` | 134 s / 133 s | the zombie's last write 47 s / 49 s after the cut |
| `zombie-hung-bun` | 131 s / 132 s | 43 s / 40 s, with Bun frozen throughout |
| `late-grant` | 134 s / 136 s | 49 s / 45 s; a request was caught in flight both times |

The zombie's numbers are the ones the writer lease exists for. Its last
renewal was sent at most 10 seconds before the cut, so its lease ran out
at most 60 seconds after it, and its owner stopped the app 10 seconds
before that: between 40 and 50 seconds after the cut, every time, with
Bun alive, hung or frozen. The leader decided at 127 to 129 seconds. Over a
minute separates the last write of the old home from the first of the new
one, and the ledger shows it.

Two scenarios needed a second try at their timing, not at the product. On
Linux, `relish local start` had waited for the old home's API for so long
that the old home was already the standby again when the scenario went to
crash it, so `old-home-crash-rejoining` now starts the VM with `limactl
start` and watches the guest for the copy it sets aside, which is the first
sign that it has heard of the failover. And a scenario that misses its
phase fails rather than passes, which is how we noticed.

The review that found #3345 also tightened the profile's own claims. "Never
two writers" had rested on the serving copy's ledger and on what the old home
set aside after the decision. Now every scenario reads every copy of the
volume on both nodes that can run the app, joins each writer's run across
the copies it appears in, and fails if any two runs overlap in time. By the
last scenario each node holds six copies, the history of every failover so
far, and on the Linux run after the fix none overlapped: 12 of 12 again.

### The check that passed an empty volume

On 1 January 2027, `leader-lost-waiting` passed, and it shouldn't have. In
that scenario nothing may fail over: the app waits for its home and goes back
to it. The record said the app was serving and its ledger had no gaps. Both
were true. But the app was serving on the *other* labelled node, and its
ledger began at line 1, because its volume was new. The 113 lines written
before the fault were still on the old home, and no check looked for them.
[Chapter 2](02-finding-friends.md) has the bug (#3454). This is about the
check.

"It serves, and its ledger is whole" describes an app that kept its data. It
also describes one that lost everything and started again. So each scenario now
reads the home's ledger before the fault too, and compares. The serving ledger
must start with the same run at the same first line, and it may go back only
as far as the cut the failover's own record names. Without a failover it may
not go back at all, and the app must be on the home it had.

The run that fooled us is now a fixture: its first six scenarios, as recorded,
in `fixtures/failover-recovery-empty-volume.jsonl`. The test judges the sixth
a failure and the four before it a pass, so the new rule isn't just stricter
about everything. Since the bug was a race, a full run does this scenario three
times.

## Pulling the plug for real

Twelve scenarios in VMs prove a lot, but a VM never had its power lead
pulled. So on 30 December 2026 the maintainer pulled one, on the Wyse 3040
running our PostgreSQL, on the frozen train
([record](../qualification/2026-12-30-v0.4.2-exit-test.md)). The database
served again from its standby 159 seconds later, having lost 76 rows, about
135 seconds of writes, against a `max_loss` of five minutes. The node came
back, didn't start the app, and kept its old copy aside. Then the Ethernet
cable of a running home came out, which is the zombie case on real copper:
the home stopped its own apps 43 seconds later with no cluster to tell it
to, and the new home's first write came 117 seconds after the old home's
last. Both times the node taken away was also the council's leader. A
restore onto another node and a rehearsal passed too.

The run found one thing worth fixing. A home cut off from the cluster keeps
taking its scheduled snapshots, and uploads them once it's back, so for a
while a restore that picks "the newest archive" can pick the old home's.
On the Wyses the stale archives showed up in the listing but were never the
newest. 0.4.2 ships with it as a known issue, and with the advice to name
the archive shortly after a failover
([#3367](https://github.com/reliaburger/reliaburger/issues/3367)). 0.4.3 fixes it,
as "An archive from a home that had moved on" above describes.

The release gate then ran the failover-recovery profile on the candidate's
own build, 12 of 12 on the Mac and 12 of 12 on Linux, rebuilt a three-node
cluster from its object store alone in 430 seconds, and ran the soak's new
lanes on probation: in the 8-hour final, four failovers out of four, none
losing more than 60 seconds, with never a second writer
([closure](../qualification/2026-12-31-v0.4.2-release-closure.md)). 0.4.2
went out on 31 December 2026.

