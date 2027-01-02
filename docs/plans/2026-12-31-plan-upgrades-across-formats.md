# Plan: upgrades that cross a format change

31 December 2026, against `main` at
[`f3419ca7c`](https://github.com/reliaburger/reliaburger/tree/f3419ca7cb84f3c3dbda4863c06eab1e57d9a2a2).
From 1.0.0, a cluster upgrades in place from one minor release to the next,
even when a wire or stored format changes
([criterion 2](../1.0.md#2-upgrades-in-place-and-shapes-you-can-rely-on),
[#2649](https://github.com/reliaburger/reliaburger/issues/2649),
[#2650](https://github.com/reliaburger/reliaburger/issues/2650)). Today it
can't. This is the design, the last changes to make before formats freeze,
and the steps for anyone who changes a format afterwards.

Nothing here is built yet. Until it is, the
[rules before 1.0.0](../releasing.md#compatibility-before-100) stand.

## What stops it today

A rolling upgrade runs two releases side by side. Today no two releases with
different formats can talk.

- **Every check is for equality.** `CURRENT` in
  [`src/compatibility.rs`](../../src/compatibility.rs) holds one `protocol`
  (66) and one `state` (82). Gossip, Raft messages, reports, joins,
  certificate renewal, registry requests, backups, snapshots and the stamp on
  the data directory each refuse any other number.
- **So the old release matters as much as the new one.** 1.0 nodes will run
  beside 1.1 nodes. If 1.0 ships checking for equality, no code in 1.1 can
  fix that. This has to be in 1.0.
- **Replicated config refuses fields it doesn't know.** An `AppSpec` in a Raft
  entry is decoded with `deny_unknown_fields`. One new optional setting, used
  while a 1.0 node is still a follower, is an entry that node can't read.
- **A new kind of Raft request** has the same problem: an old follower can't
  decode it.
- **Gossip and reports are positional** (postcard). A decoder needs the exact
  shape, so not even an optional field can be added. Gossip has one extension
  after the body; reports refuse any trailing byte.
- **Gossip's version is one byte,** cast from `protocol`. It wraps at 256.
- **Changed behaviour counts too.** Raft replicas must reach the same state
  from the same log. If 1.1 applies an old request differently, replicas
  diverge while every byte still decodes.

## The design

### One number, and a range

The pair becomes one **format level**, starting at 1 in the release candidate.
Each binary states the range it speaks: 1.0 speaks level 1, and the next
release to change a format speaks 1 and 2. A binary never needs more than two
levels, because skipping a minor means upgrading in steps.

The council stores the **active level**. Nodes accept each other if their
ranges overlap at it.

### Write at the active level, read both

1. The rolling upgrade replaces every binary. The active level stays at 1, so
   new binaries keep writing level 1, on the wire and on disk.
2. When every node reports that it speaks level 2, the leader commits one Raft
   entry that activates it.
3. From that log position on, nodes write level 2 and allow what it brings.

Until step 2, the whole cluster can go back to the old release, because
nothing the old release can't read has been written. After it, it can't. So
`relish upgrade` says which side of the line the cluster is on, and
`relish upgrade rollback` refuses after activation, with the reason.

Activation is the upgrade's last step. A node that's down blocks it until it
comes back upgraded or is decommissioned. Otherwise it would return to a
cluster it can't talk to.

### Refuse early, not halfway

The leader refuses a request that needs a higher level than the active one:
`needs format level 2, and this cluster is at 1: finish the upgrade first`.
Nothing that old followers can't read enters the log.

`deny_unknown_fields` stays on replicated types. With that gate in place, an
unknown field in the log can only be a bug, and stopping is safer than
dropping it and letting replicas differ.

### The families

| Family | Encoding | Change needed before the freeze |
|---|---|---|
| Raft entries and snapshots | JSON | The gate, and behaviour chosen by level |
| Raft vote, log positions, encrypted entries | postcard, in redb | A level in the header |
| Gossip and reports | postcard | An envelope with a wide level field; one decoder per level |
| Join, renewal, registry and receipt bodies | JSON | Accept a range |
| Node records (instances, fences, leases, ledgers, volume and standby receipts) | JSON or binary, most with their own `SCHEMA` number | Read the previous schema; write by active level |
| Council backups | JSON, sealed | Restorable by the next minor too |
| Volume archives | Own header | Readable by every later 1.x: people keep these for months |
| Cluster export | TOML, `format = 1` | Readable by every later 1.x |
| Config files, HTTP API, JSON output | TOML, JSON | Only gain fields within 1.x |

Two formats belong to our dependencies. openraft (0.9) defines the shape of an
entry and a vote, and redb (4) defines the file. An upgrade of either that
changes stored bytes is a format change like any other. The fixtures below
catch it.

### Every directory Bun owns carries the stamp

The data directory has a stamp, `state-format.json`: the highest level anything in it may have been written at. Bun
checks it before it reads node state, raises it before the first write in a new shape, and never lowers it. A binary
refuses a stamp above its own range. That is what lets the files inside stay as they are: a later release writes
nothing new before the level is raised, and once it is raised an older binary stops at the stamp. So a file in a
stamped directory needs no number of its own.

That only covers the data directory, and most of what decides something about a workload's data isn't in it. By
default the volumes, images, logs and metrics directories sit beside the data directory, not inside it
(`/var/lib/reliaburger/volumes` and so on). In the volumes directory are each volume's record, the copies a move
still owes, move receipts, restore journals, snapshot records, and a standby's cuts with their receipts. None of it
is behind the stamp today.

**The change:** Bun writes and checks the same stamp in every directory it owns: data, volumes, images, logs and
metrics. One mechanism, and the rule above then holds for all of them.

The rules:

1. **Checked before anything in the directory is read.** A stamp above this binary's range refuses the start, names
   the directory and both levels, and changes nothing.
2. **A directory with content and no stamp is accepted and stamped**, with a line in the log that names it, but
   only when the data directory doesn't already list that directory (rule 4). That is the normal case the first
   time: someone who starts a fresh 1.0 cluster leaves their 0.4 volumes where they are, and a refusal would look
   like lost data. From 1.0.0 on every directory has one.
3. **Written before anything new is written there**, and raised together with the data directory's. The data
   directory's stamp goes last. If the power goes in between, some directories say the new level and the data
   directory the old one; the next start raises the rest, and an older binary started at that moment refuses at the
   first directory it meets with the higher stamp. No order leaves a directory with new content and an old stamp.
4. **A mount that isn't there is not an empty directory.** The data directory's stamp lists the directories that
   were stamped with it. If a listed one is missing, or is there without a stamp, at a later start, this isn't a
   first start: Bun refuses, names the path, and creates nothing. Only a first start, with no list yet, creates
   directories. The list is a stored field, so it has to be in by 24 January.
5. **The stamp names the cluster, as information only.** When Bun adopts a directory whose stamp names another
   cluster, it logs it and `relish wtf` reports it. It doesn't refuse. Today a node with a fresh data directory
   adopts the volumes it finds by namespace, app and mount path, and nothing records where they came from. Whether
   adopting should ever be refused is a later decision; with the cluster in the stamp it needs no format change.

**Files that still need their own number,** because no stamp is in front of them:

- the upgrade marker, the boot pointer and `os-update.json`: Bun reads them before the data directory's check, or
  while it reverts, and two releases read and write them by construction (#3491, #3492: a floor, and a command that
  sets an unreadable one aside);
- what lives in `/etc/reliaburger` or a separate identity directory: the identity bundle (it has a number and a
  layout marker, both checked), the council's roster files (a wrapper with a number, with the Raft id change), and
  `security-bootstrap.json` (gets a number);
- the signature beside a binary: present but unreadable must refuse a rollback, which it doesn't today;
- `recovery-fence.json`: inside the data directory, but it stays strict with its own number, because a field its
  reader doesn't know may be the reason the node mustn't start. It's the one exception to "no number inside a
  stamped directory".

**What proves the rule is kept:** one saved example of every file in every stamped directory, with the fixtures
below. A changed shape without a new level fails the build. That covers the binary files with no header too (a task
array's results and output segments).

**Not in 1.0:** the same floor for `history.jsonl`; `bun retire` and `bun cleanup`, which act on kernel records
without checking any stamp; refusing to adopt another cluster's volumes.

The maintainer agreed to three points of this on 2 January 2027: every directory Bun owns is stamped; content without
a stamp is accepted and stamped; and adopting volumes that another cluster wrote stays allowed in 1.0 and is
reported.

### Fixtures from every release

At each release, the gate saves one real example of every family under
`tests/compat/level-N/`, from a cluster that uses every feature. CI then
checks that:

- today's code reads each saved example and gets the same meaning;
- today's code, told to write level N, still produces something level N's
  decoder reads;
- a type that's stored or sent is in the list of families. A new one that
  isn't fails the build.

## The last changes before the freeze

After 1.0.0 these cost a migration, or can't be made at all. Now they're cheap.

1. Replace the pair with a level, and give gossip and reports an envelope.
2. **A key per namespace by default** (promise 13). Today a namespace has to
   set `secret_key = true`. Until it does, a value sealed for one namespace
   decrypts in any other.
3. The new meaning and minimum of `max_loss`
   ([#3385](https://github.com/reliaburger/reliaburger/issues/3385)).
4. Read through every `RaftRequest` (about 114 kinds), every stored record and
   every API route. Remove what's unused, and rename what we'd regret.
5. Give every stored record a schema number, and check the ones without.
6. Decide what each JSON shape promises, and add the snapshots that are
   missing (#2650).

The level goes to 1 in the release candidate, and formats don't change
between it and 1.0.0. If a fix has to change one, the candidate period starts
again.

## How we prove it

- **A made-up level 2.** A test-only build adds a field to an app, a new Raft
  request, a gossip and a report field, a changed record and a changed rule.
  A cluster goes from the candidate to it under traffic.
- **On the way:** kill the leader; cut power to a node halfway through its
  swap; roll the whole cluster back before activation; try to after it; leave
  a node off during the upgrade, then bring it back.
- **It passes if** no app restarts, no accepted change is lost, every council
  node ends with the same state, and every refusal says what to do.
- **Planted bugs** (the [torture report](2026-12-31-plan-torture-report.md)):
  drop a field in the migration; activate with one old node left; write level
  2 before activation.
- **For real:** clusters on the release candidate move to 1.0.0 in place.
  After 1.0.0 the gate walks from the last published release, every time.
- **The appliance** follows the same rules: `relish os upgrade` refuses an
  image with other formats today.

## How to change a format after 1.0.0

For whoever makes the change, person or agent. This section moves to
`docs/changing-formats.md` in the PR that builds the mechanism.

**Is it a format change?** Yes, if any of these is true:

- you touched a type that's sent between nodes, stored on disk or put in the
  Raft log, including any type inside it;
- you changed what the state machine does with a request that already exists;
- you upgraded a dependency that owns stored bytes;
- a fixture test failed. **Don't regenerate the fixture to make it pass.**

**If it is:**

1. Check whether the next release already raises the level. There's one new
   level for each release at most, and changes share it.
2. Write the failing tests first: the last level's fixture still reads, and
   the new form isn't written before activation.
3. Add the new form beside the old one. In a positional type, copy the struct
   under the new level and convert between the two. Never edit the old one.
4. Choose by the active level when you write. Accept both when you read.
5. If the state machine behaves differently, choose by the active level there
   too, never by the binary's version.
6. Gate the feature at the leader, with the refusal above.
7. Add the change to the upgrade rehearsal and to the release's upgrade notes.
8. When the level before last is no longer supported, delete its code in a PR
   of its own.

**API, JSON output and config files:** add fields, and never remove, rename or
repurpose one. A new config field needs a default that keeps today's
behaviour. It's replicated too, so the steps above apply to it.

**Ask the maintainer first** if a change can't be done this way.

## Order of work

| | Piece | Needs |
|---|---|---|
| U1 | The list of families, a test that a new type joins it, and the read-through | |
| U2 | The level, ranges and active level, replacing the equality checks | U1 |
| U3 | Envelopes for gossip and reports | U2 |
| U4 | Activation, the leader's gate, and rollback up to it | U2 |
| U5 | Schema numbers and previous-schema reads for node records | U1 |
| U6 | Fixtures and the CI checks | U1 |
| U7 | A key per namespace by default | |
| U8 | API and JSON contract checks (#2650) | U1 |
| U9 | The rehearsal with a made-up level 2 | U2 to U6 |
| U10 | `docs/changing-formats.md`, the manual's upgrade chapter, book chapter 14 | U4 |

U1 can start now. It only reads, and the rest depends on it. The issues are
filed once this plan is merged. #2649 covers U2 to U6 and U9, so it becomes
their parent.

## Questions for the maintainer

1. **Does the upgrade activate the new level by itself?** Recommended: yes,
   once every node has been healthy for ten minutes, with `--hold` for those
   who want to keep the way back open longer.
2. **How long do volume archives stay readable?** Recommended: for all of 1.x.
3. **Do we keep the pair instead of one number?** Recommended: one. Nobody has
   needed to raise one without thinking about the other.

## What's out

- Skipping a minor release in one step.
- Going back after activation. A restore from a backup is the way back.
- Moving a 0.4.x cluster to 1.0.0 in place. `relish cluster export` and
  `import` carry the configuration, and archives carry the volumes.
