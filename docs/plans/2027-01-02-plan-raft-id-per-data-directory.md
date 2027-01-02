# Plan: a Raft id for each data directory, and noticing members that disagree

Approved by reviewr on 2 January 2027, except step 3, which waits for the maintainer's answer. For 1.0.0. Code for review by 18 January, format change with the bump on 24 January.

## The problem

A node's Raft id is a hash of its name. A council member that comes back with an empty data directory therefore fills its old seat at once, but it has forgotten what it voted for and what it accepted. With three members that's enough to lose a change that the council had accepted, and in a release build the members then disagree about the cluster's state for good, without any error.

It's been reproduced (`a_voter_that_returns_with_an_empty_data_directory_cannot_lose_an_accepted_change` on `1-0/wiped-voter-probe`). There are several ways into it:

- a machine is reinstalled under its old name;
- the data disk is replaced while the identity in `/etc/reliaburger/identity` survives, so there's no join at all;
- `relish council re-enrol --force` runs on a node that is still a voter.

So a check at the join can't be the whole answer.

## Decision in short

1. **The Raft id belongs to the data directory.** A new log store draws a random id. An empty disk is then a new member, and the old seat never gets another vote.
2. **Every Raft request names the member it's meant for.** A node with another id refuses it. Without this, point 1 changes nothing (see below).
3. **A member that holds a different entry than the leader at a committed index stops itself.** It's the second line, for an old disk image put back and for faults we don't know.
4. **Each member reports a running hash of its log history.** It finds members that already disagree. Nothing stops by itself.

## 1. The id

- It's a random non-zero `u64`, stored in the META table of `raft/log.redb`. It lives and dies with the vote, which is what it has to do. In a file of its own it could survive a lost vote.
- It's written and synced before anything advertises it. So the log store has to be opened before the runtime works out its own id; today it's the other way round (`src/cluster/runtime.rs`).
- A node without a seat keeps its id across restarts too. `is_fresh` is true for it on every start, so "fresh" must not mean "draw again".
- **Gossip:** the node advertises the id in `DirectoryExtension`. When it's missing (the extension is left out of a full datagram), the id is unknown and the leader doesn't seat the node yet. Nothing falls back to the hash.
- **Two nodes with one id:** the leader refuses to seat an id that the membership already has under another name.
- **Existing data:** none to convert. Before 1.0 a format change means a fresh cluster.
- **The registry keeps hash(name)** as its own node id, in its own function with its own name. It's in stored state and in certificate checks, and it has nothing to do with votes.
- **In answers for people** the id is text, not a number. `jq` and the dashboard round numbers above 2^53, and people will compare these.
- We don't call it an incarnation. That word is taken by gossip.

`relish council recover` and `re-enrol` replace `raft/`, so the node draws a new id. `previous-council.json` then has to leave out the node itself by name, or it would dial itself under its old id.

**When a seat counts as dead.** Today an id that isn't in the directory is dead. With advertised ids that would take a healthy voter's seat as soon as a new leader hasn't heard its extension for 30 seconds. And every member holds the gossip key, so a broken or compromised node could announce another id for a healthy voter. So gossip only says where to look, and the node itself has the last word:

| The node's name in gossip | Its id in gossip | The seat is |
|---|---|---|
| dead | any | dead, as today |
| alive | the seat's id | alive |
| alive | missing | unknown: never dead, never a reason for a swap |
| alive | another one | unknown, until the node itself has answered that it holds another id; then dead |

The leader asks with a small request, `Identify`, over the council's own connection, and the node answers with its id. With mTLS the certificate proves which node answered. The question has a time limit, and silence means unknown. A node that is alive in gossip and never answers keeps its seat, so `relish wtf` names it: it holds a seat and doesn't vote. The leader also asks before it adds a new id as a learner. Without certificates, the answer proves only what the process at that address says; that stops stale or wrong gossip, not an attacker, which is what clusters without certificates get everywhere else too.

