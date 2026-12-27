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

Each assignment also gets a **generation**. A new node, or a new home after a
move, starts a new one, and every cut names the generation it was received
for. This is the move record's epoch idea from Chapter 20 again: a slow
node's report of a cut for an assignment that's since been replaced arrives,
names generation 1, finds the record at generation 2, and changes nothing.
The cut also records the replica's *ownership* epoch when the home took it,
because the failover will want to know whether a cut came from the current
owner's data or from before the replica last moved.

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
and when it wouldn't, `wtf` can say so before it matters.

Moving a standby costs a full copy, so the leader is reluctant to. A node
that misses a report keeps its standby. So does one that's cordoned: it's
taking no new work, but its copy is still good. Only a node gossip has
called dead for two minutes (the same bound as the failover's, so a reboot
never triggers a re-seed), or one that's retired, or whose labels or Btrfs
volumes have gone, hands the standby on, and the record says why.
