# 0.3.4 jobs final, FAILURE 1: the 1,073 ms `consumer_sync/activate` turn

Read-only analysis, 29 Nov 2026. Candidate 8e592387c; evidence in
`rb-wt/gate-034/qual/ev-jobs-final/failures/1/`.

## Verdict: (a) a host I/O stall, but not under the disk-full fault

**The disk-full window doesn't cover this stall.** The stall happened on node 2 at
**12:10:02**. The disk-full fault hit **node 3**, at **12:12:54** (events.jsonl:
`fault:node-disk-full target rb-7e2679b74892-3`). The heavy check that ran at
12:14:19, inside that window, only reported the turn, so `context.txt` names the
wrong window. At 12:10:02 node 2 had no fault running. The last one was
chaos-memory, which settled at 12:07:27. Node 2's disks were 37 % used
(diagnostics-2.json).

The D-state threads are ordinary ext4/jbd2 commit latency on the Lima disk.
Node 1 shows the same thing in the same second: `12:10:02 node-1: agent loop
turn took 501 ms in follow_up (consumer_sync/journal): journal write 501 ms`,
then `a discovery journal write took 699 ms`. That fits the 0.2.2 host-stall
rule: the slow part is a disk write, and another node stalled at the same time.

## 1. What `consumer_sync/activate` awaits

`ConsumerStep::Activate` (src/bun/agent/consumer.rs:791) does three things:

1. It clones the in-memory ownership.
2. It sets `phase = Active`.
3. It calls `journal_consumer(owner).await`.

The rest of the chain:

- `journal_consumer` calls `write_consumer_for`, which calls
  `write_discovery_inventory(..., Some(turn_deadline), ConsumerStep)`
  (src/bun/agent/discovery_ownership.rs:772).
- That function does
  `tokio::spawn(journal.persist(next))`, then
  `tokio::time::timeout_at(deadline, &mut task)`.
- `DiscoveryJournal::persist` (src/bun/discovery_owners.rs:247) is a
  `spawn_blocking` that runs `save` plus fsync.

So the loop awaits **a JoinHandle for a blocking-pool disk write, bounded by a
timer at the turn deadline (500 ms)**. It doesn't take a lock and doesn't wait
on a channel. If the write outlasts the deadline, the step returns `InFlight`
and the loop's `select!` lands it later. The other steps of the chain don't
explain the time:

- `settle_discovery_write` can't wait, because `consumer_step` refuses while a
  write is in flight.
- `reopen_uncertain_discovery` returns at once unless the journal is
  `Uncertain`.

The whole 1,073 ms was inside that one `timeout_at`. The log says `journal
write 1073 ms`, and that part is measured around it. The write landed 10 ms
later (`a discovery journal write took 1083 ms`). So **the 500 ms timer fired
about 570 ms late**, at the same moment the fsync completed.

Why the timer was late, from the thread snapshot:

- The worker that ran the loop (tid 1086) is parked on its condvar. Its futex
  matches the other idle workers' (`...858, 0x80, 0x1`).
- **No thread is in `epoll_pwait`.** Tokio's I/O and timer driver is polled
  only by a parked worker. If none is parked on it, timers don't fire.
- Six `tokio-rt-worker` threads are in D state. Four are in fsync or
  fdatasync, probably blocking-pool threads, one of them this persist. Two are
  probably runtime workers doing **synchronous I/O on the worker thread**:
  - tid 1087: `close()`. It's evicting an unlinked inode
    (`ext4_orphan_del`), so this is the last close of a file that was deleted
    while still open.
  - tid 1127: an 8 KiB `read()` blocked in `touch_atime`.

  Both are stuck behind the jbd2 commit. The low thread IDs suggest workers;
  blocking-pool threads share the name, so the snapshot can't prove it.

The likely mechanism:

1. The worker that last held the driver woke up and polled a task.
2. That task blocked in `close()` or `read()` until the ext4 journal commit
   finished.
3. Meanwhile nobody drove the timer.
4. The commit finished. The worker came back, and the timer and the write both
   resolved within 10 ms.

(The watchdog's "286 ms past its turn deadline" is the first 100 ms poll past
its 750 ms threshold, not the size of the overrun.)

## 2. Is the wait new in 0.3.4? No