**What happens when a wiped member returns:** the node confirms its new id, the old seat is dead, the new id becomes a learner, and after the dead window (30 seconds by default) and catching up, one change swaps the seats. By reading, the reconciler does the swap already; the test has to show it.

**A node with an empty store, no join seeds and a saved `council.json` that lists other members** doesn't bootstrap a cluster of its own any more. It waits for them and says so. `council.json` lives in the node's identity directory. So this covers a lost data disk when the identity is kept elsewhere, such as in `/etc/reliaburger/identity`. It doesn't cover a machine that lost both; see "Not solved".

## 2. Naming the receiver

`new_client` ignores the id it's asked to dial: it uses the address and the name. openraft credits the answer to the id it dialled. So a request to the dead seat would reach the wiped machine, and its answer would count as the dead seat's vote.

- `RaftRpcEnvelope` gains `target`, the id it's meant for.
- A node with another id answers with a new response, `NotThisMember { asked, holds }`. The sender treats the peer as unreachable and logs both ids once per pair, not once per try.
- It's checked before the recovery fence, before admission and before Raft.
- The tests use real TCP. The in-memory router delivers by id and would hide the fault.

This also closes the hole for clusters without certificates, so the advice to take a new address as well can go. I'd land it in the same change as the id: alone it protects nobody, because both ids are the same until ids are drawn.

## 3. A member that notices it differs

Tried on `1-0/diverged-member-probe`. Let `c` be this member's own committed log id, from Raft's state. A log id `x` from a leader, with an index at or below `c`'s, is a conflict if `x > c`, or if the index is the same and the id isn't. It counts only when the sender's vote is at least as high as ours. Otherwise a deposed leader's leftover append would stop a healthy follower.

openraft asserts the same thing in debug builds only. In release it answers that the logs match.

**Then the member** stops voting, serving Raft, accepting writes and answering linearizable reads, and refuses after a restart too. It closes the fence in memory first and then writes the file. If it crashes in between, the evidence comes again, because Raft never saw it.

**It doesn't wipe anything.** The member may hold the only copy of an accepted change. The message says that this member and the leader hold different entries at a committed index, names both entries and both members, and never says which one is right. The next step is to copy the data directory and compare the members.

**Measured in the probe:** it stops 1.0 to 1.5 seconds after the member starts, in debug and release. About 9 µs per append. No false alarm in the council and cluster tests that were run.

**Limits:**

- **It can stop the members that are right.** If a wiped member and a healthy one lead with the change, and a third returns as leader of its own newer term, the first two stop and the council halts (tested, with the same member wiped twice under one id). With point 1 that takes a second fault, such as an old disk image put back. A halt that says what it saw is better than three members that differ in silence. Apps that already run keep running, and `relish wtf` names every member that stopped and what to do. The maintainer hears about this choice before it's built.
- **Until the evidence arrives, the member serves and can vote.** It refuses a candidate whose last entry contradicts its own log. It doesn't notice a candidate whose last entry is past `c`.
- **A snapshot that ends above `c`** replaces the member's state. That repairs it, but an accepted change can vanish with it. Nothing can be compared in that case, so the install writes an event and a log line when the member's history hash differs from the one in the snapshot (point 4).
- **A failing write** (a full disk), followed by such a snapshot, lets the member rejoin. The same event covers it.
- **The check and the append are two steps.** One lock goes around both.

**Stored:** `recovery-fence.json` gains a schema number and `diverged`, with our own three numbers for each entry (term, leader, index). The file stays strict: a reader that doesn't know a field refuses it, because that field may be the reason it mustn't start. No number reads as schema 1. We write 1 without `diverged` and 2 with it. The number has to be in 1.0.0 even if `diverged` slips, because today's reader refuses the number itself.

**On the wire:** a new refusal, `Diverged { ours, theirs }`. Today it would look like a fence from a recovery, and the leader couldn't report who disagrees. The leader's report is what lets somebody act; until then the leader tries again every 500 ms, each time on a new connection.

