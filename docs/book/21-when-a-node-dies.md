# When a Node Dies

<!-- Draft: written PR by PR through 0.4.2 (#2114). The opening and the
writer lease came with spike F1, the standby copy with group 3; failover,
restore and rehearsals follow with their groups. -->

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

The pieces the product will use are small pure functions:
`WriterLease::grant` and `WriterLease::allows` for the owner,
`should_fail_over` for the leader, and `required_margin_us` for the bound.
Pure functions again, as in Chapter 20, because a function of its inputs is
one you can run a hundred thousand times with made-up clocks.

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

### What the lease can't promise

Two honest limits.

A council without quorum for about 40 seconds stops every standby-protected
app. The home can't tell "I'm cut off" from "nobody can answer me", and
stopping is the only safe guess. Raft elections take seconds, so only a real
outage hits it.

And the lease assumes the home's clock counts while the home is paused. Pause
a whole VM in its hypervisor and its boot clock may stop with it; thaw it
after the standby has taken over, and it wakes up with time left on its lease
and writes until it runs out. The model shows both sides of that:
`a_vm_whose_clock_stops_while_frozen_breaks_the_lease`, and with a clock that
counts, an overlap of just the kill itself. Those writes land on the old
home's copy, which we keep aside rather than delete, but they're writes a
client was told had succeeded. Measuring what a paused QEMU guest's clock
really does is on group 4's list.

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
copy runs every half of that, and `relish inspect` will *compute* the
downtime bound and show it, without promising it.

The window is a newtype, `MaxLoss(Duration)`, and it parses itself:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct MaxLoss(Duration);
```

Chapter 18 met `try_from = "String"` with `StopSignal`: serde reads the
value as a `String` and hands it to our `TryFrom<String>`, which here parses
`"5m"` and checks it's between a minute and a day. So a config with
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
stored. A stale standby is a current one whose cut has grown older than
`max_loss`, and nothing happens in the cluster to make it so; time just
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

So the loop, from the standby's side, every half of `max_loss`:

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
`reliaburger_standby_copy_age_ratio` with a copy (`standby_stale` past 1),
`reliaburger_standby_seeding_ratio` while a first copy is on its way, over
the window plus an hour (`standby_seeding_slow` past 1), and
`reliaburger_standby_lost` at 1 while no node can hold one
(`standby_lost`). The hour is `SEED_ALLOWANCE_SECS`: a first copy sends the
whole volume, and holding it to the window alone would flag every large
one. `relish wtf` uses the same deadline for `standby-seeding-slow`, so the
two never disagree about what's slow.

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
standby seeds. The guard, `new_volume_elsewhere`, is now "the replica is on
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

### What the tests check

- `a_stale_or_lost_standby_is_a_warning_and_a_current_one_is_ok` and
  `an_unprotected_volume_app_is_a_warning_unless_its_node_archives` drive
  `relish wtf`'s diagnosis from fixed evidence.
- `a_standby_app_says_where_its_copy_is_and_how_old` pins `relish inspect`'s
  line, and `a_stale_or_lost_standby_is_a_note_and_a_current_one_is_not`
  the note under `relish apps`.
- `standby_stale_fires_past_the_window_and_clears_after_a_new_copy` runs
  the alert rule against a ratio that crosses 1 and comes back.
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

