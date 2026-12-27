# When a Node Dies

<!-- Draft: written PR by PR through 0.4.2 (#2114, #2115). So far: the
opening, the writer lease, restore onto any node and the clean-machine
restore; the standby copy, failover and rehearsals follow with their
groups. -->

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
   presigned query, since the move's record is readable by any token), then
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
   sees a large restore making progress rather than a stuck one.
4. Sync every file and directory, then write the receipt, durably.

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
archive cancels it with the reader's code and a hint. The council's tests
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
now a node of that name is alive again, with an empty disk. So the app starts
there, on a new, empty volume. Nothing is lost (the archive is still in the
bucket) but the app is running on nothing. The drill's `cr-one` lives on node
1 to show exactly this, and the fix is the restore you'd expect: stop it,
restore it onto its own home, and apply it again. The empty volume is kept
aside as an orphan rather than deleted. Apps whose homes were node 2 and node
3 are the other case: those names never come back, so the council keeps them
waiting, and `relish snapshot restore --node-is-off` releases each one onto a
new node.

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