Not in 1.0: asking the other voters what they hold at that index, so that a majority could refuse the leader instead. It needs its own trust rules, for a case that point 1 nearly removes.

## 4. Members that already differ

Once later entries agree, neither side notices anything any more: in the reproduced case only index 10 differs, 11 and 12 are the same. Two hashes could find it.

| | History hash | State hash |
|---|---|---|
| What it covers | The log ids of every applied entry, chained | The whole desired state |
| Finds a papered-over split | Yes | Yes, while the state still differs |
| Finds an apply that isn't deterministic, or bit rot | No | Yes |
| Cost | One small hash per entry | A sorted encoding of the whole state |
| The same in every release | Yes, it's three numbers per entry | Only with an encoding we define and pin |

**Recommendation: the history hash in 1.0. The state hash only as a reserved field.**

- **History:** `h(i) = SHA-256(h(i-1), term, leader, index)`, with fixed-width numbers. It's stored beside `last_applied`, not in `DesiredState`, where it would change the desired state with every entry. Snapshots carry it; backups and exports of the desired state don't (to be checked). After `council recover` the history starts again from a fixed value made from the recovery id, so a recovered council never matches the old one. It covers every applied entry, blank and membership entries included, because every member applies them all. `h(0)`, before the first entry, is 32 zero bytes; the three numbers are 8 bytes each, little-endian. The function, the widths, the coverage and the distance between checkpoints belong to the format level, and a test pins fixed values. In Raft the same log id means the same entry, and point 1 closes the one exception we know (the same id leading the same term twice). It doesn't depend on how a release encodes an entry, so it also works in a cluster with two releases.
- **Comparing at the same index:** each member reports its hash at its last two checkpoints, every 256 entries, in the `StateReport` it already sends to the leader. The leader compares those with the same index. Without a common checkpoint the answer is "unknown", never "the same".
- **What it does:** council status and `relish wtf` name the members that differ, and the first checkpoint where that was seen. Nothing stops by itself.
- **State:** our stored JSON isn't canonical, because it holds hash maps. It would need a sorted encoding at agreed indexes, as well as the snapshot's own encoding, and that one already takes seconds on a slow CPU according to the code's comments. I haven't measured it. I'd reserve `state_digest: Option<{index, digest}>` and decide after measuring on the Wyse. 1.0 always leaves it out, and a reader treats a missing one as "not compared", never as "the same".
- **The case the history hash can't see** is the one 1.x brings: two releases apply the same entry to different results. In 1.0 the tests have to catch that. The mixed-release runs (#3411) and the recording run (#3408) export every member's stored state at the end, compare it in sorted form and fail on any difference. That needs nothing on the wire and no canonical encoding in Bun.

## Names for the format list (to laptop by 10 January)

| Where | What |
|---|---|
| `RaftRpcEnvelope` | `target: u64` |
| `RaftRpc` and its answer | `Identify`, `Identity { raft_id }` |
| `RaftRpcResponse` | `NotThisMember { asked, holds }`, `Diverged { ours, theirs }` |
| `DirectoryExtension` | `raft_id: Option<u64>` |
| `StateReport` (member to leader), and `CouncilStatus` | `log_history: Vec<{index, digest}>`, `diverged: Option<…>`, reserved `state_digest` |
| Stored beside `last_applied`, and in snapshots | `log_history` |
| `raft/log.redb` META | `raft_id` |
| `recovery-fence.json` | `schema`, `diverged` |

It needs a protocol bump and a state bump. Until 1.0.0 both must be equal in the whole cluster, so no node of an older level is ever sent the new fields.

## What has to know about ids in the same change

Otherwise a dead seat and a live node with the same name are mixed up:

- quorum and lag in `src/relish/council_view.rs`, which `relish wtf` uses;
- roles in gossip, voter lists in `node_info.rs`, `metrics.rs`, `faults.rs`;
- the quorum gates of upgrades and OS rollouts, and the plan that puts voters last;
- the quorum check of `decommission-node`.