- `git diff v0.3.3 8e592387c` is **empty** for these files:
  - src/bun/agent/consumer.rs
  - src/bun/agent/discovery_ownership.rs
  - src/bun/discovery_owners.rs
  - src/bun/loop_watchdog.rs
  - src/bun/loop_meter.rs

  tokio is 1.54.1 in both, and Cargo.lock changes only the crate version. The
  Activate path is byte-identical to 0.3.3. The 0.3.4 batches that touch nearby code
  (jobs-leader, jobs-store, council-state, obs-stores, agent-misc) don't touch
  this path. The new disk I/O in the diff is `spawn_blocking` (task-data walk,
  roster save, firing save, pointer flush) or a refactor
  (`job_store.rs` `std::fs::read`, which was already inline before).
- **The same snapshot shape has been recorded before**, below the 1 s budget:
  - **0.3.1 jobs final**, 21 Nov 18:02:15: `stalled 768 ms in follow_up
    (consumer_sync/journal)`. The loop thread is in futex, and the very next
    tid is in D state on `__lock_buffer` in `close()`. This is the same
    signature as tid 1086/1087 here.
  - The same "~300 ms past deadline" stalls appear in the 0.2.8 jobs fast,
    0.3.0 V02 fast (×2), 0.3.1 jobs fast and 0.3.2 jobs final records. None of
    those turns reached 1 s.
- **The follow_up tail hasn't moved.** This is the share of `follow_up` turns
  over 0.5 s, from each final's turn histograms at the last heavy snapshot:

  | Release | Share over 0.5 s |
  |---|---|
  | 0.3.4 | 0.6–1.0 % |
  | 0.3.3 | 0.7–1.0 % |
  | 0.3.2 | 1.3–1.8 % |

  None of the three had a turn over 1 s, apart from this one. Most of the
  >0.5 s turns are the 500 ms deadline cap.

0.3.3's zero is luck, not a fixed bug: the same mechanism fires a few times per
soak, and this time it landed 73 ms over the line.

## 3. Evidence summary

- (a) host stall:
  - There's no fault on node 2, and its disk is 37 % used.
  - Node 1 has a capped journal write in the same second.
  - The thread snapshot is all jbd2 waits.
  - The write and the timer completed together when the commit cleared.
- (b) regression: ruled out. The awaited code is unchanged since v0.3.3, the
  tokio version is the same, the same signature is recorded in 0.3.1, and the
  turn-time tail is the same as 0.3.3's.
- What stays open: it isn't proven which code does the blocking `close()`
  (fd 0x4f) or `read()` (fd 0x90) on a worker. The snapshot doesn't resolve
  fds.

## 4. Follow-up (pre-existing, not a 0.3.4 blocker)

This isn't (b), so there's no release fix. A latent bug remains, filed or
added to an existing issue, separate from the gate:

- **The bug.** Some async code drops a `File` on a deleted file, or reads a
  file synchronously, on a tokio worker. Under jbd2 contention that worker
  blocks, and with it the runtime's timer driver. Every deadline-bounded await
  on the loop then overruns, so #1707's hand-off-at-deadline can't hold its
  bound. Earlier precedent is #1871 (ScopedDir's Drop running
  `remove_dir_all` on a worker).
- **The diagnostic step first.** In `loop_watchdog`'s snapshot, for each
  D-state thread whose syscall takes an fd (`close`, `read`, `fsync`...),
  print `readlink /proc/<pid>/fd/<fd>`. It reads one more procfs entry per D
  thread. The next occurrence then names the file, and from that the owner
  (likely candidates: the log or metrics store pruner, or a snapshot or export
  reader). Then move that drop or read into `spawn_blocking`.
- **The test that would catch it.** A loop_harness scenario on a multi-thread
  runtime where:
  - a sibling task blocks its worker thread in a synchronous call for 1 s;
  - the loop is mid-consumer-step with a stalled persist.

  It asserts that the turn still ends within deadline + small slack. It fails
  today only if the blocker is on the driver-holding worker, so a more direct
  test is better: extend the blocking-call lint (#1860) to flag `drop` of
  `std::fs::File` / `tokio::fs::File` and synchronous reads in async fns on
  the paths the diagnostic names.

For the record: the stall is from 12:10:02 on node 2. The disk-full window
(node 3, from 12:12:54) only contains the check that reported it.
