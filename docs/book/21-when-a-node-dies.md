# When a Node Dies

<!-- Draft: written PR by PR through 0.4.2 (#2114). The opening and the
writer lease come with spike F1 (#3249); this file starts with group 3's
standby copy, and the sections merge into one chapter on the train. -->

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