The survey has the full list with lines.

**One member down and one wiped, out of three:** the council now stops. That's right, but new. `relish wtf` must say so, and say what to do: bring the member that is down back, or recover the council. Replacing a disk in a three-node cluster is now a job with an order: all other members up first, then the disk, then wait until the node has its seat. The manual gets that as a procedure.

## Related: a node that has lost its seat (#3498)

A node that returns with its old disk after losing its seat goes on using old tokens and revocations. That's the other half of the same question: this node has data, but no seat. It can't find out by asking its own copy of the membership: its old disk says that it has a seat, and that's the fault itself. So it doesn't have to decide at all. Fix: a node that hasn't heard from a leader through Raft for a while gets its trust data from the leader that gossip names, over the same authenticated connection that nodes without a seat use, whatever its disk says. Only newer data replaces what it has. The leader has to prove that it leads, as it does for nodes without a seat, so wrong gossip can't feed old data to the node. I'd build it after points 1 and 2, as a change of its own. It hasn't been reproduced yet; the test comes first.

## Order of work

| Step | What | When |
|---|---|---|
| 1 | This design reviewed | 6 January |
| 2 | Drawn id, `target`, the views by id; laptop's probes green and in the cluster gate | 12 January |
| 3 | The fence, its file and both reports | 15 January |
| 4 | History hash | 16 January |
| 5 | Manual, book and changelog; all in review | 18 January |
| 6 | #3498 | after step 2, in parallel |

If time runs short, step 4 is the one that waits. Its field names and the `log_history` slot in the stored state still land by 24 January, unused, because adding stored state later needs a new format level. Steps 2 and 3 are what 1.0 promises.

## Tests

- Laptop's four probes, in debug and release. The first one turns green and moves into the cluster gate.
- A request for the old id over TCP gets a refusal and no vote, with and without certificates.
- A node without a seat keeps its id across restarts. A new store has a new id. A lost `log.redb` beside a surviving snapshot has a new id.
- The disk replaced with the identity kept: the node returns as a learner and gets a seat.
- `re-enrol --force` on a sitting voter loses nothing.
- One down and one wiped: no write is accepted, and `wtf` says what to do.
- A new leader, and one healthy voter's extension held back for longer than the dead window: no swap.
- A node announces another id for a healthy voter: the voter keeps its seat.
- The council halts: running apps keep running and answering, and `wtf` names the members that stopped.
- An old disk image put back: the member stops and still refuses after a restart.
- The model of openraft's search with 20,000 random cases stays as a test.
- The history hash against fixed values, across a snapshot and a restart.
- On three VMs with mTLS: reinstall a member under its old name.

`today_a_join_under_a_sitting_voters_name_is_accepted_and_gets_a_certificate` changes its meaning: the join is still accepted, and the old seat gets no vote from it.

## Not solved

- **An old disk image or VM snapshot put back** brings back an old vote with the old id. The member can vote twice in a term it has forgotten. Point 3 notices the result in many cases but doesn't prevent it. The manual says never to restore a council member's data directory, and to enrol it again instead.
- **Two running machines with the same name.** Gossip proves only that they belong to the cluster.
- **A first machine that lost its disk and its identity.** If its saved configuration says "create a cluster", nothing on it can tell that it was ever part of one, and it starts a second cluster with the same name. #3516 is that case for Reliaburger OS, and the fix belongs in `relish machines claim`.
- **Repair.** It's by hand: compare, choose, then enrol the others again.

## Settled in the review (2 January)

- A halted council is acceptable in the rare case in point 3, under the two conditions there (reviewr; the maintainer is told before it's built).
- The history hash is enough for 1.0, with the state hash reserved and a state comparison in the test harness (reviewr, laptop).
- `relish join-token create` doesn't warn about a living node with the same name. Reinstalling under the same name becomes safe, so it would mostly be noise.

Step 2 has to be done by 12 January. If the 0.4.3 gate takes longer, that's said by 8 January.
