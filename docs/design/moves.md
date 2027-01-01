# Moves: carrying a replica to another node

**Status:** Partly shipped: being built for 0.4.1 ([#657](https://github.com/reliaburger/reliaburger/issues/657)): step 1's record and fences are in the code; the orchestration, volume transfer (step 2) and the loop-ext4 and Btrfs backends (step 3) are on their review branches.
**Reconciled against:** not reconciled
**Sketches:** the `relish move` commands, volume transfer and everything under "Open seams"

Until step 2 lands, the council refuses to move an app with a managed volume,
by name.

The plan is [0.4.1, "Planned maintenance"](../plans/archive/2026-12-06-plan-0.4.1.md),
group 4. The mechanisms come from the
[move plan](../plans/2026-10-09-plan-container-migration.md#cold-moves) and its
[research](../plans/2026-09-28-research-container-migration.md#56-activation-fencing-and-recovery);
where they disagree with the [0.4.x review](../plans/2026-11-19-review-0.4.x.md),
the review wins.

## What a move is

A move hands one **logical replica**, an app's ordinal, from a source node to
a target node. The replica keeps its ordinal, so its instance keeps its name
(`{app}-{ordinal}`), its service name and its DNS. Its host PIDs, owner records
and cgroups are new on the target. A cold move stops the replica on the source
and starts it fresh on the target, carrying its managed volumes (from step 2).
Checkpoint and live moves are Later ([#658](https://github.com/reliaburger/reliaburger/issues/658)).

```sh
relish move <namespace>/<app> --to <node> [--replica N]
relish move status [<move-id>]
relish move cancel <move-id>
```

The issue sketched `--mode cold`; while cold is the only mode the CLI has no
`--mode` flag (the record and the API carry the mode). `POST /v1/moves`
(admin), `GET /v1/moves` and `POST /v1/moves/{id}/cancel`
(admin) serve them. The API resolves which replica is meant (the app's only
one, or `--replica N`) and leaves admission to the council.

## The record

`src/moves/types.rs`. A `MoveRecord` lives in the council's
`DesiredState::moves` and walks the research's phases:

```text
Requested -> Prepared -> SourceFenced -> StateReady -> ActivationAuthorised
          -> Active -> SourceIndependent -> Completed
```

with `Cancelled` before activation, and `RecoveryRequired` and `Released`
after it. Each
change (`RaftRequest::Move`) names the move and the epoch it was decided at.
It applies only from the phase just before the one it asks for; a repeat of a
change already applied changes nothing; anything else is refused. So a late or
duplicated message can't take a move backwards or skip a step.

| Phase | Who moves it there | On what evidence |
|---|---|---|
| Requested | an operator, or a drain | admission against desired state |
| Prepared | the leader | the target reports it holds the replica and its image |
| SourceFenced | the leader | the source reports its fence is on disk at the move's epoch and the replica has stopped |
| StateReady | the leader | the target holds the replica's state (nothing to carry without volumes) |
| ActivationAuthorised | the leader | the replica is still placed on the source; commits with its placement on the target |
| Active | the leader | the target reports it has tried to start the replica |
| SourceIndependent | the leader | nothing on the source is needed (always true for a cold move) |
| Completed | the leader | the target reports the replica healthy |
| Cancelled | an operator, or the leader | before activation only: a cancel, a new spec, the replica stopped or scaled in, the target down, cordoned or retired, the source down before it fenced, `PREPARE_DEADLINE_MS` without progress, or a volume import, or the source's hashing before it, under `IMPORT_FLOOR_BYTES_PER_SECOND` over `IMPORT_WINDOW_MS` or longer |
| RecoveryRequired | the leader | after activation only: no start within `START_DEADLINE_MS`, or not healthy within `HEALTHY_DEADLINE_MS`. The target keeps the replica and keeps trying it; the move holds it there |
| Released | an operator (`relish move resolve`), or the leader | after activation only: the move ends without completing and stops holding the replica, which ordinary scheduling then places. The leader releases a move whose target is down or retired, so a move never pins a replica to a node that can't run it |

Deadlines run from when *this* leader first saw the move in its phase (an
`Instant` in its memory, forgotten when it stops leading), so a new leader
whose clock runs ahead doesn't cancel or hold a move the moment it takes
over. Before activation the record's own clock caps that too
([#3099](https://github.com/reliaburger/reliaburger/issues/3099)): once the
record has sat in its phase for `RECORD_CLOCK_MARGIN` (3) times
`PREPARE_DEADLINE_MS` by the time written into it, the leader cancels. A
leader that changes faster than the deadline restarts every leader's own
clock, and without the cap a stuck move would never end. The margin leaves
twenty minutes for two leaders' clocks to disagree, and a cancel before
activation is always safe. After activation the record's clock never forces
anything: holding a healthy move for recovery because a clock was wrong
would cost an operator a `resolve`.

The cap reads only `changed_at_unix_ms`, so anything that commits progress
to the record moves it on. Step 2 commits a volume import's progress there
(`MoveChange::Progress`, at most every five minutes while the bytes grow),
and the hashing before it commits `MoveChange::Alive` (#3138, below), so a
big transfer that keeps to the floor is never capped, however long it takes
in all.

## Ownership epochs and the node fence

Every replica a move has touched has an **ownership epoch** in
`Moves::epochs`; one that never moved is at 0. Activation hands the target
`epoch + 1` in the same entry that places the replica there. A cancel before
activation hands the source `epoch + 1`: the source may already have fenced
the replica at the move's epoch, with its report lost on the way.

Each node keeps a **move fence** (`src/moves/fence.rs`, `move-fence.json` in
its state directory): for each replica it gave up, the highest epoch it gave
up. A node runs a replica only at an epoch above its fence for it. The source
writes the fence *before* it stops the replica, and stops the replica before
it reports. So:

- a Bun that crashes after writing the fence finds it on restart, and stops a
  container that kept running;
- an assignment from before the move, arriving late, names an epoch the fence
  covers, and starts nothing;
- the leader authorises activation only on the report, so the target can't
  start before the source has stopped.

The node's decision is pure (`src/moves/node.rs`): from its grants (replica
and epoch), its moves, its fence and what it runs, it returns the actions to
carry out in order (fence, stop, adopt, start, report), stopping at the first
that fails. A replica still running at an older epoch than the one granted
(a cancel that came before the fence) is the same execution, and takes the new
epoch rather than restarting.

## On a running node

The leader serves two more fields at `/v1/placements/{node}`: `epochs` (each
replica placed on the node that a move has touched, at its epoch) and `moves`
(the moves the node is source or target of). The placement reconciler passes
every poll through `MoveGuard::admit` (`src/cluster/move_guard.rs`) before it
acts: it writes and syncs the fences the moves ask for, then strips each
replica the fence doesn't allow at its granted epoch. A stripped ordinal is
scaled in; an app with none left on the node is retired. A fence that can't
be written skips the poll. After the pass, the guard reads the runtime's
inventory and posts `moves::node::reports` to the leader's `POST
/v1/moves/report` (system principal; every report must name the node whose
certificate sent it). The leader keeps reports in memory; nodes resend them
every pass, so a new leader learns them within one. `bun::moves::run_move_leader`
runs on every node and, on the leader, applies `plan::next` to each move in
flight once a second.

The target reports `Prepared` as soon as it sees the move; it pulls the image
when it starts the replica. Pulling ahead, while the move is prepared, comes
with the volume transfer in step 2.

## Carrying a volume (step 2)

`src/moves/volume.rs`, driven by `MoveGuard::carry_volumes` on each node.

A volume app may move unless another of its replicas uses the app's volume
on the source or the target (a managed volume is per app per node;
`SharedVolume`). Its record says it `carries_volumes`, which, and whether
one has a size (`sized_volumes`), and the leader then takes `SourceFenced`
to `StateReady` only on the target's `Imported` report.

Every backend moves (step 3). The data always travels as the verified file
tree; what changes is how each end holds it. The source's manifest carries
the volume's recorded size and the container user its record says it was
last handed to (`owner`, #3329), both under the digest; the target's record
takes the owner at the switch, so the first start keeps the files' owners
rather than handing the tree over. For a loop-ext4 volume it
leaves out the filesystem's own `lost+found`. The source mounts a loop
volume's image before it walks it (after a reboot nothing has, and the walk
would read the empty mountpoint), and unmounts it before it renames it to
its tombstone, image and record with it. The target makes its staging with
the backend a fresh volume of that size would get on that node
(`VolumeManager::prepare_move_staging`, through the same `select_backend` a
deploy uses): a plain directory, a Btrfs subvolume with the quota, or a
loop image of the size mounted at the staging path. The import fills that
root rather than replacing it. At the switch the target unmounts a loop
staging, renames the image with the directory, and records the volume with
the backend it made and the moved size, so the next deploy takes it as
provisioned (and remounts a loop image as it would after a reboot). Before
it moves an older copy at the live path aside, the switch unmounts it too:
loop mounts outlive their app, so a node may still hold one from an earlier
placement, and Linux won't rename a mountpoint. A sized volume whose files
add up to more than its size (a compressed or reflinked Btrfs volume can)
fits no target: the target refuses it as soon as it reads the manifest, and
since a refusal cancels any move before activation, the source runs the
replica again within a pass instead of after the import's deadline. A
cancelled staging that is a Btrfs subvolume goes with `btrfs subvolume
delete`, and its qgroup with it. So a
volume can change backend as it moves, a loop volume onto a Btrfs node
becoming a subvolume with the same quota, and always gets the one that node
would have given it.

Carrying a volume has two stages, and the leader watches each. First the
source hashes the whole volume for its manifest; until that is built the
target has nothing to write. Then the target copies. A 150 GB volume read at
150 MB a second takes about 17 minutes to hash, so the first stage can
outlast any fixed deadline, as the second can.

Each stage has two limits, and neither is the volume's size. The first is a
stall. The source reports `Hashing` with the bytes it has read and the
entries (files, directories and links) it has described; the target reports
`Importing` with the bytes it has written and the entries it has made
(#3176). Any growth of any of them starts the leader's clock for the phase
again, so only `PREPARE_DEADLINE_MS` with no growth at all cancels the move.
`Importing` with zero bytes and zero entries is no growth and starts no
clock: it only says the target is waiting for the manifests (#3138
review, F1; before it, the clock ran through the whole hashing, and no
volume that took more than ten minutes to hash could move).

The second is a floor on the pace (#3138). Growth alone isn't progress: a
few bytes every few minutes would restart the stall clock for ever, with the
replica stopped behind its fence. So the leader also measures. It marks the
count at the import's first byte or entry (or, for a leader that takes over, at its
first sight of an import under way), and at each growth it looks at the
stretch from the mark to that growth (`ImportPace`, judged by
`ImportPace::course`):

- shorter than `IMPORT_WINDOW_MS` (ten minutes, the stall's own allowance):
  too soon to say;
- at or above `IMPORT_FLOOR_BYTES_PER_SECOND` (64 KiB a second) over the
  whole stretch: on course, and the mark moves up to here;
- below it: the leader cancels the move, with the numbers in the reason
  (what arrived, in how long, how much is there, the floor), and the source
  runs the replica again as after any cancel before activation.

The mark is the first byte, not the leader's first sight of the import. The
target reports `Importing` from the moment it asks for the manifests, so a
stretch from first sight would count the hashing against the copy: a first
megabyte after 17 minutes of hashing would read as a megabyte in 17 minutes,
and a slow link that works would be cancelled for the minutes it couldn't
start in.

Each entry counts for a second's worth of bytes (`ENTRY_BYTES`), so the
floor is 64 KiB or one entry a second, or any mix. The copy syncs every file
it makes, so copying a volume of many empty or tiny files (a maildir, a
`node_modules` tree) is all creates and syncs and hardly any bytes; bytes
alone would call a healthy disk slow, and a long run of empty files would
grow nothing at all (#3176). The target counts an entry once it is made and,
for a file, synced: the import's `Step`s that made one
(`Step::made_an_entry`).

The hashing is held to the same floor (`HashingPace`), from the leader's
first sight of a `Hashing` report. A hash that trickles is the same hole as a
copy that does, and a source that can't read its volume at the floor can't
feed a copy at the floor either. Hashing a volume of many tiny files is all
opens and seeks, so its entries count the same way. The hashing stops mattering at the copy's first byte, or when the
source says its manifests are built (`done`): from then on a `Hashing` report
moves no clock, so a source that kept reporting growth couldn't hold a
stalled copy's deadline off.

The leader never learns a volume's size, and doesn't need it: a rate bounds
every stretch, and a volume of any size gets the same treatment. An import
that keeps to the floor for every stretch finishes within its bytes divided
by the floor. It also means the leader never needs the
manifest, which only the source and the target read. A cap on the whole
import (a base plus the size over a floor) would bound the same thing and
react far later: at 64 KiB a second a 30 GiB volume is allowed five and a
half days, and a trickle would hold the replica down for all of them before
the cap fired. The floor ends a trickle at its first whole window.

64 KiB a second is far below hardware that works: a 100 Mbit link carries
about 180 times as much and a 10 Mbit one 18 times, and the slowest eMMC
writes megabytes a second. It's low on purpose. The import syncs every file,
so a volume of many small files moves few bytes a second on a healthy node,
and cancelling a healthy copy is worse than waiting for a slow one. The
stretch is an average, so a pause inside it is forgiven if the whole kept to
the floor.

The stretch ends at the last growth, not at "now". When a volume's bytes are
all in, the target still syncs directories and writes its receipt; nothing
grows then, so that tail is never judged slow, and only the stall clock runs,
as before. A small volume is the same case: its bytes are in before a window
is up. So is the gap between the two stages, while the target checks its
free space and makes its staging (a loop image, for a sized volume): the
stall clock alone covers it, from the hashing's last growth.

The cancel reasons say which stage it was:

- a copy under the floor: `target B wrote only 4.0 KiB of default/web-0's
  volumes in 11 minutes (5.0 GiB so far), under the floor of 64 KiB a
  second`;
- a hashing under the floor: `source A hashed only 4.0 KiB and 1 entry of
  default/web-0's volumes in 11 minutes (5.0 GiB and 341 entries so far),
  under the floor of 64 KiB or one entry a second; the copy to B hadn't
  started`;
- a hashing that stalled: `source A was still hashing default/web-0's
  volumes and hashed nothing more for 10 minutes (5.0 GiB and 340 entries so
  far); the copy to B hadn't started`;
- any other stall in the phase (the target never asked, the manifests were
  built and no byte followed, a copy stopped): `it stayed source-fenced
  within 10 minutes`, as before.

The marks are this leader's own, like every other clock here: a new leader
marks at its first sight of the hashing or of an import under way, wherever
the count stands, and starts a fresh window. What
crosses a change of leader is the record. The leader commits an import's
progress to it (`MoveChange::Progress`), which moves the record's
`changed_at`, at most every `PROGRESS_COMMIT_MS` (five minutes) and only
when the bytes gained since the last commit keep to the floor over the time
since. So a clock read from the record, such as a cap on how long a move may
wait before activation, sees a healthy import as alive and a trickle as
stuck.

The hashing has no bytes to commit, and the cap above reads the record's
clock, so a hash longer than the cap was cancelled whatever its pace. The
leader commits `MoveChange::Alive { id, epoch, at_unix_ms }` for it instead
of a `Progress` with no bytes: `Progress` keeps its one meaning, and the
council goes on refusing one that brings no more bytes. `Alive` moves only
`changed_at`, only forward, and only while the move at that epoch is
`SourceFenced`. The planner (`plan::alive_due`) commits two moments, both
ones this leader measured, and the change carries the moment, not the time
of the commit:

- while the source hashes, the end of the last stretch that kept to the
  floor (when the watch's mark last moved up, `HashingPace::
  kept_pace_ms_ago`), once that is `PROGRESS_COMMIT_MS` newer than the
  record's clock;
- when this leader saw the hashing go from running to done
  (`HashingPace::finished_ms_ago`), until the target's first byte, once
  that is `HASHED_COMMIT_MS` (a minute) newer. The copy's first `Progress`
  then owes the floor's share from the end of the hashing.

Applying the change puts the record's clock at the moment, so the same
moment is never due again; no flag records that it was sent. The margins
keep a millisecond of drift between the leader's two clocks from being
committed. A stalled move is never committed alive: the stall deadline is
checked first.

A new leader has measured nothing. It needs a whole window
(`IMPORT_WINDOW_MS`) before it has a stretch, and one whose first sight of
the hashing is of a finished one never saw it end. So leaders that change
faster than the window commit nothing, and the cap ends the move
`RECORD_CLOCK_MARGIN` deadlines after the last proof, as it did before. A
healthy hash loses its move in that case; the replica goes back to its
source.

Only a move in `SourceFenced` that carries volumes listens to `Importing`
or `Hashing`. A node that kept reporting growth in another phase would
otherwise restart that phase's deadline for ever, the start and health
deadlines after activation included. `Hashing` counts only from the move's
source, `Importing` only from its target.

How the source hashes. The hashing is a job that belongs to the move, not to
the request that asked for it (`moves::serving::manifest_job`). The target's
first `GET /v1/moves/{id}/volumes` starts it on a blocking thread; every
later ask finds the same job, and its manifests stay with the move, so the
volume is hashed once. An ask the job doesn't answer within two seconds
(`MANIFEST_WAIT`) gets `202 Accepted` with the counts so far, and the target
asks again, so no request is held open for the minutes a hash takes, and a
target whose move is cancelled stops asking within one answer. The job
counts what it reads (`HashProgress`), and the source's reconciler puts the
counts in its `Hashing` report each pass. A move the source no longer hears
of (cancelled), or one that has activated, stops its job at the next file
read: the replica may be running on the volume again.

We chose the source's own report over a streamed manifest. Streaming the
entries as they're hashed would let the target watch the stream grow, but it
buys little and costs the part that matters. The target validates a whole
manifest before it writes anything (its digest, every path, every link), so
it couldn't import sooner without importing from a manifest it hasn't
checked. The stream would need its own framing, a digest in a trailer, and a
replay for a target that asks twice. And the leader would still need a new
report to tell hashing from copying. With the source reporting, the manifest
and its checks are byte for byte what they were.

An import that fails starts again from zero (the target clears its
staging), and so does a hashing that failed or whose source's Bun
restarted. Each report therefore carries `started_at_unix_ms`, when its
attempt started by the reporting node's clock (#3175;
`serving::attempt_started_now`, which never hands out the same value twice
in one process). The starts are only ever compared for equality, never
ordered: a node whose wall clock went back across a restart (an NTP step, a
boot before the clock was set) starts its new attempt "earlier" than the
dead one. Instead the leader takes the order the reports arrive in. When a
node's `Importing` or `Hashing` names another start than the one the leader
holds from that node, it replaces it (`take_reports`, in `POST
/v1/moves/report`); a node posts its reports in order, so the latest to
arrive is its current attempt. The watch follows an attempt with another
start from its own count: a new mark, and growth if it has done anything,
not a count that went back. Before,
the leader kept the furthest count of any attempt, so a retry late in a
large volume grew nothing until it passed the old count, and the stall
deadline cancelled it while it copied at full speed. A hashing that starts
again after the copy has begun means the copy starts over too (the source
has no manifests to serve chunks from until it has hashed again), so the
watch drops the copy and follows the hashing again.

The record's note (below) numbers the attempts: `Transfer::attempt`, from
1, goes up when the note's stage starts again (`Transfer::restarted_by`),
and the council takes only the next number. A note of a new copy attempt
clears `imported_bytes` and `imported_entries`, which belong to the last
attempt, and `Progress` carries its attempt's start, so the council refuses
one for an attempt the note doesn't name; the leader sends none before the
record notes the copy. A copy's note also names the hashing it was built on
(`hashing_started_at_unix_ms`, inherited from the hashing's note when the
leader didn't see it), and a hashing seen after a copy is a new attempt
only when its start differs. Without that a new leader, whose watch is
empty, could hear the source's finished hash before the target's report,
and number the same copy as a new attempt. Each attempt that keeps to the
floor renews the record's clock, so a node that fails the same way every
time would otherwise hold the replica stopped for ever: past
`MAX_TRANSFER_ATTEMPTS` (five) the leader cancels the move, naming the
attempt it's on.

Known limits. The record's commit rule still
measures from the record's last change, which is now the end of the
hashing (or the last stretch a leader measured, when no leader saw it end),
not the first byte. A target that writes its first byte `d` minutes after
that starts `d` minutes of the floor behind, and a copy at `r` times the
floor is first committed `d × r / (r − 1)` minutes after it. Past thirty,
the cap cancels the move: with the ten minutes a stall allows before the
first byte, that is a copy under about one and a half times the floor.
(`relish move status` doesn't wait for that commit to show the copy: the
note below has it.)

What people read is a separate note (#3178). The leader's decisions read
its own watch, and the record's `imported_bytes` moves only on proof of
pace, so neither said anything while a source hashed: `relish move status`
read "waiting for activation" for hours. Now the leader writes
`MoveChange::Counted` with a `Transfer`: the stage (`hashing`, `hashed`,
`copying`), the bytes and entries, and when its watch last saw them grow.
It writes one at once for a stage the record hasn't noted, then whenever
the counts have grown and their growth is `TRANSFER_NOTE_MS` (half a
minute) newer than the note, and after every decision, so a note never
holds one up. The council takes a note only while the move is
`source-fenced` at its epoch, and only one that follows the record's
(`Transfer::followed_by`: a later stage, or the same stage further on), so
what people read never goes back. A note doesn't move `changed_at`: only
`Progress` and `Alive`, which carry proof of pace, may, or a note would
keep a stalled move alive past the cap. The record over a leader's answer
from its watch: it costs a Raft entry per moving replica every half minute,
and in return a new leader doesn't start the story again. `GET /v1/moves` is
a leader read (#3367): any other node forwards it, and answers 503 when no
leader can. A node outside the council has no records of its own, and an empty
list would tell a restore that the app had never moved.

Each node checks, before the source stops anything, that it can carry the
move (`MoveGuard::vet`, before `admit` in every pass): a source serves only
volumes with a provisioning record, and on a cluster without node
certificates only with its own opt-in; a target refuses a sized volume it
can't enforce (no root, so neither a loop image nor a Btrfs quota). A
node that can't says so (`MoveReport::Refused`); a refusing source never
fences, a refusing target never reports `Prepared`, and the leader cancels
the move in `Requested` or `Prepared`, so the replica never stops for a move
that can't finish. Before it starts, the target
checks it has the volumes' size free, plus a tenth. A cancelled move's
staging and receipts are removed by the target, which hears of a cancelled
move that carried volumes for as long as the council keeps it. The import
runs on a blocking thread, which can't be aborted, so a cancel sets the
import's stop flag (checked after every file and before every chunk) and
clears the staging only once the import has stopped.

The volume layer refuses to make a volume empty while a moved copy is
staged beside it only while a move this node's latest poll lists still owes
the switch (`moves::serving::switch_owed`). Staging no move owes any more
(its cancelled record left the council's window of 50, the replica was
placed elsewhere after release, or the app was deleted and made again) is
set aside as `<volume>.move-orphan-<id>` with a plain-directory record (it
may be incomplete: an import can stop part-way), so
it never blocks a deploy, `relish volumes` lists it (as orphaned, with a
reason that names the move, read back from the path), and `relish volumes
delete` removes it. Nothing is deleted on its own: it may be the only copy
left of a move that went wrong. A source's tombstone carries the volume's
record too, so it is listed and deletable the same way.

Which moves a source serves is the leader's view from its last placement
poll (`moves::serving`), not its own copy of the council's state; the
manifests it builds are kept with the move, as the one job that hashes them
is, so a target asking again doesn't make it hash the volume again.

Who may pull a volume: over TLS, only the move's target, by its node
certificate (checked against the node's own replica of the security state,
or on a node with no Raft seat the leader's view it fetched), and only while the move is `SourceFenced` or `StateReady`. A
cluster without TLS can't check a peer's identity, so there a volume move
is refused at admission (`InsecureVolumeTransfer`): the leader stamps each
request with the `VolumeTransport` it sees (node certificates, the
development opt-in, or neither), and the council refuses a volume app's
request stamped with neither, so it never starts and nothing is stranded.
The source checks again before it serves: without a peer certificate it
serves a volume only if its own node config opts in. The opt-in is
`[security] allow_insecure_volume_transfer` (default `false`), for
development and tests: with it, any holder of the system token (and on a
cluster with no credentials, anything that can reach the API) can read a
volume while a move carries it.

A move never carries setuid or setgid bits: the target clears them, so a
peer can't plant a privileged binary in this node's volume. Sockets and
FIFOs aren't carried (the app makes them again when it starts); device
files refuse the move. Extended attributes, ACLs and modification times
aren't carried yet either.

1. **The source's cut.** Once the source has fenced and stopped the replica,
   its copy is frozen. `GET /v1/moves/{id}/volumes` (node-to-node, only to
   the move's target, only while the move is `SourceFenced` or `StateReady`)
   answers a `VolumeManifest` per volume: every directory, file and symlink
   with its mode, owner, size and SHA-256, hard links named by their first
   path, bound to the move, its epoch and a digest over everything.
   `GET /v1/moves/{id}/volumes/chunk` serves a file's bytes, opening each
   path component relative to the last and never following a symlink.
2. **The target's import.** In the background, the target validates each
   manifest before writing anything (absolute paths, `..`, paths through a
   symlink, symlinks that point outside the volume and hard links to
   anything but an earlier file are all refused), imports into
   `<volume>.move-staged-<id>` beside the live path, checks every file's
   digest (never size and mtime alone), leaves all-zero blocks as holes,
   applies modes and (as root) owners, syncs every file and directory, and
   only then writes a durable receipt, `<volume>.move-receipt-<id>.json`.
   Without a receipt the staging is nothing; with one the target reports
   `Imported`.
3. **Activation.** Before the target's reconciler deploys the replica, it
   switches each volume in (and records it as a plain-directory volume, so
   the deploy takes it as provisioned). The target hears of a move that
   carried volumes for as long as the replica is placed on it after
   activation, whatever became of the move, so a move released or held for
   recovery before the target's next poll still switches the copy in; and
   the volume layer refuses to make a new, empty volume while a moved copy
   is staged beside it. It switches: an earlier copy at the live path (and its
   `.volume.json` record) moves aside to `<volume>.move-displaced-<id>`, and
   the staging takes the live name. Every step is a rename, and the switch
   runs again after a crash at any point. A replica whose copy can't be
   switched in is left out of the assignment: it never starts on an empty
   volume. Nor does it once no poll lists the move any more (#3320): the
   first pass past activation that finds the volume not live writes
   `<volume>.move-owed.json` beside it (the move and its epoch), the switch
   deletes it, and until then the volume layer refuses to make that volume
   (`VolumeError::MovedCopyMissing`). A failover's activation writes and
   clears the same record. An operator accepts an empty start by stopping
   the app and removing the volume on that node with `relish volumes
   delete`, which deletes the record. No record is written for a replica
   the node has an outgoing order for past activation, and the source's
   tombstone settles one. The switch refuses a receipt whose move or epoch
   isn't the record's. A staged copy with a complete receipt waits for its
   switch whether or not a poll lists the move (it's set aside only by
   `relish volumes delete`); staging without one is still set aside.
   `relish volumes` lists an owed volume (`owed a moved copy`) and `relish
   wtf` reports it (`volume-owed-copy`).
4. **The source's tombstone.** Once the move has activated (or ended, which
   the leader keeps telling the source about for a while), the source renames
   its copy, record and all, to `<volume>.move-tombstone-<id>-e<epoch>`.
   Nothing mounts it again. It shows in `relish volumes` as a volume no app
   declares, so `relish volumes delete` can remove it sooner; otherwise the
   source removes it itself a day after the move **completed**
   (`moves::tombstones::RETENTION_MS`), through the same removal. A move
   that never completed keeps its tombstone until an operator removes it:
   one released because its target was lost after activation leaves the
   tombstone as perhaps the last good copy, and one waiting for recovery
   (which the source hears of for as long as it waits) needs it. The day is
   counted in the source's own ledger (`move-tombstones.json` in its state
   directory, written when it renames the copy), in monotonic time since it
   saw the move complete, saved at least every five minutes: not from the
   council's record, which keeps only the last 50 finished moves, and not
   from the wall clock, which an appliance may move forwards by years at
   its first time sync. A crash between the rename and the ledger's save
   leaves a tombstone the ledger never heard of: it is never removed on its
   own, and `relish volumes` lists it for an operator. `relish wtf` warns
   about a tombstone whose move the council's list has as released or
   waiting for recovery (`move-tombstone-kept`, #3189); it reads the list,
   not the node's ledger, so a tombstone whose record has left the list, or
   one the ledger never heard of, gets no warning. The removal is refused, and tried again on
   the next pass, while an instance of the app runs on the node, as
   `relish volumes delete` is.
5. **Claims.** While a move holds its replica, `relish volumes delete` and
   `relish wtf` treat both copies as claimed (`VolumeClaim::Moving`).

Crash tests stop the import after every directory, file sync, link,
directory sync, receipt write and receipt rename, and check that exactly one
copy is authoritative: before the receipt the source's; from it on the
target's, which the switch completes.

Not yet: xattrs and ACLs, pulling the image while the move is prepared
([#3142](https://github.com/reliaburger/reliaburger/issues/3142)), and a resumable transfer (an interrupted import starts again).

## Activation is a one-way door

`ActivationAuthorised` commits before the target can start anything. After it,
nothing puts the source's older state back: a cancel is refused, a start that
reported an error still counts as possibly running (the runtime can resume a
process before it answers), and a target that never says it tried to start
holds the move as `RecoveryRequired` after `START_DEADLINE_MS`, never rolls it
back. Before activation the leader cancels whenever the move can't go on
(table above); the source keeps (or gets back) the replica, which is always
safe there. The state machine also refuses activation onto a target that's
retired or cordoned, so a placement never lands on a node that can't take it.

## What the council refuses

Admission runs in the state machine, against desired state, so every node
decides the same way. A move is refused, by name, when the app doesn't exist;
the ordinal isn't placed on the named source; source and target are one node;
the target is retired or cordoned (for any reason, #2106); the app is a daemon set; it reads a host path (its data
stays on its node, as for a drain); it has a managed volume (until step 2); it
has a rollout in flight; the replica is moving already or its last move needs
recovery; the app already has `max(1, max_unavailable)` replicas moving; or
`MAX_LIVE_MOVES` moves are in flight across the cluster.

Before the request reaches the council, the API on the leader asks the
leader's scheduler whether the target can take one more replica
([#3099](https://github.com/reliaburger/reliaburger/issues/3099)). Only the
scheduler sees every node's labels, capabilities and reported capacity (the
API's gossip view has none of these), so the check can't live in the state
machine. `orchestrate::move_fit` reserves every committed placement on the
scheduler's view of the cluster, then judges the target with
`filter::node_refusal`, the same order of constraints `filter_nodes` uses:
ready, not cordoned, the required labels, a container runtime for an image,
the capabilities the app needs, its host port free, and room for its
request. A refusal names the constraint (`node b can't take a replica of
shop/web: it has cpu=500m mem=… free, and one replica requests cpu=1000m …`).
A target the scheduler has no fresh report from is refused too, which also
catches a member gossip calls dead or suspect. When the scheduler can't
answer (a new leader still learning what runs where) the request fails with
503 and asks to retry: refusing is safer than guessing. The check is a
snapshot, not a reservation. A target that fills up after it fails the start,
the move ends `RecoveryRequired`, `relish move resolve` releases it, and
ordinary scheduling re-places the replica from a node that reported it
couldn't start it.

Replicas already moving to the target, before activation, are reserved on
it too (they're committed to their sources until then), so two moves to one
tight node can't both pass. The check is stricter than the real pass in one
way: the pass may place a replica in room only job work holds, since job
work yields to an app (#1967), and `move_fit` counts that room as taken. It
never admits what the pass would refuse. Each question costs the scheduling
loop one tick, as a forecast does; a drain that asks in bulk should ask
once for all its targets.

While a move holds a replica, a placement pass may drop it (a stop or a
scale-in), but the state machine refuses a pass that puts it on another node,
and the leader's planner keeps it where it is whatever its node's state.
Activation is refused if the replica has left its source.

## How we know it's safe

Spike S12 is a property test, `src/moves/model_tests.rs`. It runs the real
`apply`, the leader's `plan::next`, the node's `decide` and its fence over a
three-node cluster with operators requesting and cancelling moves, new specs,
leader crashes and slow elections (each new leader with fresh deadline
clocks), partitions, reports delayed, duplicated, reordered and lost,
assignments delayed and lost but in order per node, Buns crashing (before
and after the fence write) while their containers keep running, stops that
take several ticks while the runtime lists the replica as `stopping`, starts
that fail, nodes that die with their containers and come back later or never
(ordinary scheduling re-places a replica no move holds), and the clock
jumping past every deadline, gossip calling live nodes Suspect on and off
(the leader judges a node down with the real `Watch`), nodes that fill up so
a start there fails (a move to a full node is refused, as the fit check
refuses it, and an operator resolves the move a node that filled up later
leaves held), and leaders that change faster than the deadlines. After
every event it checks that at most one
node runs the replica, that no node starts it at an epoch someone else has
owned since (no stale replay), and that activation commits only once the
source's fence is on disk and the replica has stopped. Then the faults stop,
every move must end, and the replica must end running on exactly one live
node, the one the council places it on.

`node::decide` is the composition a real node carries out: fence, strip what
the fence or the placement no longer allows, start what's granted, and report
from the runtime's inventory as it stands. The real node splits that across
`MoveGuard::admit` and `MoveGuard::reports` around its ordinary reconciler,
and shares `fences_due`, `may_run`, `may_still_run` and `reports` with it.
`may_still_run` is the rule a source reports `Fenced` by: any instance of the
replica counts as running unless the runtime says it has stopped (a stopping
instance counts, so does a failed one whose exit isn't confirmed, and so does
one whose id names no ordinal).

### What "at most one" assumes

The leader treats a node as down only once gossip has called it Dead (or it
has left) and that has held for `DOWN_AFTER` (30 s) in the leader's own view:
a Suspect node is up, and a blip or a new leader's unsettled view doesn't
cancel or release anything. After activation, a release puts the replica
back to ordinary scheduling at the epoch it has, and the old target never
gave it up, so no fence stops it. "At most one node runs the replica" is
therefore proven under the same assumption ordinary failover makes: a node
gossip declares dead isn't still running. For a volume app the question
doesn't arise yet: the scheduler keeps it on the node that holds its data
while that node is out of the cluster, released move or not
(`a_volume_app_whose_move_was_released_still_waits_for_its_home`). A
node-side lease ("stop what you run when you've lost the leader for longer
than T") would close the gap; it's not built.

The model makes one more assumption of the same kind
([#3099](https://github.com/reliaburger/reliaburger/issues/3099)). When the
leader re-places a replica from a live node that reported it couldn't start
it, that node never gave the replica up, so no fence stops it starting from
the assignment it last polled if room frees up first. The model assumes the
node hears of the new placement first; a real node may start it and run it
beside the new copy until its next poll, as with any app the scheduler
re-places. Epochs can't close this: like R2-1, it needs the node to give the
replica up, or a lease.

## The report endpoint

`POST /v1/moves/report` takes a node's reports only about a move that holds a
replica, and only from the node the report's kind belongs to: `Fenced` from
the source, the rest from the target. Anything else is refused, not stored.
A report that doesn't fit is dropped on its own; the batch's other reports
count. The leader keeps at most `MAX_REPORTS` and drops those about moves
that have ended, every round. Over TLS a report must name the node whose certificate
sent it. A cluster with no credentials at all can't tell who sent a report,
so it has no move safety against a hostile peer that can reach its API.

## The fence across councils

The fence records which council its epochs belong to
(`moves::council_generation`), which the leader serves with every
assignment: the root CA, the recovery epoch and recovery id, and
`Moves::council_id`, a random id the council takes from its first admitted
move request. A cluster with no CA has nothing else that tells it from
another, so without the id a data directory reused across two credential-free
clusters would keep the first one's fence
([#3099](https://github.com/reliaburger/reliaburger/issues/3099)). A council
recovered with `council recover --force`, or a data directory from another
cluster, has another generation, and the node drops the fence's entries with
a loud log line instead of stripping a replica for good on epochs the new
council never handed out.

Binding is one-way. The fence remembers the last `LEFT_KEPT` (16) councils it
left, and an assignment that names one of them came from older state (a
deposed leader's lagging answer): the node doesn't act on that poll, and its
fence keeps its entries, rather than emptying itself twice. A recovery always
draws a new recovery id, so a new council never names one the fence has
left. An old one can come back, though: two survivors recovered at one epoch
(#694), with the node polling the loser first. So a lagging answer is given
`STALE_REBIND_AFTER` (60 s) to clear. After hearing one such council, and
nothing else, for that long, the node follows it, with `MoveFence::rebind`,
which drops the fence's entries as any change of council does. The 60 s is
time spent hearing answers
([#3448](https://github.com/reliaburger/reliaburger/issues/3448)): each one
adds the gap since the one before, at most two poll intervals (4 s). A node
that stalls for a minute and then polls in a burst has heard one moment of
the leader, and that adds up to seconds. The gaps are measured on the boot
clock, as the writer lease is, so a suspended machine is a stall like any
other. Another council's answer starts the count again. Following is only
for a generation no order settles: another root, or an equal epoch with
another recovery id. A generation `fence::provably_older` than the bound one
(the same root and a lower recovery epoch, or the same root, epoch and
recovery id but no council id where the bound one has it) stays stale for
good, however many arrive. It's an earlier state of the same council, which
only a leader whose state machine lags can serve, and following it could put
a replica back on a source at an epoch the fence gave up while the target
runs it. The price: a data directory reused in a new credential-free cluster
whose epoch is lower stays stuck until an operator moves `move-fence.json`
aside, which `relish wtf` says. Until then
the node reports `FenceProblem::StaleCouncil` in its diagnostics, and an
unreadable fence reports `Unreadable`; `relish wtf` turns either into
`move-fence-blocked`. Ordering the generations instead (a lower recovery
epoch is stale, an equal one follows the recovery fence's winner) doesn't
help: at an equal epoch the recovery fence fences both sides as a split, so
there's no winner to follow, and a credential-free cluster's first move
changes the generation without changing the epoch.

A council restored from a backup taken before a move puts the replica back
on its source at the old epoch. The source runs it again while the old
target, no longer placed, retires its copy: for about one poll interval
plus that stop, two copies run. That's inherent in a restore, as for any
app.

`Moves::epochs` itself is never pruned: it stays monotonic, which the fences
rely on, and grows by one entry per replica ever moved, including replicas
of apps since deleted.

## Drains that move volumes (step 4)

`relish drain NODE --move-volumes` (`DrainRecord::move_volumes`) makes
`drain::classify` sort a volume app into `AppDrain::ColdMoves` instead of
`Blocked(ManagedVolume)`; a host path still blocks. The drain's planner
grants such a replica no drain step: it stays placed on the node, and the
leader's scheduler requests a cold move for it each pass
(`drain::cold_move_requests`), one per app at a time, to a node that
gossip calls alive, isn't draining or retired and holds no replica of the
app, and that #3099's fit check admits (`orchestrate::reserved_move_fit`,
the `node_refusal` an operator's move gets: readiness, cordons, labels and
room, against one cache that reserves every committed placement, every
move moving in, and each move this pass requests); the one with the fewest
placements, and one that refused this replica's move during the drain (a
cancelled move to it) only when it's the only one left. With none that
fits, the replica waits with every candidate's refusal ("no node can take
it: node n2 can't take a replica of ..."), so a drain never requests a move
that would end `recovery-required` for want of room. The move's `cause` is `Drain {
node }` (an operator's is `Operator`), and `requested_by` says `drain NODE`
for people. The leader asks the council's own admission first and logs why
a replica waits only when the reason changes. `DrainStatus::moving_cold` lists each such replica with its move id,
phase, target and when the phase began, until the move completes, including
after activation. The drain knows a move off its node by the move's source,
never by comparing the leader's clock with the drain's: every activated,
uncompleted move from the node holds the drain, whoever asked for it. One
waiting for recovery keeps it from finishing (the council never forgets
such a move); a released one doesn't, as the source's copy is set aside,
but `DrainStatus::released` names it, with its tombstones, while it is
still the replica's latest move: wiping the node would lose what may be
the replica's last good copy. The council keeps such a record past its
bound of 50 finished moves until a later move of the replica supersedes it
(#3169 review H1), so a drain that finishes many moves still names it. The leader asks the council's own admission
(`moves::admission`, `Moves::admissible`) before it writes a drain's move,
so a request it would refuse costs no Raft entry.
The node a replica's last move was cancelled to sits out one request,
unless it's the only one that can take it. A move of a replica that already
holds a drain's or a rollout's step is refused (`Relocating`). A forced drain stops a replica in place and cancels its move
in the same entry, unless the move has activated, which is never
interrupted.

## Moves in the timeline (#659)

A move leaves `move` events in the leader's events ring, for `relish
timeline`. Nothing is stored for them: `cluster::move_events::MoveObserver`
sits in the leader's scheduling loop, beside the drain's observer, and
compares `DesiredState::moves` with what it saw a tick before. It records
`requested` (who asked: a name, or the drain of a node), `activated`, and
the ending: `completed`, `cancelled`, `recovery_required` or `released`,
the last three as warnings. The phases in between leave no event. Each
event carries the move's id, its replica, source, target, phase (spelt as
`relish move status` spells it), who requested it, and `workloads`, so an
app's own timeline finds it.

A move only goes forwards, so the observer catches up from the record: a
move first seen already completed is recorded as requested, activated and
completed, in that order. A new leader's first look records nothing. The
council keeps the last 50 moves that completed, were cancelled or were
released, and never forgets one that waits for recovery; one that ended and
was forgotten between two ticks leaves no ending, and the observer drops a
record that has gone without a word. Whether a move is a drain's is read
from its `cause`, never from the text of `requested_by`.

Two decisions are placement rules. `placement.move_target` is the target
the leader chose for a drain's move, recorded once the council has taken
the request, with how many nodes could have taken the replica and the
runner-up, and the node that sat the request out, if one did.
`placement.move_no_target` is a replica a drain should move that no node
can take, with the leader's reason (`ColdMoveWait::reason`), recorded once
per wait. Both come from `drain::cold_move_plan`: `ColdMovePlan::choices`
has one `TargetChoice` per request, and a `ColdMoveWait` whose `target` is
`None` is a replica with no node to go to. A replica that has a node and
waits because the council would refuse its move (`target` is a node)
records no decision: `move_no_target` would be the wrong name for it, and
`relish drain status` says why it has no move yet. Each `moving_cold` entry
without a move carries `waiting`: the council's own refusal for a move of
that replica, or `drain::COLD_MOVE_FINDING_A_NODE` and the labels the app
requires. The status is worked out from council state, which doesn't have the
nodes' labels, so it can't say that none of them matches. `relish drain status`,
`relish wtf` and the timeline print it through
`ColdMoveWorkload::no_move_yet`.

The drain's own events count the replicas to move cold at its start, name
each one still listed with its phase when it times out or ends (and who
asked for it, when it wasn't the drain), and record `stalled`, a warning,
when a move the drain waits on is `recovery-required`. A released move
doesn't hold the drain, so it never stalls it; `drained` and `ended` are
warnings when `DrainStatus::released` has an entry, and repeat the sentence
`relish drain status` prints for it (`ReleasedMove::warning`). It says
where the copy was set aside, from the move's record, and that `relish
volumes` lists it if it's still there: the status hasn't looked on the
node. The last look
at a drain whose record has gone rebuilds the record with the status's own
`move_volumes` and asks `drain::status` again, so it lists the released
moves as they stand then. `relish wtf` reads the same status:
`drain-move-unfinished` for a move that needs recovery,
`drain-move-released` for each entry of `released`, with that same
sentence, and `drain-move-stuck` for a move whose record has had no change
(of phase, or of committed progress) for longer than
`plan::phase_deadline_ms`.

## Open seams

- **The rollout budget** ([#1776](https://github.com/reliaburger/reliaburger/issues/1776)):
  a move is refused while the app has a rollout in flight
  (`AppRollouts::active`), and the leader cancels a move whose app gets a
  new spec before activation. Every move holds a step of its own in the
  app's ledger (#3124's `rollouts.relocating`, `StepHolder::Move { id }`,
  one unavailable) from its request until it completes, is cancelled or is
  released, and the admission counts the app's other steps (a drain's)
  against `max_unavailable`, so a move and a drain never spend the same
  unit.
  A rollout that starts after activation isn't refused: the target's
  replica may still be starting while the rollout spends `max_unavailable`.
  That shared spending is #656's to settle.
