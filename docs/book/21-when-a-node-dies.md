# When a Node Dies

<!-- Draft: written PR by PR through 0.4.2. The opening and the writer lease
come with #3249 (spike F1); this part is work group 2, restore onto any node
(#2115). The two halves join when the train merges them. -->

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
2. **A dead home needn't fence.** A cold move whose source dies before it
   fenced the replica is cancelled, because the source holds the only copy.
   For a restore, a dead home is the whole point. The leader takes the move
   past `Prepared` without the home's `Fenced` report, and the epoch that
   activation hands the target keeps the home from running the replica if it
   ever comes back. A live home (an app you stopped) still fences first, as
   a cold move's source does, so its runtime has really let go of the volume.
3. **A failed archive cancels with its code.** The target reports
   `RestoreFailed { code, reason }`, and the leader cancels the restore with
   `MoveChange::RestoreFailed`, which records the reader's code on the
   record. `relish move status -o json` shows `restore.failure: "wrong_key"`,
   say, and an agent can tell a missing key from a corrupted archive without
   parsing English.

Everything after activation is the cold move's code, untouched: the target
switches the staged copy in before the replica can start, reports `Started`
and then `Healthy`, and the old home renames its copy to a tombstone.

One more thing activation does for a restore: it starts the app. A restore
of a stopped app has no placement to move, so activation removes the app
from the stopped set and places the replica on the target. You stopped the
app only so nothing would write to the old copy; once the new copy is in
place, there's no reason to keep it down, and a restore that ends "healthy on
node-2" is a much better promise than one that ends "go and start it".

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
2. Download the archive beside the staging, check its length and digest,
   then unpack it, counting bytes as it goes, so the leader's stall deadline
   sees a large restore making progress rather than a stuck one.
3. Sync every file and directory, then write the receipt, durably.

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
restore waits for its live home to fence; a dead home's doesn't, where a cold
move is cancelled; an app started again cancels it; a failed archive cancels
it with the reader's code. The council's tests check that the admission
refuses a running app and a restore missing a volume, and that activation
places the replica on the target, un-stops the app and bumps its epoch.

`cluster::move_guard`'s tests run the target half against a real exported
archive in a `file://` store: a staging half-filled by a crash is emptied and
filled again, the live volume is untouched until the switch, and the switch
keeps the old copy aside. An archive sealed under another key, or by another
cluster, or whose manifest is gone, fails with `wrong_key`, `other_cluster`
or `manifest_missing`, and leaves nothing that could be switched in.

`make test-cluster` runs the whole thing on two in-process nodes: the restore
is refused while the app runs, then the app is stopped, the restore unpacks
the archive onto the other node, the app starts there on the archive's data,
and the old home keeps its copy as a tombstone. `make test-linux` runs the
target half as root onto a Btrfs subvolume with a quota, a loop-ext4 image
and a plain directory.
