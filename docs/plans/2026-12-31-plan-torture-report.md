# Plan: the torture report

31 December 2026. 1.0.0 makes [thirteen promises](../1.0.md#1-thirteen-promises-hold).
We try to break each one, show that our tests would notice if it broke, and
publish what happened. The report comes out with the release candidate, and
again with 1.0.0.

It isn't proof that Reliaburger is correct. It says what we tried, for how
long, on what, and what we didn't try.

## What each test does

| Promises | What we do to the cluster | What must hold | A bug we plant |
|---|---|---|---|
| 1, 2 | Kill leaders, split the network cleanly and unevenly, cut power, during constant changes | Every acknowledged change is there afterwards; the smaller side accepted none | Answer before the entry is committed |
| 3 | Thousands of power cuts; full and slow disks | Every flushed write is there, in order | Skip one flush |
| 4 | Cut off, freeze and power off the app's node while it writes | Writers never overlap; the loss fits in `max_loss` | Ignore an expired lease |
| 5, 11 | Ship versions that crash, hang or fail their check, under steady traffic | The old version answers every request; no success is reported early | Report success one step early |
| 6, 12 | Upgrade across a format change with crashes and a rollback partway | No app restarts and nothing is lost | Drop a field in the migration |
| 7 | Time every recovery in the runs above | Publish the median, the slowest and the count | Don't retry one lost message |
| 8 | Kill workers and leaders just as jobs finish | The job's own ledger shows one run, or the job waits for a person | Retry an unknown outcome |
| 9 | Call every API route with no token, an expired one, one for another namespace and an agent's | Every call is refused, and nothing changed | Leave out one check |
| 10 | Destroy every node, then restore onto new machines | Data matches by checksum up to the backup | Leave one item out of the backup |
| 13 | Decrypt one namespace's values from another | Always refused | Use the cluster's key for a namespace |

Every fault runs alone first, then together with others. Clock jumps, lost and
delayed packets and full disks apply to all of them.

## What we already have

- **The V02 soak** ([`qualify-sustained.sh`](../../scripts/release/qualify-sustained.sh)):
  three nodes, writers with ledgers, process kills, power-offs, lost quorum,
  delays, full and slow disks.
- **Power cuts** ([`qualify-power-cut-endurance.sh`](../../scripts/release/qualify-power-cut-endurance.sh),
  [plan](2026-11-18-plan-power-cut-endurance.md)): the one-node run is built;
  three and five nodes aren't.
- **Failover** ([`qualify-failover-recovery.sh`](../../scripts/release/qualify-failover-recovery.sh)):
  twelve scenarios, including a node that's cut off but still running.
- **Clean restore** ([`qualify-clean-restore.sh`](../../scripts/release/qualify-clean-restore.sh)).
- **Models** of moves and leases, checked against random crashes, partitions
  and delayed messages, in `src/moves/model_tests.rs` and its neighbour.
- **Hollow nodes** ([`qualify-hollow-nodes.sh`](../../scripts/release/qualify-hollow-nodes.sh))
  for size.

The new parts are the planted bugs, an independent checker, failed requests
counted during deploys, the access tests, upgrades across a format change,
and one report.

## Testing the tests

A clean run may only mean the tests are blind. So:

- **Planted bugs.** Each is a small patch in `scripts/torture/planted/`, never
  in a release or behind a flag in one. CI checks that every patch still
  applies. The run builds a version with the bug and must fail for the right
  reason. The report lists every one, caught or missed, with the reason for
  each miss. There's no pass mark, because a percentage would depend on which
  bugs we chose.
- **Old bugs.** Put real bugs back, starting with
  [#1024](https://github.com/reliaburger/reliaburger/issues/1024) (a power cut
  broke the Raft store),
  [#3081](https://github.com/reliaburger/reliaburger/issues/3081) (a rollout
  trusted a stale report) and
  [#3341](https://github.com/reliaburger/reliaburger/issues/3341) (a second
  failover onto one node never started).
- **An independent checker.** The harness records what it asked for, what it
  was told and what it saw. A separate program judges that history. It's
  written from the promises alone, in a session that hasn't read
  Reliaburger's code. The maintainer reads the promises and the checker's
  rules.

## The report

1. What it covers and what it doesn't, in the first paragraph.
2. The promises, in plain words.
3. The versions, machines and settings.
4. Each fault: how many times, for how long.
5. Results for each promise, with the bound the count supports. For example,
   no failure in 3,400 power cuts means fewer than about 1 in 1,000, at 95%
   confidence.
6. Planted and old bugs, caught and missed.
7. **Every bug found,** with its fix and its test, including the embarrassing
   ones.
8. What we didn't test.
9. One command that repeats a short version on a laptop.
10. Who ran it. We did, mostly with coding agents. Nobody outside has
    repeated it, until somebody does.

The records go in `docs/qualification/`, and the website links the report.

## Where and when it runs

The Mac Studio runs release gates, power cuts and the nightly torture run, and
can't do two at once.

| When | On the Studio |
|---|---|
| January | The 0.4.2 and 0.4.3 gates first. Between them, each test as it's built, then with its planted bug |
| Up to the candidate | A week of power cuts: about 3,400 with one, three and five-node clusters at once, or 1,100 with only the one-node run built today |
| Candidate to 1.0.0 | Every test, every night |

Some of it fits elsewhere: access tests, models and planted bugs in the models
run in CI, and the Wyse lab does real power cuts if it's free.

**During the candidate period,** a bug that breaks a promise is fixed and the
period starts again. Any other bug is fixed or listed.

## Order of work

| | Piece | Needs |
|---|---|---|
| T1 | The recorded history and the independent checker | |
| T2 | Planted and old bugs, with the CI check | T1 |
| T3 | Promises 1, 2 and 7: changes and recovery under faults | T1 |
| T4 | Promise 3: power cuts on three nodes ([#2067](https://github.com/reliaburger/reliaburger/issues/2067)) | |
| T5 | Promise 4: failover under faults | #3385 |
| T6 | Promises 5 and 11: bad deploys under traffic | T1 |
| T7 | Promises 6 and 12: the upgrade rehearsal | U9 of the [upgrade plan](2026-12-31-plan-upgrades-across-formats.md) |
| T8 | Promise 8: jobs | T1 |
| T9 | Promises 9 and 13: access and secrets, in CI | U7 for promise 13 |
| T10 | Promise 10: restore, into the nightly run | |
| T11 | The one-command laptop version | T3 |
| T12 | The report | All |

If time runs short, T11 is the first to shrink. A promise with no test isn't
published as a promise. The issues are filed once this plan is merged.

## What's out

- **A full simulation** of the cluster on one thread. The code reads the clock
  and the disk directly in hundreds of files, so it would be a large refactor.
  Gossip and reports already sit behind traits, so it can grow from there
  later.
- **A Jepsen analysis and Antithesis.** Both are worth having, and cost money.
  We ask Antithesis whether they help open-source projects, and don't wait.
- **A paid bounty.** Reports are welcome and credited.
