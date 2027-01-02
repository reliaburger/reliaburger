# A Million Jobs

How many jobs does a cluster run in a day? For most teams the honest answer is
"a few hundred": backups, migrations, a report or two. Then somebody fans out a
render, a test matrix or a data backfill, and the answer becomes a million,
each one a short command that runs for milliseconds. That's where orchestrators
usually tap out, for reasons the first section spells out.

0.2.0 is the release where Reliaburger takes that load on itself. Its promise is
specific: a million tasks submitted as one job, each a real process with its own
exit code, retries and resource limits, accepted and counted by the cluster,
while the apps on the same nodes keep running. A job is a template plus a count;
the control plane records ranges and chunks, not tasks. Short commands run in
warm containers or native host executors instead of a fresh container each.

What 0.2.0 doesn't promise yet is the daily number. The whitepaper's target is
100 million accepted successes a day, and the
[timed-scenario record](../qualification/2026-10-09-timed-job-scenarios/README.md)
projects past that from one-minute windows. A projection isn't a qualification:
a final soak at that rate, with bounded storage
([#668](https://github.com/reliaburger/reliaburger/issues/668)) is the evidence
that will, and until it passes we don't claim it. The end of the chapter lists
the other gaps still open.

The chapter builds up in two halves. First, the bookkeeping: how a million
tasks become a few hundred bytes of request, a few hundred chunks and one Raft
entry per array per tick, and how singleton jobs, cron and deployment hooks
share that one lifecycle. Second, the execution: why a fresh container per
five-millisecond command is the wrong unit, and what it takes to reuse a
process safely.

## A million jobs without a million records

Everything in the batch path Chapter 12 built ([fifty envelopes](12-squeezing-every-drop.md#a-thousand-jobs-fifty-envelopes) and [durable trackers](12-squeezing-every-drop.md#when-the-leader-forgets)) treats a job as a *thing*: a spec in the request, a record in Raft, a report per transition, an owner helper and two log files on the node. That's fine for a thousand jobs. Now picture a million. The request alone would be a few hundred megabytes, every finished job would be its own Raft write, and a node's job checkpoint (capped at 16 MiB and rewritten on every state change) would stop admitting work somewhere around the fortieth thousand. The whitepaper's answer to "can the leader schedule 100M jobs a day?" says the Raft log records only batch-level decisions. The code, until this section, didn't.

Kubernetes has the same problem in a different shape. An Indexed Job creates one Pod per index, and each Pod is several etcd writes over its life (create, bind, status updates, finalizer removal, deletion). The upstream scalability envelope stops at 150,000 Pods per cluster, so a million tasks run in waves. The usual escape hatch is a work queue: a few long-lived workers draining Redis. That scales beautifully, and the orchestrator no longer knows your tasks exist. Retries, logs and results become your code.

We wanted the other thing: every task its own process, retried and tracked by the orchestrator, at a control-plane cost proportional to chunks rather than individual tasks. This section first builds the pieces as libraries, tested hard and measured in one process, and then wires them into Raft, the API and `relish`. Wiring changes the Raft log and snapshot formats, so it bumps the compatibility generations, and 0.2.0 needs a fresh cluster; before 1.0.0 we don't migrate (the plan in `docs/plans/archive/2026-09-28-plan-million-jobs.md` has the details).

### Template plus count, ranges instead of records

A *task array* is one job template plus a count. Every index from 0 to `count - 1` becomes one task, and `{index}` in the arguments becomes the task's number. A million-task submission serialises to a few hundred bytes; there's a test for that.

The indices are grouped into fixed-size *chunks* (1,024 by default, so a million tasks is 977 chunks). The chunk, not the task, is what the leader hands to a node and what it records. Which leaves one question: how do you remember which of a million things are done without a million entries? You store ranges. `IndexRangeSet` keeps `u32` indices as sorted, disjoint, non-adjacent inclusive ranges. A million tasks finished in order is one pair, `[[0, 999999]]`. Sparse failures cost one pair each.

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<[u32; 2]>", into = "Vec<[u32; 2]>")]
pub struct IndexRangeSet {
    ranges: Vec<(u32, u32)>,
}
```

Those two serde attributes are worth a look. `into` tells serde to convert the value into another type (`Vec<[u32; 2]>`, a list of two-element arrays) and serialise that instead; `try_from` goes the other way on the way in, through a `TryFrom` implementation that can fail. That's where the invariant check lives: reversed pairs, overlaps and touching ranges are refused at the door, so no code path ever sees a malformed set, however it arrived. The private field does the rest. Nobody outside the module can build a `ranges` vector by hand.

Lookups are binary searches with `partition_point`, which takes a predicate that's true for a prefix of the slice and false for the rest, and returns where it flips. Finding the range that might hold `index` is "the first range whose end isn't below it":

```rust
let position = self.ranges.partition_point(|&(_, last)| last < index);
```

Inserting a range finds the run of ranges it overlaps or touches with two of those searches and replaces the run with one merged range using `Vec::splice`. The arithmetic around the ends is done in `u64`, because `last + 1` overflows at `u32::MAX` and the full `u32` domain has 2^32 members, one more than a `u32` can count. The test suite includes a property test (proptest generates random sequences of inserts, removes and takes) that checks the set against a plain `BTreeSet<u32>` model after every step, and re-checks the canonical-form invariant each time.

### The leader's bookkeeping, and a fence

`TaskArrayState` is the leader's view of one array: chunk ids move between a queued set, a held set per node and a done set, and a finished chunk contributes only its counts and its failed indices. It never reads a clock and never holds a record per task, because it's shaped to live inside the Raft state machine, where `apply` has to be deterministic.

The interesting rule is who's allowed to retire a chunk. Suppose node n3 goes quiet, the leader gives up on it and hands its chunks to n1. Then n3 comes back and reports one of those chunks as done. If the leader accepted that, the chunk's tasks would count twice. So every grant carries an *attempt* number, re-granting bumps it, and a completion is accepted only from the node holding the chunk *at the current attempt*. Everything else is a typed error. The distributed-systems name for this is a fencing token, and it's the same idea as the term number on a Raft message: a stale actor can't act, however confident it is.

Granting is a separate pure function, `plan_grants`, which tops each node up to about two rounds of its slots, emptiest node first, lowest chunk ids first. Fast nodes drain their chunks sooner and get more, so there's no up-front split to get wrong. The design doc's original sketch partitioned the count across nodes by capacity once, up front, which guarantees a straggler tail whenever one node turns out slower than predicted.

The test that matters most here is another property test: a random mix of plans, completions, node losses and cancels, after each of which every chunk must be in exactly one of queued, held or done, and every task counted exactly once. Then there's a plain unit test that runs a whole million-task array with 1% of indices failing for good on three nodes. The leader's state at the end is well under the 256 KiB budget, and the number of rounds depends on the number of chunks. At a fixed chunk size this still grows with task count; the gain is amortisation, not constant cost.

That property test only sees one array's state. The store around it has more ways in: an `Idempotency-Key` sent twice, or reused with different content, a stale completion, an unknown outcome and the operator's replay acknowledgement, a cron fire, pruning, and a snapshot taken and reopened. A second property test in `task_array_store.rs` generates sequences of all of them. Every step is a real `TaskArrayWrite` through `TaskArrays::apply`, the same call a Raft replica makes, so there's no second model of the rules to drift away from the first. A small model sits beside the store, holding which key got which run and how many tasks each run has had accepted. After every step the test checks:

- a refused write left the store exactly as it was and took no id;
- a retried key gets its run back, and a changed one is refused;
- no new run starts while an unknown outcome is unacknowledged, or over a
  run its schedule forbids overlapping;
- a cron minute that nothing holds back either starts a run or is recorded
  as skipped for want of room;
- a stale report is counted as refused and changes no count;
- every task is still counted exactly once;
- a terminal run stays terminal;
- the store survives a JSON round trip unchanged.

Its first run found a real bug in under twenty cases. Lose a node, so its chunks go back in the queue at attempt 2, then cancel: `stop` moved the queued chunks to done but kept their attempt numbers. Nothing misbehaved at once. The next reopen did, because snapshot validation (rightly) refuses an attempt number on a retired chunk. A follower installing that snapshot, or a standalone node restarting, would have refused the whole state. `stop` now drops those attempts. A unit test in `task_array_state.rs` pins the case down, and proptest's minimised sequence is saved in `proptest-regressions/meat/task_array_store.txt`. Proptest replays every saved seed before it generates new cases, so the failing sequence runs on every CI run.

The cron checks came later, and they show how a property test can look thorough and still not test something. At first the fire step only checked what *mustn't* happen: no second run in a minute already claimed, none past an unknown outcome. A fire that wrongly refused to start passed both. Two mutants proved it. One made an `Allow` schedule wait for its active run as if it said `Forbid`, and the other ignored `Forbid` altogether. Both passed 2,000 cases. The step now works out which of the store's reasons could hold an occurrence back, and when none applies, it requires a new run or a recorded skip. Both mutants now fail.

### The node: slots, not chunks

On the node, a `TaskPool` runs tasks through a `tokio::sync::Semaphore` whose permits are the node's slots. Every chunk the node holds draws from the same permits, so the tail of one chunk overlaps the head of the next instead of leaving slots idle. Each task is a tokio task in a `JoinSet` holding an *owned* permit, the same RAII trick Chapter 4 used for connections: dropping the permit frees the slot, so there's no release call to forget on an error path.

Running an attempt is behind a trait with two real implementations, which is our rule for when a trait is allowed to exist. Production `OwnedRunner` uses the node's durable runtime ownership and cached images. It holds the resource reservation through cancellation and uncertain retirement; a kill acknowledgement is not proof of exit. `ProcessRunner` remains a direct-process test and benchmark backend with bounded capture. `FakeRunner` computes the outcome from the invocation, and it's what makes a million-task test run in half a minute. It takes the outcome as a closure:

```rust
pub fn new(
    delay: Duration,
    outcome: impl Fn(&TaskInvocation) -> AttemptOutcome + Send + Sync + 'static,
) -> Self
```

`impl Fn(&TaskInvocation) -> AttemptOutcome` means "any function or closure with this signature", and the extra bounds say it can be shared across threads (`Send + Sync`) and doesn't borrow anything short-lived (`'static`). The struct stores it as a `Box<dyn Fn(...)>`, a heap-allocated closure called through a pointer, which is Rust's closest equivalent to a Go `func` value. The fake also records the highest number of attempts it saw running at once with `AtomicU32::fetch_max`, which is how the test proves the semaphore really bounds concurrency.

Waiting for a permit races against cancellation with `tokio::select!`, and here we add `biased;` as its first line. Normally `select!` picks randomly among ready branches, to be fair. With `biased;` it checks them in the order written, so once the array is cancelled, a free permit never wins the race and starts one more task.

### Durable enough, cheaply

A node running thousands of tasks a second can't fsync thousands of times a second. The ledger writes each finished task as a 22-byte record (index, attempts, outcome, exit code, run time and 64-bit grant generation) into an append-only file, in blocks with a CRC32 each, and a background writer *group-commits*: it fsyncs once per 100 ms or 4,096 records, whichever comes first, and only then tells each waiting chunk its records are durable. Only then does the chunk get reported to the leader.

On restart, `replay` reads the file back. Decoding uses `as_chunks`:

```rust
let (raw_records, _) = body.as_chunks::<RECORD_BYTES>();
```

The `::<RECORD_BYTES>` is a *turbofish*, the syntax for passing a generic parameter explicitly. Here the parameter is a number, not a type (a *const generic*), and the result is a slice of fixed-size arrays, `&[[u8; 22]]`, plus whatever bytes were left over. The decoder then takes `&[u8; RECORD_BYTES]`, so indexing into a record can never go out of bounds, and the compiler knows it.

A block cut short by a crash at the very end is truncated before new records are appended: nobody was told those records were durable. Damage anywhere earlier is an error, not a skip, because skipping would silently re-run or lose finished tasks. Anything in a held chunk without a terminal record runs again. That's at-least-once execution, and it's a deliberate trade for tasks this short.

"Cut short" isn't the only shape a crash leaves, though (#2377). Some
filesystems and mount modes (ext4 with `data=writeback`, some network
filesystems) can record a file's new size before its data, so after a power
cut the last, unsynced block comes back as zeros. Its header then says it
holds zero records, and the scan used to call that corruption unless less than
one block's worth of bytes followed. The node refused the whole array and the
leader ran its held chunks again, including outcomes that were already
durable. Now a header of all zeros, followed by nothing but zeros to the end of
the file, is a torn tail too: `Ledger::open` truncates it and carries on. The
check reads the rest in 64 KiB buffers, so it doesn't load the tail into
memory. It's deliberately that narrow. Zeros followed by anything else are
still corruption, as `zeros_followed_by_data_are_still_corruption` checks,
because forgiving any bad final region would also hide real damage in the
middle of a file. `a_zero_filled_tail_is_a_torn_tail` appends 4,096 zero bytes
to a one-record ledger and expects that record back and the file trimmed.

The failure-output segments in `task_output.rs` had the same gap, with a
quieter symptom (#2525). Their entries carry no checksum, so a zero-filled
tail parsed cleanly as a run of entries for task 0 with no output: `relish
batch logs` showed an empty output for a task that may never have failed. The
scan now stops where everything to the end of the file is zeros, and the next
append cuts that off, as it already did for a short entry. The rule is
narrower than the ledger's, because here an all-zero header is a real entry:
task 0 failing with no output writes eight zero bytes. So one all-zero header
at the end stays an entry, zeros followed by data stay entries, and only a
zero tail longer than one header is torn. The price is a corner case: a lost
batch that was exactly one empty output reads as task 0's. Telling them apart
would take a checksum or a marker byte in every entry, a format change we
didn't think was worth it for output that's kept on a best-effort basis
anyway. `a_zero_filled_tail_is_a_torn_tail_not_task_zero_output` and
`an_empty_output_for_task_zero_followed_by_more_entries_is_kept` pin both
sides.

#### A stopping node starts no new attempts

The 0.3.0 rehearsal's soak stops the whole cluster gracefully and starts it again. During one of those stops, an ordinary task used all three of its attempts and failed for good: `wget: download timed out` ([#1965](https://github.com/reliaburger/reliaburger/issues/1965)). Its node's Bun took 9 seconds to shut down. Its peers' VMs were already off by then, and the soak's verifier on the same node was stopping too, so every attempt the task started in that window failed. Bun got SIGTERM and then went on retrying.

Nothing told the pool to stop. Bun cancels one `CancellationToken`, `shutdown`, when the signal arrives, and almost every long-lived task watches it. The task arrays didn't. Each array has its own token, but it fires only when the leader stops the array, or when the ledger can't be written, and it does more than stop new work: the runner SIGTERMs every attempt it's running. We didn't want that on a node stop. A running attempt already has its way through a restart: it ends as `Unknown`, or replays when the job allows it.

So the pool takes a second token, `draining`, which it checks but never hands to the runner:

```rust
let node_permit = tokio::select! {
    biased;
    () = self.cancel.cancelled() => None,
    () = self.draining.cancelled() => None,
    permit = Arc::clone(&self.node_slots).acquire_owned() => permit.ok(),
};
```

The same branch sits in front of the retry backoff, the per-array slot and the resource budget, and an `is_cancelled()` check comes last, just before the launch. Once the token fires, the task ends as not run, and `attempts` counts only the attempts that really started. Bun's `main` hands the node `shutdown.child_token()`. A *child token* is cancelled when its parent is, but cancelling the child leaves the parent alone, so the task-array code can never stop the rest of Bun by mistake.

There's one more step. A chunk with not-run tasks counts as finished, and the leader would retire it, with those tasks counted as not run for good. That's right when the user stopped the array, and wrong here. So a chunk that the drain cut short doesn't report itself. It stays held, its not-run records go to the ledger, and the restarted node runs every task without an outcome there. It doesn't count those tasks' durations either: the restarted node's result counts the chunk's finished tasks from the ledger, so counting them before the stop too would count them twice.

Our first version had two gaps, and a review found both. A job's default is `replay_unknown = false`. For those jobs, a restarted node runs an interrupted chunk only if every task in it has a record at its grant. Anything else might have been running when the node died, so the node refuses the chunk until an operator replays it. That check read the ledger through `group_by_chunk`, which dropped not-run records. So every chunk a stop drained looked unknown, and a graceful stop parked a default job until someone ran `relish batch replay`. A not-run record is safe to count: the node writes one only when the task has nothing running. `group_by_chunk` now keeps the last record per index, with a terminal record always beating a not-run one. Only a task with no record at all is unknown.

The second gap was the attempt count. A drained task that had failed once was recorded as not run with `attempts = 1`, and the restart counted from zero again, so `max_attempts = 3` could mean five attempts in all. `resume_chunk_streaming` now splits the records it's given with `Iterator::partition`, which sorts one collection into two by a predicate. Terminal records skip their task. Not-run records seed its attempt counter, so the restart carries on from attempt 2. The attempt before the restart left no cause behind, so the summary counts it under `unrecorded`, as it does for any attempt count read back from a ledger.

`a_draining_pool_retries_nothing_and_leaves_the_task_not_run` in `src/bun/task_executor.rs` fails a task's first attempt and fires the token inside it. The task must end not run after one attempt. Without the token it failed after three. `a_draining_pool_launches_no_task_that_had_not_started` and `draining_lets_a_running_attempt_finish` check the other two edges. `a_stopping_node_retries_nothing_and_its_restart_runs_the_task` in `src/bun/task_array_node.rs` goes through the node: the drained chunk isn't reported, and a node restarted on the same directory runs the task and succeeds. `a_drained_chunk_of_a_default_job_restarts_without_a_replay` does the same with `replay_unknown = false`. `a_drained_task_keeps_its_attempts_across_the_restart` and `a_resumed_not_run_record_continues_the_tasks_attempt_count` check the attempt count, and `a_drained_chunk_counts_no_durations_until_it_is_reported` checks the durations. The soak harness got a fix as well: its verifier's systemd unit now starts `Before=reliaburger.service`, and systemd stops units in the reverse order, so the verifier outlives Bun.

#### One slow answer isn't an unknown outcome

An attempt in a fresh container finds out it has finished by asking. `OwnedRunner::run` calls `has_exited` every 10 ms, and on runc that's a `runc state` through the instance's process owner. The owner has 2 s to answer (`OWNER_REQUEST_TIMEOUT` in `src/grill/process_control.rs`). With 16 CPU spinners and two fsync writers on the same VM, it sometimes didn't make it, and the poll came back `StateUnavailable` with "process owner request timed out" ([#2288](https://github.com/reliaburger/reliaburger/issues/2288)).

The loop used `?` on that answer. `?` is Rust's early return: on an `Err` it leaves the enclosing function, or here the enclosing `async` block, with the error. So one late answer ended the observation, and the attempt became `Unknown`. For a job with the default `replay_unknown = false` that's as bad as an attempt gets: the run stops until an operator acknowledges a replay, and a critical "unknown outcome" event fires. All because one `runc state` took a bit over 2 s. The stop path had the same cliff, and [#2251](https://github.com/reliaburger/reliaburger/pull/2251) made it ask again within the stop's grace ([#1902](https://github.com/reliaburger/reliaburger/issues/1902)). This is the exit poll's turn.

`StateUnavailable` already means "the runtime can't say yet". `observe_runtime_exit`, which a stop uses, asks again when it gets one ([#1898](https://github.com/reliaburger/reliaburger/issues/1898)). So the runtime needed no change, only the poll loop, which now matches on the answer instead of using `?`:

```rust
let read = match self.runtime.has_exited(&id).await {
    Ok(true) => self.runtime.exit_code(&id).await.map(Some),
    Ok(false) => Ok(None),
    Err(error) => Err(error),
};
let pause = match read {
    Ok(Some(status)) => return Ok(status),
    Ok(None) => {
        unanswered.answered();
        Duration::from_millis(10)
    }
    Err(error @ crate::grill::GrillError::StateUnavailable { .. }) => {
        unanswered.missed(&error)?;
        Duration::from_millis(100)
    }
    Err(error) => return Err(error.to_string()),
};
```

`error @ GrillError::StateUnavailable { .. }` is a *binding pattern*: the arm matches only that variant, and `error` binds the whole value so the arm can still use it. `{ .. }` ignores the fields. The exit code read goes through the same match, because a runtime that has said the workload exited can still miss the next question, what it exited with. Any other error, such as `NotFound`, still ends the attempt at once: that's an answer, and a bad one.

Asking again can't go on for ever. A runtime that has really lost the instance would hold the attempt, and its slot, until the job's own timeout, and a job may not have one. `UnansweredPolls` (now `UnansweredReads`) counts the misses in a row and remembers when the first one came back, and any answer resets both. The attempt becomes `Unknown` once the polls have gone unanswered for `EXIT_POLL_PATIENCE`, 60 s, and at least three have missed. The longest owner stall we've seen was 27 s, in #1902, so 60 s is twice that with room to spare. The minimum count means one read that hangs for a minute can't do it alone. After a miss the loop waits 100 ms instead of 10 ms, so a struggling owner isn't asked a hundred times a second. The outcome's reason, which the event carries, says what happened:

```text
no exit poll answered for 60.4s (31 in a row); last: container ... state unavailable: process owner request timed out
```

The price is that a runtime that really has lost track takes a minute to say so, where it used to take 2 s. We'll take that: the old way turned healthy runs on a busy host into replays.

The init container wait in `deploy_worker.rs` had the same `?` on its state and exit code reads, so one late answer failed a deploy. We left it alone at first. A test there injects an initialiser the runtime never answers about and expects the deploy to fail promptly, so asking again changed what a lost init costs a deploy, from one read to the init's whole 300 s bound. That was a decision of its own, not a copy of this one. 0.4.0 made it ([#2293](https://github.com/reliaburger/reliaburger/issues/2293)): `UnansweredPolls` became `UnansweredReads` in `src/bun/unanswered.rs`, shared by both loops, and the init wait gives up on 60 s of unanswered reads, well inside its 300 s. Chapter 1 has the details.

Three tests in `src/bun/task_runtime.rs` use `MockGrill::set_state_unavailable_times`, which answers the next *n* state reads with `StateUnavailable`. `an_exit_poll_the_runtime_did_not_answer_is_asked_again` misses four polls and then lets the workload exit with code 3. The attempt must end `Exited { code: 3 }`; before the fix it ended `Unknown`. `an_exit_code_read_the_runtime_did_not_answer_is_asked_again` does the same for the exit code read. `exit_polls_unanswered_past_the_patience_end_the_attempt_unknown` cuts the patience to 200 ms and misses ten polls in a row: the attempt must end `Unknown`, with a reason that says for how long and why.

### Putting it together, in one process

The acceptance test in the portable suite wires three simulated nodes (each a real pool with a fake runner and a real ledger on disk) to the real leader state and grant policy. One task in a hundred fails its first attempt and succeeds on retry. A third of the way through, node n3 is lost: its chunks go back to the queue at the next attempt, and its late reports are refused by the fence. At the end every index has exactly one accepted outcome, exactly one retry is counted per failing index, and the three ledgers between them hold a terminal record for all of them. The suite runs 100,000 tasks, which takes about three seconds in a debug build. With the full million it took 30.6 seconds on the laptop, about 32,700 tasks a second, and the leader changed its state in 422 ticks. Real processes will be far slower than a fake; the Criterion suite (`make bench-task-arrays`) measures the machine's fork/exec floor through the real runner, so we'll know by how much before promising anyone a number.

A benchmark nobody runs measures nothing, and for a while nothing ran this one. CI now does, every night on `main` and on any pull request that touches the leader, the pool, the executor or the benchmark itself. Each run's Criterion output is kept for 90 days, so a cost claim can point at a trend rather than one good afternoon on a laptop. The job fails only when a benchmark gets more than twice as slow as the last baseline `main` saved: a hosted runner's speed wanders by tens of per cent, and we'd rather miss a 30% regression in CI (the trend shows it) than teach everyone to re-run a red benchmark.

### Wiring it in: one Raft entry per tick

Those 422 ticks become Raft entries once the pieces are wired, so the shape of the entry matters. We gave task arrays exactly one new `RaftRequest` variant:

```rust
/// Register, sync, cancel or requeue a task array.
TaskArray(Box<crate::meat::task_array_store::TaskArrayWrite>),
```

`TaskArrayWrite` is its own enum with registration, sync, cancellation, requeue and tick variants, plus atomic mixed-manifest registration and cancellation, and the rules for applying each one live beside the data in `meat::task_array_store`, where they're plain functions with plain unit tests. The state machine's part is six lines. Why the `Box`? A Rust enum is as large as its largest variant, because every value has to fit in the same slot. A `Sync` carries two vectors and a `Register` carries a whole `JobSpec`, and without the box every `RaftRequest` in the log (including the humble `Noop`) would pay for that space. `Box<T>` puts the payload on the heap and leaves a pointer behind. It's the same reason the other big variants in that enum are boxed.

Arrays take their ids from the same counter as ordinary batches, so `relish batch-status 12` names one thing. The apply function borrows the counter as a closure:

```rust
pub fn apply(
    &mut self,
    write: &TaskArrayWrite,
    allocate_id: impl FnMut() -> u64,
) -> Result<TaskArrayApplied, TaskArrayStoreError>
```

`FnMut` permits several calls: a mixed manifest takes one parent ID and one ID per resource profile. Validation happens before any allocation, so an invalid profile rejects the whole submission without consuming IDs. The call site still says `|| batch_state.allocate_id()` without `TaskArrays` knowing about the counter.

The leader runs one loop, on every node, which does nothing unless the node leads. Once a second it reads the replicated arrays and sends each node its share: the chunks it holds, each with its grant attempt. The node's answer is its free slots and the chunks it has finished. For each running array the leader then plans a `Sync` holding both the finished chunks and the next grants, and it commits every array's `Sync` together as one `Tick` entry (the section on dispatch at scale, below, explains why it isn't one entry per array). To plan grants that account for the chunks being retired in the same entry, the leader applies the results to a copy of the array's state and plans against that. A node that finished a chunk gets its replacement in the same entry, and `apply` re-checks everything anyway. A holder that hasn't answered for 30 seconds gets a `Requeue` in the same tick, and the fence from earlier makes its late reports harmless.

The node persists the highest recovery/term/index control version and the highest grant generation per chunk. It reconstructs work from the next valid snapshot: every sync tells it what it holds, and it starts what it isn't running, cancels what it no longer holds, and keeps reporting a finished chunk until the leader stops listing it. That makes a restarted leader and a restarted node the same case as a normal tick. There was one trap. Finished results sat in a map keyed by chunk id, with the attempt stored beside the result. If the leader takes a chunk back and later re-grants it to the same node at the next attempt, the old run (cancelled, but still finishing) could land after the new one and overwrite it, and the chunk would never be reported again. Keying the map by `(chunk, attempt)` makes that impossible, rather than unlikely.

A third way for a chunk to get stuck turned up in the November 2026 audit (#2372). `apply` refuses a finished chunk whose counts don't add up to its size, and the leader dropped that refusal on the floor: no log, no write. The node, meanwhile, kept the result and reported it again on every sync. It answered every call, so it wasn't silent, and it didn't refuse the array, so it wasn't a refusing holder either. The chunk stayed held and the run stayed `Running` until someone cancelled it. How could the counts be wrong? The executor runs each task as its own tokio task in a `JoinSet` and, before this, threw away any that failed to join, which only happens when the task panicked. A panic in a runner would have turned into a run that never finishes.

Both ends changed. The executor now spawns with `JoinSet::spawn`, which hands back an `AbortHandle`, and keeps a map from the handle's `tokio::task::Id` to the task's index. `join_next_with_id` gives the id back with every result, including a `JoinError`, so a panicked task gets a `Failed` record at its index and the chunk always accounts for every task. Failed, not not-run: the task started, and nobody knows it ended cleanly. On the leader, `plan_sync_reporting` returns each refused report from the chunk's current holder at its current attempt (a stale attempt is normal after a re-grant, and resolves itself). The leader logs one line per report the first time, and a `RefusedReports` counter in its memory hands the holder's chunks back to the queue, like a refusing holder's, after three ticks of the same refusal.

Two smaller Rust points came out of the node. The first is that `TaskRunner` can't be used as a trait object. Its method returns `impl Future`, a type each implementation picks for itself, and `dyn TaskRunner` would need one type known up front. So the node holds an enum, `NodeRunner::Owned`, `NodeRunner::Process` or `NodeRunner::Fake`, whose own `run` matches and forwards. With two implementations that's three lines, and the API state can hold one concrete node type. The second is that Clippy rejected our first version of "open the array if we haven't yet", a `contains_key` followed by `insert`, because it looks the key up twice. The `Entry` API does it once:

```rust
let run = match arrays.entry(assignment.batch_id) {
    Entry::Occupied(entry) => entry.into_mut(),
    Entry::Vacant(entry) => match self.open(assignment).await {
        Ok(run) => entry.insert(run),
        Err(error) => { /* answer with zero slots and the reason */ continue; }
    },
};
```

`entry` returns a handle to the slot, full or empty, and holding it keeps the map borrowed, so nothing else can change the map between the check and the insert.

On the node, a restart replays the ledger and each held chunk runs only the tasks with no terminal record (`TaskPool::resume_chunk`). The binary has to be on the node's `[process_workloads]` allowlist, like any host process, and a node that can't run an array answers with zero slots and the reason, which `relish batch-status` prints. The integration test pushes 20,000 fake tasks through a real single-node council and allows three Raft entries per thousand tasks; a run usually costs about ten. It used to push 100,000, and the whole array cost 51 entries, but that was 4.4 seconds of CPU in a debug build, and on a laptop shared with other test runs it crept up to the 60-second test timeout. Entries follow chunks and leader ticks, not tasks, so a fifth of the work shows the same ratio (#896).

What we didn't do is as telling. No per-task Raft entries, obviously. No bitmap for the done set: a million-bit bitmap is 122 KiB whatever it holds, while ranges are eight bytes in the common case. No progress over the reporting tree: it's a positional binary format, so a new field there would drag a binary format along, and a pull over HTTP puts the leader in charge of the cadence. Image tasks now use rootful Linux OCI isolation and resource limits. Host tasks still refuse mount isolation and explicit resource limits, and require the owned process runtime and an allowlist. And no speculative duplicates of slow chunks. At-least-once would allow them, but we'd rather measure a tail before we optimise one.

### Packing profiles and querying outcomes

A shared `ExecutionBudget` accounts for app commitments and actual running attempts in CPU and memory. App creation, rolling replacements and adoption use the same ledger as batch work. Recovery restores ownership even if the node's capacity has shrunk; it stops new admission rather than erasing a surviving app. Waiting batch attempts enter a FIFO resource queue. This prevents continual overtaking by smaller requests, but can leave free capacity idle behind a large request. There is no tenant DRF or app pre-emption; new deployments still need rollout headroom. (Since 0.3.3 an app a node refuses does make job work yield its room at the next task boundary; "Apps first", later in this chapter, tells that story.)

A manifest groups up to sixteen homogeneous resource profiles. Stable parent/profile/index identities avoid serialising a million specs. Workers reserve each attempt, not its queued chunk, release requests during retry backoff, and reuse a bounded pool of owned runtime identities per namespace. Each image attempt has a fresh runtime generation, a read-only root and temporary scratch space. Cached images reduce transfer and unpacking cost; runc still launches a container per attempt, so startup cost remains part of the throughput budget.

Terminal outcomes stream into the ledger while a chunk runs. The acknowledgement waits for the checksummed block, fsync and the derived result index write (originally a redb transaction; see "Where the bytes went" below). A failed write stops local work and reports a refusal. The leader's accepted owner/generation ranges select results, including failures beyond the capped summary list. The index keeps the newest grant for each task even when an older execution finishes later. Output is keyed by grant too. New worker and array directories are synced in
their parent before a grant can execute, because syncing a file alone does not
make its directory entry durable. Streaming recovery retains one checksummed
block and only records from held chunks; it does not build a sparse set of every
historical index. The explicit `replay` API still collects records for tests and
small callers.

A disaster-recovery epoch can rewind the council snapshot while worker grant fences remain newer. Comparing just term and index would either hang that work or mix histories. The node instead persists a recovery refusal before cancelling old attempts, preserves their directories and requires fresh worker data after re-enrolment. Ordinary leader elections keep the same epoch and still resume durable outcomes. An empty leader snapshot still syncs once with each worker; it cannot assume no work exists locally. The recovery test finishes generation five, rolls control back to generation one in a new epoch, restarts the worker and verifies that neither execution nor deletion can cross that refusal. External effects still need a business key that survives a cluster rebuild.

The first derived index was a redb database with a 1 MiB cache per profile, rather than redb's 1 GiB default, so that job-history queries wouldn't compete with application memory. Its replacement, a dense slot file, has no cache to size at all: a page is one bounded read.

The default view is a summary, not a task list. Watch, JSON status and the dashboard show counts and rates. Histograms merge before p50/p95/p99 are read; those are bucket upper bounds for final attempts, not end-to-end latency. Detail pages inspect at most 4,096 indexes, return at most 1,000 rows and contact at most eight workers, with a cursor even for an empty failure page. Retention starts at terminal acceptance and groups a parent with its profiles. Worker loss can lose detail without changing replicated accepted counts.

The manual's burger manifest runs 8 small and 2 larger hashing jobs beside the web service; the executable homepage tour checks both the app and all accepted outcomes. It used to run 1,000 small and 64 larger ones, but fresh containers start at about 12.7 a second on the quickstart VM ([throughput record](../qualification/2026-10-17-v0.2.0-job-throughput/README.md)), so most of the tour's recording was `relish batch watch` waiting. Ten tasks in two profiles still show both cohorts in `relish jobs` and finish in seconds; the [throughput demo](https://reliaburger.com/#job-throughput) has its own scenarios for showing rate. The tour demonstrates the path, not the whitepaper's daily target. Qualifying 100 million unique successes needs a real sustained run with resource profiles, concurrent apps, retries, failures and storage measurements. The [implementation plan](../plans/archive/2026-10-04-plan-delegated-jobs.md) records that gate.


Control reports carry exact failed counts and a capped preview of 256 index
ranges per chunk. The full result index remains authoritative beyond that
preview. Streaming capture moves to the writer when a task finishes, rather
than keeping another copy until the chunk ends. Otherwise sparse failures in
a large chunk would make the executor retain hundreds of megabytes of output
that it had already persisted.

Owned runtime reuse also has to preserve the source's namespace. A runtime
process alone does not carry the agent's firewall binding. Delegated executors
now live under `/reliaburger/<namespace>/<executor>/<slot>`. The node publishes
the namespace ancestor before starting a descendant, and the eBPF connect hook
uses it when there is no exact app binding. Exact app bindings keep precedence.
The executor caches at most 256 ancestors and evicts only one with no surviving
attempts. It journals cache ownership before publication, and startup retires
old runtime owners before clearing those recorded, same-boot bindings. A live
source check refuses start or stops the original owner when enforcement is lost.
The real-runc namespace regression connects successfully inside its namespace,
refuses a cross-namespace service, removes the live binding during execution,
and checks that the process tree has retired before recovery clears the journal.

Rebasing this path onto the newer security work exposed a second admission
boundary: arrays must bind tags and apply upstream trust rules before committing
any definition, just as ordinary jobs do. Both array and mixed-profile submissions
now use the API's shared image binder, verify required cosign signatures over the
bound digest, and accept every still-trusted cluster root during CA rotation.
Followers preserve caller authentication when forwarding admission and cancellation.
The shared batch counter also checks space for the manifest parent and every
profile before allocating anything. A refusal cannot leave half a manifest or
panic a Raft replica when the counter is exhausted. Regression tests cover both
submission forms, unavailable registries, refused upstream images, missing cosign
verification, and exhausted IDs.

The image-backed acceptance tests have their own `owned_task_arrays` binary.
The regular Linux gate keeps the warmed image mirror alive while they run;
the OCI interruption driver isolates networking and cannot serve that role.
Main's finite evidence registry now names both runtime cases and the cluster
worker-loss case explicitly. A repository regression check catches missing
bindings and stale reviewed OCI source fingerprints before aggregation.

#### Ask the leader before saying "not found"

The 0.2.1 jobs soak lost a live run to a 404 ([#1192](https://github.com/reliaburger/reliaburger/issues/1192)). After a graceful whole-cluster stop, node 1 came back first. Its API was listening, it had no Raft leader yet, and its log predated run 1589, because node 1 was already down when 1589 committed on the other two. The harness sent `POST /v1/batch/1589/cancel` to node 1 and got `404 task submission 1589 not found`. Nothing was lost: the run was safe on the quorum. But a client that believes a 404 drops a run that's still going.

The cancel, results and task logs handlers each looked the run up in the node's own replica first and only then asked whether they should forward to the leader. A replica can lag, and a node that has just restarted can hold a log older than the run, so its "I don't have it" says nothing about the cluster. `GET /v1/batch/{id}` already had the right order. Now all three ask first:

```rust
if let Some(council) = council_to_forward_to(&state).await {
    let path = format!("/v1/batch/{batch_id}/cancel");
    return forward_to_leader(&state, council, &path, String::new(), &headers).await;
}
```

`council_to_forward_to` returns `None` only when this node proves it leads with `confirm_leadership`, the 3-second check from [#1009](https://github.com/reliaburger/reliaburger/issues/1009) in chapter 2. A proved leader has applied everything the quorum committed, so its 404 is true. Anything else forwards, and `leader_api_url` turns "no leader known", "it's me but I can't prove it" and "this was already forwarded once" into a 503 the client retries. Authorisation moved after the forward too. The forwarded request carries the caller's token, so the node that serves it authorises it once, against its own current state, and a follower never refuses a caller on a stale permission map.

Four tests pin it, all in `src/bun/api/tests.rs`. `a_follower_without_the_run_forwards_cancel_results_and_logs_to_the_leader` sends all three to a follower whose replica has no run, with a fake leader that records what reaches it, and expects each call there with the caller's token and the forwarded mark. `a_node_with_no_leader_or_a_closed_fence_answers_run_calls_503_not_404` sends them to a node that hasn't seen an election and to a leader behind a closed recovery fence, and expects 503 from both. `a_confirmed_leader_answers_404_for_a_run_it_does_not_hold` checks that the honest 404 survives. The three routes also joined `LEADER_ONLY_CALLS`, so the loop tests from chapter 2 cover them: a leader without a quorum and a follower handed an already-forwarded request both answer 503. Before the fix, every one of those calls came back 404.

Submissions still asked the old question. `POST /v1/batch/array`, the manifest and batch submissions, `GET /v1/batch/{id}`, `POST /v1/jobs/runs`, replay, disable, stop and job apply each decided "serve or forward" with `is_leader`, a single `ensure_linearizable` round that gives each follower one 150 ms heartbeat interval to answer. In a CI run for PR [#1252](https://github.com/reliaburger/reliaburger/pull/1252), the cluster test that fills all 96 bulk slots had one submission refused with `503 this node holds the leader role but can't confirm it with a quorum; retry shortly` ([#1253](https://github.com/reliaburger/reliaburger/issues/1253)). The test sends every bulk array straight to the leader, and the leader was settled: there was no election, and the next run passed. The CI log doesn't say more, but the likely story is this: three in-process nodes were starting a long-running process for every array they had just admitted, both followers answered one heartbeat round late, and the leader read that as "not leader". It then tried to forward the request, found its own name as leader, and refused.

That's the #1009 bug again, on different routes. The quorum was never lost. The leader just gave up after one round. So every one of those handlers now calls `council_to_forward_to`, and `follower_council`, the single-round version, is gone. A settled leader gets 3 seconds to prove it leads, and a follower, which doesn't believe it leads, still forwards at once. A leader that is really cut off still answers 503 after the 3 seconds, so we didn't make the test retry the 503: a lost quorum there should still fail the test.

`a_settled_leader_accepts_job_submissions_after_its_quorum_misses_a_heartbeat_round`, also in `src/bun/api/tests.rs`, builds the slow followers with the in-memory Raft router. It holds elections on all three voters, cuts the leader off from both followers, checks that one `is_leader` round fails, and heals the links 300 ms later. Meanwhile it sends a task-array submission, a manifest and a cron definition to the leader. The cron definition carries the forwarded mark, as it does when a follower sends it on. Before the fix the first call got the same 503 as CI. Now all three get 202.

That fix had a cost we only saw on review ([#1441](https://github.com/reliaburger/reliaburger/issues/1441)). `confirm_leadership` runs a proof every heartbeat interval until one succeeds or 3 seconds pass, and a dozen job and task-array handlers now call it, through `council_to_forward_to`. A leader admitting a burst of submissions had every one of them proving its leadership on its own, in parallel. Each proof is a heartbeat to every follower. So the overload that made the followers slow in the first place got answered with a heartbeat round per request in flight. Can you see the feedback loop?

The proofs now take turns. `SharedProof` in `src/council/proof.rs` runs at most one at a time, and `CouncilNode::is_leader` goes through it, so every caller shares it, not just the job handlers. The interesting part is which answer a caller may take. Say request B arrives while request A's proof is running. A's heartbeats left before B arrived, so a quorum answering them proves this node led *then*, not when B asked. B waits for the next proof instead, and so does everyone else who arrived during A's round. Fifty requests in one round cost one more proof, not fifty, and none of them waits longer than the rest of one round plus one more.

The state lives in a `watch` channel: how many proofs have started, whether one is running, and the latest one's generation and answer. `send_if_modified` runs its closure under the channel's write lock, so "is there an answer for me yet, and if not, may I start the next proof?" is one atomic step. Everyone else awaits `changed()`. The caller that runs a proof holds a small guard, `Round`, whose `Drop` publishes the answer and clears the "running" flag. That matters because `confirm_leadership` wraps each proof in a timeout: when it fires, Rust drops the future mid-proof, the guard's `Drop` still runs, and a waiter takes over the next round instead of waiting for an answer that will never come.

We didn't cache a proof for the leader lease. Followers refuse to vote while the lease runs, so a proof stays good for most of an election timeout, and we could have skipped proofs altogether for a while after one succeeded. But openraft 0.9's `ensure_linearizable` doesn't tell us when its heartbeats left, only when the quorum answered, and a lease read is only safe if you measure from the send, with a margin for clock drift. Getting that wrong serves a stale read from a deposed leader, quietly. Sharing proofs fixes the traffic and keeps every answer exactly as fresh as before.

`concurrent_confirmations_share_one_proof_at_a_time` in `src/council/node.rs` cuts a leader off from its followers and counts the proofs one `confirm_leadership` runs in 600 ms. Then it runs fifty at once. Before the change, fifty requests ran 600 proofs where one alone ran 12; now they run between about 25 and 50. Why not exactly 12? A failed proof ends at once, and each request sleeps its own heartbeat pause before it asks again, so a request that wakes just after a round ends starts the next one. The count depends on scheduling, so the test pins the property that matters instead: a test hook records the most proofs ever running at once, and it must be one. The count only has to stay under ten times one request's, far below the fifty times it was. Our first version asserted four times, and a coverage build on CI ran 51 proofs against 12. The hook counts a proof in a guard whose `Drop` runs even when a caller's timeout cancels it mid-flight; an earlier version decremented after the `.await`, leaked a count on every cancelled proof and reported overlaps that never happened. The same test first sends fifty confirmations to the healthy leader, and all fifty share the answer: yes. `src/council/proof.rs` tests the rules themselves: waiters share the next proof, not the running one; a proof that finished before a call doesn't answer it; and a cancelled proof lets the waiters run their own. The handlers that had no test got one too: `a_settled_leader_serves_batch_apply_replay_disable_and_stop_after_a_missed_heartbeat_round` sends `POST /v1/batch`, `GET /v1/batch/{id}`, a job apply, a replay, a schedule disable and a stop to a leader whose followers miss its first round, and expects each to be served.

The job routes weren't the only ones that trusted a single round ([#1393](https://github.com/reliaburger/reliaburger/issues/1393)). An app apply, stop and delete still did, and so did a deploy cancel, the three test-lease routes, a test token, a node-fault reservation and the build runner's signing request. The same lag refused them all. They now share one answer to "do I lead?". `council_to_forward_to` moved out of the task-array module into `src/bun/leadership.rs`, next to `leads`, which is the same proof without the forwarding:

```rust
pub async fn leads(council: &CouncilNode) -> bool {
    council.confirm_leadership(LEADER_CONFIRMATION).await
}
```

Fixing a pattern once doesn't stop the next handler from repeating it, so a test in the same module reads every production file under `src/bun/`, not just the API modules, because the job, batch, task-array and build routes live beside them. It fails on any `.is_leader()` call whose line above doesn't name #1393 to explain it. Background loops may keep the single round, because a loop that skips a tick tries again on the next. Each one says so in a comment, and the test reads that comment. Widening the scan found one more caller that wasn't a loop: workload identity signing, which asked the leader transport (and so itself) whenever its followers answered late. It now uses `leads` too. `a_settled_leader_applies_stops_and_deletes_an_app_after_a_missed_heartbeat_round` puts the app routes through the same lagging-heartbeat harness as the job routes, and `a_settled_leader_serves_test_leases_tokens_and_build_signs_after_a_missed_heartbeat_round` does the same for a lease's create, renew and delete, its test token and a build-sign request. Without the change, its first request gets the 503.

The lint looked for `.is_leader()`, and the next 503 came from a call it didn't know to look for ([#1937](https://github.com/reliaburger/reliaburger/issues/1937)). `relish ca rotate` got a 503 from `POST /v1/ca/rotation/begin` in a CI run. The begin and prepare routes read the security state with `security_state_linearizable`, and that is the same single `ensure_linearizable` round under another name. Chapter 2 left that function alone on purpose, because its callers each had their own budget to check. So we checked them. Every request path that called it had at least 10 seconds before its caller gave up: the CA routes, the registry image list, the three internal node routes, a join after it spends its token, Pickle's registry query, the security view, certificate renewal, trust acknowledgement and workload signing. Giving the leader 3 seconds to prove it leads fits inside every one, so they all call `security_state_confirmed(LEADER_CONFIRMATION)` now. The join was the worst of them. It consumed the join token and then read the security state, so a late heartbeat answered the joiner with a 503 after its single-use token was already spent. A 3-second confirmation only shrinks that window, so a second change reorders the join. It proves leadership and checks the token against that confirmed state first, so a leader that can't prove it refuses with the token unspent. It consumes the token after that check. Then it reads its own replica, which the consume has just updated, because openraft's `client_write` returns only once the leader has applied the entry. Nothing that can fail on a slow heartbeat runs after the token is spent. `a_leader_that_cannot_confirm_it_leads_leaves_the_join_token_for_a_retry` cuts the leader off, expects the join to fail, then heals the network and checks that the token still works, once. It flaked once on a starved CI runner ([#3295](https://github.com/reliaburger/reliaburger/issues/3295)), and not because of the join. The test held every voter's elections so that node 1 would still lead after the heal. But a hold ends as soon as another voter leads, and for the two followers node 1 already did, so their holds ended at once. A follower campaigns about 3 to 4 seconds after its last heartbeat, and the join's 3-second confirmation finishes inside that window. On a slow run a follower campaigned before the heal, its higher term deposed node 1, and node 1 never confirmed it led again. Now the test switches every voter's elections off outright and keeps the partition past the moment a follower would campaign, so the old mistake would fail it every time instead of once in a while. The constant moved from `src/bun/leadership.rs` to `src/council/node.rs`, because Sesame and Pickle sit below `bun` and need it too. `bun::leadership` re-exports it with `pub use`, so its callers didn't change.

The new lint works the other way round from the first. A second test in `src/bun/leadership.rs` reads every production file under `src/`, not just `src/bun/`, and fails on any `_linearizable(` outside a short allowlist. It matches the open bracket rather than `()`, so a call written as `CouncilNode::security_state_linearizable(&council)` is caught as well. Each allowlist entry names a file, how many such calls it holds and why. There are two: `src/council/node.rs` with five (the two read functions it defines and the three `ensure_linearizable` rounds underneath everything), and `src/council/backup.rs` with one, an export loop that tries again on its next tick. The count is exact, so a sixth in `node.rs` fails the test just as a call in a new file does. An allowlist keeps the exceptions in one place, where a reviewer sees them all at once, and the count stops an entry from quietly covering more than it was written for. `a_settled_leader_prepares_begins_and_finalises_a_ca_rotation_after_a_missed_heartbeat_round` puts a whole rotation through the lagging-heartbeat harness. It prepares, signs the CSR with a root key only the test holds, then begins and finalises. Before the fix, prepare got the 503.

A review found that both lints had been skipping code. Each stops reading a file at its inline test module, which it recognised as `#[cfg(test)]` followed by a line starting with `mod `. That also matches `mod tests;`, which only declares a test module kept in another file, and `src/bun/api.rs`, `src/bun/agent.rs`, `src/lib.rs` and the MCP and fuzz modules all have one partway down. Everything below it went unscanned. The scan now stops only when the `mod` line ends in `{`. A unit test writes a small file with one of each and checks that the scan reports the call after `mod tests;` but not the one inside `mod inline {`. Reading the skipped code found nothing new, but it does get read now.

#### A forward needs a deadline too

Forwarding fixed who answers, but not how long the follower waits for the answer ([#2055](https://github.com/reliaburger/reliaburger/issues/2055)). `forward_to_leader` called `send()` and then read the body with no timeout, and the cluster's HTTP client has no default one. A leader that accepts the connection and never answers, because its process has stalled or its replies are dropped, held every forwarded request for as long as the TCP connection lived. That's 17 call sites: job apply, the batch and array submissions, job runs, deploy cancel and the identity token routes. An app's stop, delete and release had their own copy of the same code, and so did the build runner's tracking request.

They now share one exchange in `src/bun/batch.rs`. `relay_leader_answer` sends the request and reads the leader's whole answer inside one `tokio::time::timeout`. Past `LEADER_FORWARD_TIMEOUT` it answers 504 and says the outcome is unknown, because the leader may still finish the request. The deadline is 60 seconds. That sounds long, but the leader's own work has to fit inside it. A job apply can bind images against an upstream registry, which gives up only after 20 seconds, and then make a council write, which gives up after 10. A merely slow leader should still get its real answer through.

A job apply is the exception. Its answer is an event stream that runs until the deployment settles, which can take minutes. Bounding the whole exchange would cut every long deployment off at 60 seconds. So `relay_leader_stream` bounds only `send()`, which resolves when the leader's status line and headers arrive. The body then streams through untouched. The app apply forward in `cluster_apply` already worked this way, with 5 seconds for the headers.

Even the headers can take a while. Before the leader starts the stream, it binds every image in the manifest against its upstream registry, one after another, and each bind can take 20 seconds. Then it proves it leads and writes the deployment to the council. Three slow registries put the headers past 60 seconds, so the follower would answer 504 while the leader went on and committed the apply. A review caught this before the change merged. Sending the headers before the binding would have turned every binding refusal (a bad reference, a registry that refuses) from a 400 or a 502 into an event inside a 200 stream, which changes what every client sees. So the follower budgets for the work instead. `job_apply_header_deadline` counts the manifest's distinct images, allows 20 seconds for each, adds the leadership proof and two council writes, and caps the total at 280 seconds, just under the five minutes `relish` itself waits. `a_forwarded_job_apply_waits_for_the_leader_to_bind_each_image` gives a fake leader three binds and a write to sit through before it answers, which is 70 seconds, and the follower has to wait for it.

`a_follower_answers_504_when_the_leader_never_answers`, in `src/bun/api/tests.rs`, binds a listener and never accepts from it. The kernel completes the TCP handshake and holds the request, so the follower's request goes out and nothing ever comes back. A batch submission, a job apply, a batch read and an app stop each have to answer 504. `a_forwarded_job_apply_streams_past_the_forward_timeout` is the other half. Its fake leader sends one event at once and the next one only after twice the forward timeout, and the follower has to relay both. Both tests run on a paused clock, so the 60 seconds cost nothing. And the leader forwards that already had deadlines kept them: upgrades, GitOps webhooks, test leases, node faults, summaries and the join-token routes.

### Definitions, runs and durable trigger identities

A template and a count describe work, but not why it runs. A manually submitted
cleanup, the same cleanup at 03:00 UTC, and a deployment migration need stable
run identities. Replaying the admission transaction after a lost response must
return the original run, rather than launch the command again.

#638 adds `JobDefinition` and `JobCatalog` to the existing
`TaskArrays` state machine. A definition fixes the template, task count and
trigger policies. Each admitted `RunRecord` captures a revision, the complete
definition's digest and its trigger. The execution snapshot remains in the
ordinary task-array record. Updating the reusable definition cannot rewrite
that snapshot or change an existing run's unknown-outcome policy. Count defaults
to one when the task policy is omitted.

`JobWrite` is an enum: its `Put` variant records a definition and optionally
starts a manual or deployment-hook run; `Fire` claims a scheduled occurrence.
Matching the enum forces each transaction to handle its own inputs. The store
prepares metadata on a candidate clone, validates execution capacity, and only
then allocates an ID and publishes both pieces. A refused transaction cannot
advance the definition revision without creating its promised run. A duplicate
manual or hook identity returns the existing run; changed work under the same
identity is refused. This deduplication lasts while the run is retained.

Cron identity uses the definition revision and UTC minute. The same transaction
advances the occurrence cursor and creates the run. With overlap forbidden,
it advances the cursor even when it deliberately skips a firing. The cursor
survives result pruning and definition updates, so neither a new leader nor a
backwards clock step can revive that occurrence. The initial missed-run policy
is explicitly `skip`; there is no catch-up queue. An `allow` overlap policy
still obeys the shared active-run bound.

The catalogue caps reusable definitions and retained run provenance, validates
its shape when deserialising, and bounds complete definition bytes, including
schedule text. Before checking the shared counter, the store computes whether
this exact write needs an ID. Replaying an accepted run or skipping an occurrence
still works when the counter has no IDs left.

"A candidate clone" used to mean a clone of the whole store, and that got
expensive (#2445). `TaskArrays` holds every retained array's chunk sets and
every deployment's whole config, up to 128 KiB each, so it can run to
megabytes. Admitting one manual job copied all of it three times inside one
Raft apply, on every council member, while every other write waited: once to
count the ids it needed, once in that preview's own capacity check, and once
more in the real apply. Now a read-only `admit_job(&self, ...)` makes every
check against borrowed state and a copy of the job catalogue alone, and returns
a `JobAdmission` enum saying what would happen. `apply_job` publishes it;
counting ids just matches on it. Capacity doesn't need a pruned copy either,
because pruning only ever removes finished runs, so the active count is the
same before and after. What pruning would do to the catalogue, it does to the
catalogue's copy, by asking `expired` the same question `prune` asks.

`&self` in that signature is the point. The borrow checker won't let a
function that takes `&self` change the store, so "the preview can't leak into
the real state" isn't a convention any more; it's checked. A test-only counter
in `copy_for_preview` pins the cost: `admitting_one_job_copies_the_store_at_most_once`
failed at 3 and now sees none. Deployment writes still try the whole
transaction on one candidate copy, which is what makes them atomic. One level
up, the state machine previews a deployment's apps on a staged copy of the
whole desired state, and commits a deployment's apps the same way. That copy
used to take everything; since #2435 the big collections of `DesiredState` are
shared copy-on-write, so the staged copy costs a few pointers plus the app maps
it writes ([chapter 2](02-finding-friends.md#all-or-nothing-without-copying-everything)
explains `Arc::make_mut`). The `relish
apply` stream that polls ten times a second now reads its one deployment
through `read_control` instead of copying the store, and so does the leader's
`settle`.

The public paths now use those transactions. TOML apply persists a deployment
intent, admits prerequisite hooks, and waits for accepted successful results.
A leader commits app publication and ordinary run admission together. The
standalone controller serialises app publication and cancellation through an
owned mutex guard, held by an independent worker even if the client drops its
event stream. Tokio's `OwnedMutexGuard` keeps an `Arc` reference to the mutex,
so a spawned task can hold it without borrowing a departed stack frame.

Standalone writes clone the checkpoint, preflight identities and progress
capacity, then publish private JSON with file and directory fsync. The JSON is
serialised once and the same bytes are sized, reserved for and written. Only durable
publication replaces the in-memory value. An I/O error fences later writes and
dispatch.

A timeout fences them too, and that case is harder. The write runs on a
blocking thread, so when its caller gives up after the write timeout the thread
carries on, and the run can reach the disk after the client has been told
"unavailable". The node can't tell whether it did, so it refuses every
admission and stops leading until it restarts. A test holds the real writer
after it has built its checkpoint and before it publishes (a `#[cfg(test)]`
barrier in the store), lets the caller's deadline pass, and checks that
admission returns 503 and nothing is dispatched. It then lets the write land,
restarts the node and retries with the same `Idempotency-Key`. The retry gets
the late write's run back, every task of it runs exactly once, and the next
new submission gets a fresh id. The `Idempotency-Key` is what makes "unavailable"
safe to retry: one durable run identity, whichever side of the timeout the
write landed on.

#### A, B, then A again

`relish apply` doesn't send an `Idempotency-Key`, so the leader makes up the
deployment's operation id. Until 0.3.6 that id was a hash of the manifest's
content, which made a retried apply safe for free: the same file gives the
same id, `DeployBegin` finds the deployment it already recorded, and nothing
runs twice. A client that timed out can send the file again without
wondering whether the first attempt landed.

It also made a rollback do nothing (#2637). Apply manifest A, then B, then A
again: the third apply hashes to the first one's id, and `DeployBegin` finds
A's settled receipt and answers "already done". The job keeps B's definition,
nothing runs, and nothing says why. An overnight agent session found it by
doing what people do: change a job, then change it back.

The content hash wasn't wrong; it answered a bigger question than the one it
was asked. "Have I seen this content?" isn't "is this a retry?". A retry is
the same content *with nothing in between*. So the id now comes from
`TaskArrays::deployment_identity`, which the leader reads under the same lock
the apply stream uses. It finds the newest retained deployment with the same
content. If no later deployment named one of its apps or jobs, this apply is
a retry, and it gets that deployment's id back. If one did, the earlier
deployment is stale and the apply is new: its id is a hash of the stale one's
id, so a retry of *this* apply finds it the same way. With nothing retained,
the content hash still does.

"Later" needed an order, and the receipts didn't have one: two applies in the
same second have the same `submitted_at_epoch_secs`. So `DeploymentRecord`
gained a `sequence`, one more than the highest retained one when the
deployment begins. It only has to order the receipts the store still holds,
so a trimmed history doesn't matter. Why not keep the content id and let
`DeployBegin` start a fresh run under it? Because the hook and job runs are
deduplicated by their `RunTrigger::Hook { operation_id }` too: the old id
would find A's old runs and hand those back. A new deployment needs a new
name.

Two cases keep the old answer on purpose. Applying the same file twice in a
row still runs nothing the second time, because a GitOps loop or a retrying
script does exactly that; `--rerun-jobs` is how you ask for a fresh run of
unchanged jobs. And a deployment of *other* workloads in between doesn't make
A stale. The tests in `job_deploy.rs` pin all of it:
`reapplying_an_earlier_manifest_after_another_starts_a_new_run`,
`a_retried_apply_names_the_same_deployment_and_admits_nothing` (a retry while
it runs, after it settles, and of the re-apply itself) and
`a_deployment_of_other_workloads_does_not_make_an_apply_run_again`.

An explicit `Idempotency-Key` is unchanged: the caller named the operation,
so the leader takes it at its word.

Compact initial ranges can expand into sparse progress; admission
reserves that representation before accepting work. Reopen validates the chunk
partition, counts and exact hook identities. Omitted metadata must never open
an app gate. Expired results are pruned before capacity preflight; otherwise the
last receipt could block the submission that would prune it.

Worker admission preserves encrypted templates. Execution decrypts with live
namespace keys in a blocking task, then injects indexed environment without
discarding the decrypted values. Decrypted configuration stays execution-local;
retained output follows the normal scoped capture contract.
A conservative launch marker is durable before start. On reopen an unfinished
marker becomes unknown. Known non-zero exits can retry; uncertain execution
requires a user decision tied to the exact grant fingerprint. Losing namespace
enforcement after launch is unknown too: retiring the process tree cannot prove
that external effects never occurred. The real-container test establishes a
running owner before removing its binding, then checks retirement and that
honest outcome. Bulk runs keep at-least-once replay on the same engine.

Singleton attempts retain successful head/tail output and forward stdout/stderr
under the logical name, namespace and stable `run-ID`. Physical executor slots
can't serve as log selectors because later jobs reuse them. A per-run reader
guard holds that generation while its follower drains. Cleanup closes new
readers, gives existing readers a bounded grace period, then cancels stalled
followers before reusing the slot. Rust's `Drop` releases the guard even when a
client disconnects. Reused process slots replace old capture files before
launch, giving checkpoint readers a new file identity; old bytes cannot become
another job's output. A tail snapshots complete-line offsets and file identity;
following resumes there instead of replaying those lines twice. Bounded CLI and
dashboard summaries show runs, schedules, accepted counts and rates. Detail is
an indexed worker query. Followers preserve the caller's credential for reads
and writes, so forwarding cannot expand a scoped user's authority.

The regressions exercise replay, immutable snapshots, cron rollback and overlap,
hooks across leadership changes, storage failure, malformed reopen, worker
restart, output identity and public endpoints. The release bumped the protocol
and state formats, so it needs matching binaries and a fresh cluster
([cluster compatibility](../releasing.md#cluster-compatibility)). Executor reuse, throughput
qualification and resident model workers remain separate issues; these semantics
don't establish 100m accepted successes/day.

The cron regression on a real three-node cluster was flaky for a while, and the
product wasn't to blame. The test fires a cron occurrence, moves leadership and
checks the new leader keeps the same run. It moved leadership with one
`trigger().elect()` on a follower, which is the trap chapter 14 describes. The
test called the election the moment the run appeared, which is exactly when the
leader writes the next entries for that run. So the campaign often started a few
milliseconds before the follower received the latest entry, and the leader and
the other follower refused a candidate with a shorter log. Its higher term still deposed the leader, but the next election
favours the longest log, so the old leader won it a second later and the test
waited 30 seconds for a handover that never came. Now the helper switches off
the old leader's elections (openraft's `runtime_config().elect(false)`) and has
the most up-to-date other voter campaign every 3 seconds until one of them
leads. Production deposition had the same flaw, and 0.2.1 gave it the same fix
(chapter 2, "Deposed is not replaced"). The test also registers its schedule early in a minute: the minute a
schedule lands in counts as already seen, so a request sent at 59 seconds could
miss the occurrence it was waiting for.

### Every bound the decoder checks, `apply` must keep

`TaskArrays` doesn't trust what it reads back. It deserialises through
`#[serde(try_from = "ArraysWire")]`, the same trick `IndexRangeSet` uses at the
start of this chapter, and the `TryFrom` refuses a store that's too big: too
many arrays, too many manifests, too many deployment receipts. That's the right
instinct for a Raft snapshot, which can come from another node or from a
backup. It has a sharp edge, though. The decoder's bounds only protect you if
`apply`, the one function that changes the state, never goes past them. If it
does, a node writes a snapshot that it and every other node refuses to read,
and a council node that restarts doesn't start at all.

That could happen three ways in 0.3.3 (#2365). Completed deployment receipts
were trimmed to 19 when a deployment began, never when one settled, so two
overlapping `relish apply` runs that settled in turn left 21 where the decoder
allowed 20. The decoder allowed 84 manifests, one namespace's worth of active
runs plus its finished ones, while admission let 96 run across namespaces. And
nothing counted arrays against the decoder's 2,048: a finite batch with one
long job keeps all its finished siblings, so 32 of them fill the store.

The fix names every number as a constant (`MAX_ARRAYS`, `MAX_MANIFESTS`,
`MAX_COMPLETED_DEPLOYMENTS`, `MAX_UNSETTLED_DEPLOYMENTS`) and uses the same
constant in the decoder and in `apply`. Settling now trims receipts too. A new
`check_room` refuses a registration that would leave more than `MAX_ARRAYS`
arrays or `MAX_MANIFESTS` manifests once pruning has run. It asks `expired`,
the function pruning itself uses, what a prune would drop, so it can refuse
before it changes anything. `MAX_MANIFESTS` is now what admission can really
reach: the 96 bulk slots plus the 24 finished units retention keeps.

One bound goes the other way. A cluster running 0.3.3 may already hold more
than 20 completed receipts. If the decoder stayed at 20, the fixed binary
couldn't open that cluster's snapshot either, and the operator would be
hand-editing `snapshot.redb`. So the decoder accepts up to
`MAX_DECODED_COMPLETED_DEPLOYMENTS`, 84, the most the old code could write, and
the next deployment trims the store back to 20. Loosening a decoder bound
doesn't change the format: everything that decoded before still decodes.

Three tests drive `apply` the way the state machine does and round-trip the
store through JSON after each step: `completed_receipts_stay_within_decoder_bound`,
`active_manifests_across_namespaces_stay_within_decoder_bound` and
`arrays_retained_by_running_batches_stay_within_decoder_bound`. Each failed
before the fix with "job state exceeds its capacity or clock bounds". The
generated lifecycle test now also begins and settles deployments and registers
manifests and finite batches, so its `Reopen` step checks the same invariant
over random sequences.

### A contract you can retry, and can't misspell

The run identities above were only half the story. The server read an
`Idempotency-Key` header on array admission and minted a random one when it was
missing. No `relish` command ever sent one. So the manual's advice, "reuse the
same key after a timeout", was advice nobody could follow: a person whose
`relish run --batch --count 16000000` timed out had no key to reuse, and a retry
admitted a second sixteen-million-task array. The mixed-profile manifest route
had no request identity at all.

The fix starts in the client. Every submitting command now chooses its key
before it sends anything and prints it on stderr, so a timeout leaves you
holding the one thing that makes the retry safe:

```rust
pub fn submission_key(
    explicit: Option<String>,
    err: &mut dyn std::io::Write,
) -> Result<String, RelishError> {
    let key = match explicit {
        Some(key) => { /* 1–128 printable ASCII bytes, or refuse */ key }
        None => format!("{:032x}", rand::random::<u128>()),
    };
    let _ = writeln!(
        err,
        "idempotency key {key}; if this submission times out, retry with --idempotency-key {key}"
    );
    Ok(key)
}
```

`&mut dyn std::io::Write` is a *trait object*: a mutable borrow of some value
that implements `Write`, with the concrete type chosen at run time through a
vtable, much like a Go interface value. Production passes `std::io::stderr()`;
the unit tests pass a `Vec<u8>`, which implements `Write` too, and then read
back what was "printed". `let _ =` discards the `Result` of the write on
purpose. Rust warns when you silently drop a `Result`, and a closed stderr is
no reason to refuse a submission, so we say so out loud.

Why stderr? Scripts parse `relish --output json batch submit` from stdout, and
the key line would break every one of them. Diagnostics already go to stderr,
and the key is exactly the kind of thing you want to see even when stdout is
piped into `jq`.

On the server, `TaskArrayWrite::RegisterManifest` gained a `request_id`. The
manifest's receipt already had a slot for `(request_id, digest)`, used by finite
job groups, so the store hashes the name, namespace and cohorts and looks for a
retained receipt with the same key. Same key and same digest returns the
original parent id; same key and a different digest is refused rather than
merged. The same check runs in `registration_ids`, which tells the leader how
many batch ids a write will consume: a replay consumes none, so a retry still
succeeds when the shared id counter has run dry.

The second gap was quieter. `ManifestCohort` looked like this:

```rust
pub struct ManifestCohort {
    pub name: String,
    #[serde(flatten)]
    pub spec: TaskArraySpec,
    pub template: JobSpec,
}
```

`#[serde(flatten)]` lets a person write `count` and `max_attempts` beside
`name` instead of in a nested table. It also switches off unknown-field
checking: serde can't combine `flatten` with `deny_unknown_fields`, because the
outer struct has to pass every key it doesn't recognise down to the inner one.
`TaskArraySpec` didn't deny unknown fields either. So `task_timeout = 30` (the
real name is `task_timeout_secs`) was silently ignored, the task got the
600-second default, and `relish batch submit --dry-run` cheerfully printed
"valid manifest".

We kept the flat format people already write and moved the strictness to a
private wire type:

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "CohortWire", into = "CohortWire")]
pub struct ManifestCohort { /* name, spec, template */ }

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CohortWire {
    name: String,
    count: u32,
    chunk_size: u32,
    // ... one field per TaskArraySpec field, with the same defaults
    template: JobSpec,
}
```

`from` and `into` tell serde to deserialise a `CohortWire` and convert it with
the `From` impl, and to convert back before serialising. The rest of the code
keeps using `cohort.spec`. Spelling the fields out twice is the price, and the
`From<ManifestCohort> for CohortWire` impl destructures `TaskArraySpec` without
a `..` rest pattern. Add a field to the spec and that line stops compiling until
the wire type carries it too, which is the cheapest drift check there is.
`TaskArraySpec` itself now has `deny_unknown_fields`, which covers the JSON
`tasks` object of a job definition as well.

### Policies for TOML jobs

A TOML job couldn't set any of this. `JobDefinition::from_spec` hard-coded four
attempts and no deadline (one attempt and 600 seconds for a hook), and cron
overlap was always `forbid`. A hung nightly job therefore ran for ever, and with
overlap forbidden it blocked every later night too.

`JobSpec` now has the manifest's field names: `max_attempts`,
`task_timeout_secs`, `overlap` and `replay_unknown`. The first three are
`Option`s, because "not set" has to mean "use today's default", which differs
between hooks and ordinary jobs. `from_spec` moves them out of the template:

```rust
tasks.task_timeout_secs = template
    .task_timeout_secs
    .take()
    .unwrap_or(if hook { 600 } else { 0 });
let replay_unknown = std::mem::take(&mut template.replay_unknown);
```

`Option::take` returns the value and leaves `None` behind; `std::mem::take`
does the same for any type with a `Default`, here leaving `false`. Both mutate
in place through a `&mut`, so the template that reaches the definition carries
no policy, and `validate_template` can refuse policy fields on array templates,
where they'd otherwise be silently shadowed by the array's own spec.
Validation reuses the array limits by building the definition and calling
`tasks.validate()`, so `relish lint` and the API refuse the same values. Hooks
still refuse `replay_unknown = true`, and `overlap` needs a `schedule`.

The hung-job test found the subtle part. A timed-out attempt in a run without
`replay_unknown` doesn't count as failed: Bun stops the command, but whatever it
was doing may have half happened, so the run waits for `relish batch replay`
like any other unknown outcome. That's the right default for a migration and
the wrong one for an idempotent cleanup, which is exactly what
`replay_unknown = true` is for. The test in `tests/suite/relish_cli.rs` drives
the compiled `relish` binary against an in-process node with the real executor and checks both: a repeatable
job fails after one second, and a conservative one stops its command and
reports an unknown owner.

### The cron dialect

People copy schedules from Kubernetes CronJobs, so the parser now reads them
the same way. Three differences went away. `5/15` meant "minute 5 only"; it now
means 5, 20, 35 and 50, as in the `robfig/cron` parser Kubernetes uses. A day
field written `*/2` restricted the values but also switched on the old
"day-of-month OR day-of-week" rule; now any field starting with `*` counts as
unrestricted for that rule. And month and weekday names plus the `@hourly` to
`@yearly` macros work, while `@reboot` and `@every` are refused with an error
that lists what is supported. Each parsed field records whether it started with
a star, instead of a separate "any" case, so matching is one set lookup.

### A recovery probe a user can run

`scripts/demo/verify-job-recovery.py` crashes a qualification Bun mid-run and
checks the replacement finishes. Its last step posted a stale control message to
`/v1/batch/array/sync`, a node-to-node route only the system principal may call,
using the ordinary token the manual told people to set. It could only ever get a
403. Nobody had recorded a real run, which is how it survived.

There's no user-visible way to send a stale control version, by design. So the
probe now checks what a user can see after recovery (no worker reports a
refusal, no owner is left unknown) and leaves the fence itself to
`task_array_recovery::stale_control_cannot_delete_ledgers_after_a_restart`,
which runs in the portable suite. A CI test reads the system-only routes out of
`src/bun/authz.rs` and fails if the probe ever names one again.

### Network policy for jobs

Jobs are the 0.2.0 headline workload, and for most of the release they couldn't say where they were allowed to connect. An app could carry `[egress] allow = [...]` and `[firewall] allow_from = [...]`; a `JobSpec` had neither, so a million crawler tasks ran with the network wide open. Decision D26 gave jobs both, with the same types and the same validation as apps (`validate_network_policy` now checks either kind: every egress entry parses without a DNS lookup, every `allow_from` source is `app` or `namespace/app`).

Programming them was the interesting part, because a job runs in two different places. (There was a third, a job the agent ran directly through the app's create → program → start path, until the old batch engine was retired; see "Retiring the batch engine from Chapter 12" below.)

A fresh task attempt holds a `NamespaceLease` from the delegated runtime. The lease grew two methods: `enforce_egress` programs the task cgroup after the runtime's `create` and before `start`, before the process exists ("When the cgroup wasn't there", below, has the catch), and `publish_address` records that the task's container address belongs to the job's namespace on every port, with its `allow_from`. Both are undone in `retired()`, which only runs once the runtime has proven the attempt gone. A name that doesn't resolve within five seconds refuses the attempt. Apps start deny-all and let the re-resolver fill in the allowlist later; a short task has no later, so refusing is the honest answer.

A reusable executor is the subtle one. Its commands all land in the executor's `task` cgroup, so the allowlist goes there once, when the executor starts. That only works if every command the executor runs wants the same allowlist, and the executor key already hashes the whole template minus the fields that may vary per command. `egress` and `firewall` aren't on that list, so two templates with different policies get different keys and never share a container. `tasks_with_different_egress_never_share_an_executor` pins it.

The agent's kernel reconciliation has to know about all of this, or its sweep would scrub a task's allowlist as an orphan and its reconcile would forget a task's address. So the agent owns a small `DelegatedNetwork` that the runtimes write into: the task cgroups holding an allowlist, and the task addresses with their owners. A runtime claims a cgroup *before* writing it, and the sweep reads the claims *after* reading the kernel, so anything the kernel showed is already claimed. An `AtomicBool` change flag makes the agent's next tick reconcile when a task's address appears, which is how a job's `allow_from` grant reaches the kernel.

A node that can't enforce either refuses the whole array at admission instead of failing every attempt, and `runtime = "process"` refuses both: a host task shares the node's network and runs as root, so an allowlist or a grant there would promise a boundary the task can step out of. `job_egress_allowlist_is_enforced` runs a task lease in the Lima VM.

### A job as the source

That gave a job a way to be reached. It didn't give it a way to be *named*. Say the `vault` namespace runs a secrets service, and the nightly report job in `reports` needs it. You'd write `allow_from = ["reports/nightly"]` on the service, and the kernel would refuse the job anyway (#737).

Here's why. `firewall_map` keys a grant on `(source cgroup, destination)`, and the agent fills in the source half from the cgroups of running app instances. A task isn't an app instance. It runs in a cgroup of its own under `/reliaburger/reports/`, and gets its namespace from that ancestor's binding, so the hook knows it belongs to `reports`. But the agent has no idea which job owns the cgroup, and there's nothing to key a grant on. Worse, tasks come and go thousands of times a minute. A grant that waited for the agent's next tick to notice each new task would race every short task's first `connect()`, and lose.

So we turned it round: grant the job, then tell the kernel which cgroups belong to it. A new map, `cgroup_source_map`, binds a task's cgroup to its *run identity*, a hash of `namespace/job`. The task's `NamespaceLease` writes it with `bind_source`, after `create` and before `start`, right next to the egress allowlist. On the agent side, `resolve_job_source_rules` writes one grant per cross-namespace name in every `allow_from`, keyed on the identity instead of a cgroup:

```rust
pub fn resolve_job_source_rules(
    destinations: &[IsolatedDestination<'_>],
) -> Vec<ResolvedFirewallRule> {
    let mut rules = Vec::new();
    for destination in destinations {
        for source in destination.allow_from.unwrap_or_default() {
            let Some((namespace, job)) = source.split_once('/') else {
                continue;
            };
            if namespace == destination.namespace {
                continue;
            }
            rules.push(ResolvedFirewallRule {
                key: FirewallKey::from_source(
                    KernelIdentity::of_source(namespace, job),
                    destination.identity,
                ),
                action: FIREWALL_ALLOW,
            });
        }
    }
    rules
}
```

`allow_from` is an `Option<&[String]>`, and `unwrap_or_default()` turns `None` into an empty slice (a `&[T]` has a `Default`, the empty one), so a destination without `allow_from` just loops zero times. The let-else (Chapter 2) skips a bare name: one with no `/` lives in the destination's own namespace, which isolation never refuses, so it needs no grant.

The grant doesn't care whether any task of the job exists. It's sitting in the map before the first one starts, and a task only has to be bound to match it. Nobody waits for a tick.

The key has a field for each sort of source, a cgroup or a job's identity, and only one is ever filled in. (At first they shared one `u64`, and the identity had 32 bits. [Chapter 3](03-talking-to-each-other.md#thirty-two-bits-arent-a-name) tells how that went.) In the hook, the change is one extra lookup, taken only when the exact grant misses:

```c
struct firewall_value *fw = bpf_map_lookup_elem(&firewall_map, &fw_key);
if (!fw) {
    struct identity *source = bpf_map_lookup_elem(&cgroup_source_map, &cg);
    if (source) {
        fw_key.src_cgroup_id = 0;
        fw_key.src = *source;
        fw = bpf_map_lookup_elem(&firewall_map, &fw_key);
    }
}
```

None of this widens what an app may receive. The binding only adds grants: a task's namespace still comes from its ancestor, and only the task runtime ever binds a cgroup, so no app cgroup can match an identity key. Startup clears the whole map, because a stale binding can only refuse traffic, never open it.

Reusable executors needed one more change. An executor's commands all land in its `task` cgroup, and executors with the same template were shared between jobs. Bind that cgroup to one job and the next job's commands would borrow its grants. So `ExecutorKey::for_job` folds the job's name into the key, and two jobs never share an executor. `tasks_of_different_jobs_never_share_an_executor` pins it. The forward-path table needed nothing new: a task's address now answers to its job's name there too, so a source the hooks admit isn't then dropped between veths.

`allow_from_can_name_a_delegated_job_as_its_source` runs it in the VM: two task cgroups in one namespace, one bound to the named job and one to another, plus an app cgroup in the same namespace. Only the named job's task gets through.

### When the cgroup wasn't there

The 0.2.1 soak stopped at its first step. Every job in a fresh runc container failed to launch, on every node, with `task cgroup identity is unavailable` (#1021). Reused executors and host jobs were fine.

`bind_source` needs the task cgroup's id, which is its directory's inode, so it `stat`s `/sys/fs/cgroup/reliaburger/<namespace>/executor-<prefix>/<slot>`. The directory didn't exist. We'd written "after `runc create`, while runc holds the process", but Reliaburger's runc adapter doesn't call `runc create` at all. Its `create` claims the instance, reserves the network and stages the bundle. The container only comes into being in `start`, which runs `runc run`, and that's when runc makes the cgroup. By then the process is already in it, so there's nothing left to bind *before* it runs.

The egress allowlist had the same lookup, and the same bug, since jobs got egress in 0.2.0. Nobody noticed because `enforce_egress` returns early for an empty allowlist, and no test ran a fresh runc task that had one. `bind_source` runs for every named job, so #737 turned a latent bug into one that stopped every fresh runc job.

Apps hit this long ago, and the fix is the one they use: make the directory before the runtime does. runc joins an existing `cgroupsPath` untouched, so the inode we bind is the one the task's process lands in. The runner now creates the leaf right after `create`, then programs the allowlist and binds the job:

```rust
tokio::fs::create_dir_all(&cgroup).await.map_err(failed)?;
lease
    .enforce_egress(&cgroup, egress_allow(template))
    .await
    .map_err(failed)?;
```

`map_err(failed)` turns the `std::io::Error` into the runtime's `GrillError` with the closure defined just above, and `?` returns it, so a cgroup we can't make refuses the attempt before anything runs. runc removes the cgroup of a container it ran. An attempt that stops before `start` never gets that far, so once it retires the runner removes the leaf itself; `remove_dir` only succeeds on an empty cgroup, which is the only kind we want gone.

`runc_fresh_named_job_task_is_bound_to_its_job_and_egress_before_it_runs` runs a named job with an allowlist in a fresh runc container: the task reaches the listed host port and is refused the unlisted one, and while a second task sleeps, its cgroup answers to the job's run identity. Before the fix it failed exactly as the soak did. The comment that said "runc holds it at create" described a call our adapter has never made: it has always driven containers with `runc run`. Now a test checks what the comment only claimed.

### Where the bytes went

The October qualification rig lost about 82 bytes of free disk for every task it accepted, five times the plan's budget, and got none of it back between runs. At the target rate that's several gigabytes a day, and when a worker's storage fails it stops taking work until someone repairs it. So "a million jobs" quietly meant "a million jobs, then a full disk". Nobody had broken the number down, so that's where we started: a unit test that pushes a million outcomes through the real ledger and its index and prints each file's allocated size.

The answer was embarrassing. The ledger, the thing we'd agonised over, was 22 bytes a task, exactly as designed. The redb index beside it, there only so `relish batch results` can page by task index, was 87. A B-tree keyed by a 32-bit integer pays for page headers, per-entry offsets, half-empty leaves after splits, a second table for failures and copy-on-write pages between commits. That's a fine price for a general-purpose database. It's a silly price for keys that are the numbers 0 to 999,999.

Task indexes are dense, so we threw the B-tree out and gave each task a fixed slot: byte `index * 24` of one file holds its 22-byte record plus a 16-bit check. A page of 4,096 indexes, the most a detail request ever examines, is one contiguous read, and filtering failures inside it needs no second table. A worker that ran a third of an array writes a third of the slots; the rest stay *holes* in a sparse file and cost nothing on ext4, XFS or APFS. The index reads and writes at explicit offsets:

```rust
use std::os::unix::fs::FileExt;

self.file.write_all_at(&slot(raw), offset)?;
```

`write_all_at` isn't a method of `File` itself. It belongs to the `FileExt` *trait*, which the standard library implements for `File` only on Unix, and a trait's methods are in scope only once you `use` the trait. That's how Rust adds platform-specific methods without a `#[cfg]` on every call: Windows code simply has no `write_all_at` to call. Positional reads and writes (`pread` and `pwrite` underneath) also take `&self`, not `&mut self`, because they don't move a shared file cursor. The API readers and the ledger writer share one `Arc<TaskResultIndex>`, and the borrow checker is happy for them to.

A million tasks now cost 22.4 bytes of ledger and 25.0 of index on APFS, about 45 MiB. That still isn't the plan's 16 MiB per million (the ledger alone is over it), so we recorded the measured bound instead, 50 bytes a task (some headroom for filesystem block rounding), and `make bench-task-arrays` fails above it.

That headroom isn't decoration, as the unit test found out a day later. It had also asserted at most 23 allocated bytes a task for the ledger, and it failed about one run in twenty on a Mac (#717). Nothing in the file had changed. Its logical length was 22,079,408 bytes every single time: the 8-byte magic, 245 block headers and a million 22-byte records. What changed was the allocation. APFS keeps up to about 1 MiB allocated past the end of a file that grows by fsynced appends, and how much it keeps varies from run to run, from 8 KiB to 1,000 KiB in forty runs of the same test. Write the same records as one big block and the slack disappears, which is why the test keeps production-sized 4,096-record blocks: a worker's disk pays that slack too. So the test now checks the two things it can know exactly, the logical length of each file to the byte, and leaves allocated bytes to the one bound that allows for the filesystem's choices, 50 a task for the pair. The worst of those forty runs was 47.6.

### What a finished run still needs

Fifty bytes a task was an honest number, but it wasn't the plan's sixteen, and it bugged us (#739). So we asked a different question: what does a run need once it's *over*?

While a run is active the ledger earns every byte. It's how a restarted worker knows which tasks already finished, and its group commit is what lets a chunk report only durable results. The live index beside it gets rewritten in place, so it carries a check to catch a slot torn by a crash. Once the leader marks the run terminal, none of that applies. No chunk will ever start again, so nothing replays the ledger, and nothing writes the index. What readers still ask for is `relish batch results` (outcome, attempts, exit code, run time) and `relish batch logs`, which finds a failure's output by its task index and grant attempt. The leader also merges rows from several workers by grant attempt, so that has to stay.

So a worker now *compacts* a finished run. It writes those fields into a third file, `results`, with one 14-byte slot per task:

```text
slot = outcome: u8, attempts: u8, exit_code: i32, run_ms: u32, grant_attempt: u32
```

The slot leaves out three things the live slot carries. The task index goes, because the slot's position already says it. The check goes, because this file is written once, fsynced and renamed into place, so no crash can leave half a slot in it. And the grant attempt shrinks from 64 bits to 32. A chunk's attempt only goes up when a node loss puts it back in the queue, and four billion requeues of one chunk would take a while. If it ever happens anyway, compaction refuses, keeps the ledger and says why, rather than quietly writing the wrong number. Once `results` is durable, the worker deletes the ledger, the live index and the launch fences (`grants.fence` and the `started-*` markers), which only guard a run that can still start chunks. Failure output stays.

The order is what makes it safe to crash at any point. The temporary file is thrown away if the worker dies while writing it, and the ledger is still there to start again from. Once the rename lands, `results` is complete, and the next try only deletes what's left over. The ledger is the source, not the live index: a crash between the ledger's fsync and the index's can leave a record in one and not the other, and compaction mustn't lose it.

Two details took a second look. First, *when* is "finished"? The leader's sync lists every array it keeps, and among them the ones still running. An array that's kept but not running is terminal, and terminal is final in the Raft state. The worker cancels the run, but its chunks may still be writing their last records, so it waits for the ledger's group-commit writer to close. The writer closes only when every `LedgerHandle` is gone, the run's and every chunk's, and `JoinHandle::is_finished` asks without waiting, so a sync never blocks on a slow chunk. Second, a reader racing compaction mustn't re-create what it deleted. The live index used to open with `create(true)`; the read path now opens files read-only. A reader that opened the old index just before the unlink keeps reading it: on Unix an unlinked file lives on until its last descriptor closes.

A million finished tasks now cost 14.0 to 14.4 bytes each on APFS, about 13.5 MiB, under the plan's 16 MiB per million. The unit test asserts the logical length to the byte, `tasks * 14`, and the allocated size against `STORAGE_BYTES_PER_TASK`, now 16. An active run still pays about 47, and `ACTIVE_STORAGE_BYTES_PER_TASK` keeps the old bound of 50. We didn't shrink the ledger itself. It's the price of crash-safe, group-committed progress, and a worker pays it only for runs in flight.

Bytes per task only matter if they eventually go away. Workers already deleted a run's directory once the leader stopped listing it, but the leader only forgot a finished run when someone *submitted* something: pruning lived in the registration path. An idle cluster, or one running the same long array all day, kept everything. The fix is a new replicated write:

```rust
Prune { now_epoch_secs: u64, retention_secs: u64 },
```

The leader's one-second tick asks the store whether anything has expired (a read, so an idle cluster writes nothing) and, if it has, writes `Prune`. The clock and the window travel *inside* the write, like every other timestamp in this state machine, so every replica that applies it drops exactly the same runs. A follower reading its own clock could disagree with the leader by a few seconds and end up with different state, which in a replicated log is a bug, not a rounding error.

Failed tasks were the other leak. Each kept its output in its own fsynced file, so an array with a typo in its command wrote a million files and a million fsyncs. Now each chunk grant gets one append-only segment, a whole batch of outputs costs one fsync, and only the first 16 failures per chunk keep their output. The ledger still records every failure's exit code. Past the sixteenth, `relish batch logs` answers `410 Gone` with "its output wasn't kept", because silently returning nothing would look like a task that printed nothing.

Last, task data now counts toward disk pressure. Past a quarter of the filesystem, or with less than a gibibyte free, a worker finishes and reports what it holds but advertises no free slots, so it stops attracting grants before it fails rather than after. Our first version said "95% full", the council's resignation threshold, and promptly stopped every job test on a laptop with 28 GiB free on a 926 GiB disk. On a big disk 5% is millions of tasks of headroom, so the floor is absolute. And `[logs]` and `[metrics]` finally ship size caps (2 GiB and 1 GiB) instead of "unlimited", with `0` kept as a deliberate opt-out. Bun refuses a cap bigger than the filesystem, since that's just "unlimited" in a costume.

How does a worker know how much task data it holds? At first, by walking it:
a recursive `read_dir` and one `stat` per file, under the task-array directory
and the audit log, on every leader sync (#2446). That's once a second, while the
node holds its single sync claim. A run of 65,536 one-task chunks that mostly
fail keeps one output segment per chunk, and with a cold dentry cache that walk
can outlast the leader's three-second timeout, after which the next call is
refused as busy and the healthy node looks dead.

The fix splits the check in two. The free-space floor is one `statvfs`, cheap
enough for every sync. The byte count is cached on the executor in a small
`TaskDataSize` behind a tokio `Mutex`: the first sync measures it under the
claim, so a full node never takes a grant unmeasured, and after that a sync
uses the last number and, once it's 30 seconds old, spawns one background walk
on the blocking pool to replace it. A `refreshing` flag keeps it to one walk at
a time, so a disk that hangs costs one thread, the same promise the sync claim
makes. The price is that a node may take up to 30 seconds and a sync to notice
its own data passing the quarter. `a_sync_does_not_walk_the_task_data_tree`
counts walks across ten syncs over a thousand files (ten before, one now), and
`a_node_over_its_task_data_limit_stops_offering_slots_within_one_refresh` uses a
test-only byte offset to push a node over its limit and watches its slots go to
zero.

The walk itself is a closure the executor hands to `spawn_blocking`, returned
as `impl FnOnce() -> u64 + Send + 'static`, the same return-position `impl
Trait` Chapter 7 used for a predicate. The new part is `'static`: the closure
must own everything it captures (cloned paths and `Arc`s), because it runs on
another thread and may outlive the sync that started it.

### Thirty flushes for one echo

`integration::job_runs_to_completion` applies a job that runs `/bin/echo` and
waits three seconds for it to stop. Alone it needs about a quarter of one. On
11 October it missed the three seconds in a `make test` beside four other
builds, and passed straight afterwards (#809). The three seconds dated from
when the agent ran a job itself. Since then a job takes the common lifecycle,
and nobody had asked what that costs.

So we timed it. A temporary probe in the leader's tick and the node's sync
gave the steps, and a small C library loaded with `DYLD_INSERT_LIBRARIES`
counted every `fcntl(F_FULLFSYNC)` the test process made, with its path and
duration. One echo took about 40 of them, one after another: the apply, the
settlement, the grant, the node's control fence and grant files, the ledger
and its index, the output segment and the result, each a file and then its
directory. On macOS each is a whole-device flush. With 32 copies of the
test, 100 busy loops and twelve loops flushing 1 MiB at a time on a 12-core
Mac (load average about 90), the flushes took 10 to 45 ms each, and a create
or rename queued behind other processes' flushes could take 500 ms. No single
step was slow. All of them were, a little, and in a row: 64 of 128 runs
missed the three seconds.

Ten of them were waste. Every sync, and the leader syncs each node every
tick, fsynced the task directory's parent so the directory's own entry was
durable before the fence could be. That entry only changes when the directory
is created. Now the node flushes it once per process (a previous process may
have crashed before its flush) and again only if the directory had to be
made:

```rust
if !existed || !root_durable.load(Ordering::Acquire) {
    std::fs::File::open(parent)?.sync_all()?;
    syncs.fetch_add(1, Ordering::Relaxed);
    root_durable.store(true, Ordering::Release);
}
```

`root_durable` is an `Arc<AtomicBool>`, because this runs inside
`spawn_blocking`, on another thread, after the closure has taken (`move`d) its
own handle. The `Ordering` arguments say what other memory the flag
publishes. `Release` on the store and `Acquire` on the load mean a thread that
sees `true` also sees everything written before the store, here the finished
flush; `Relaxed` on the counter promises nothing beyond the count itself, and
a count is all the test reads. An idle tick now flushes nothing, on every
node, every second. The test
`a_sync_flushes_the_disk_only_when_the_fence_changes` counts them: three for a
new fence, none to repeat it, two for the next one, three again when the
directory disappears underneath.

It didn't fix the test, and the numbers said so before we tried. With the
flush gone, the same load gave the same median: the per-tick flush ran while
the leader was waiting for something else. The rest of the path is the
design. Each step is made durable before the next one may act on it, and
that is what lets a node crash anywhere without a task running twice or an
outcome getting lost. So the wait changed instead. Job tests now share
`JOB_COMPLETION_WAIT`, thirty seconds, the bound a real Bun already gets, and
on a miss the harness names the state the job was stuck in. A job that never
runs (one on a disk with less than a gibibyte free, say) still fails. Under
the same load, 128 of 128 runs passed, the slowest whole run in 13.3 s.

### A fence that moves every tick

"An idle tick now flushes nothing" was true, and it was the wrong case to fix.
A busy tick isn't idle. The control fence holds the newest control version the
node has acted on: the recovery epoch, the leader's term and the council's
applied log index. Every tick that changes anything commits one Raft entry, so
under load the index moves on every tick and the fence changes on nearly every
sync. The hung-worker test (above, in "Dispatch at scale") had already had its
bar lowered because the healthy node's syncs were slow on a busy Mac (#745).

Each change replaced the file the usual safe way: write `control.tmp`,
flush it, rename it over `control.json`, flush the directory. That's two
`F_FULLFSYNC`s, plus a create and a rename that, as the previous section found,
queue behind every other process's flushes. We measured it with a throwaway
test that syncs one node 200 times, the index one higher each time, on the
same 10-core Mac. Idle, a sync took 10 to 13 ms at the median. With 40 busy
loops and four loops each writing 1 MiB and calling `F_FULLFSYNC` (load
average 90 to 200, sibling builds included), the median was 50 to 61 ms, the
99th percentile 90 to 124 ms, and one sync took 1.08 s.

Could the node skip the flush? The fence is there so that a delayed sync built
from an older snapshot can't undo something the node already did. The worst
case is deletion: a sync's list of known arrays tells the node which array
directories to delete, and an older list doesn't name newer arrays. That has
to hold across a restart too, which is what
`task_array_recovery::stale_control_cannot_delete_ledgers_after_a_restart`
checks. Keeping the index in memory and persisting only epoch and term changes
would probably be safe, because the leader waits for each node's answer, or
gives up on it, before calling that node again. But "probably", resting on how another component happens to behave
today, is exactly the kind of argument a fence exists to avoid. So every new
version still reaches stable storage before the node acts on it. What changed
is how it gets there.

`control.fence` is a file with two slots, one at offset 0 and one at 512, so
each sits in its own disk sector. A slot is a magic number, a generation that
counts the writes, the payload's length, the payload (here the three `u64`s)
and a CRC32 of the rest. A new version overwrites, in place, the slot that
*doesn't* hold the current one, and flushes once. This is `rewrite_slot` in
`src/bun/fence_file.rs`, which the control fence shares with the grant fences
we'll meet in a moment:

```rust
file.seek(SeekFrom::Start((1 - current.slot) * current.stride))?;
file.write_all(slot)?;
file.sync_data()
```

No create, no rename and no directory flush, because the file's size and its
directory entry don't change. `sync_data` is `fdatasync` on Linux, which skips
the timestamps, and `F_FULLFSYNC` on macOS, just like `sync_all`.

Why is that still safe? A crash during the write can tear the slot being
written, and the CRC then rejects it. The other slot still holds the previous
version, which was flushed before the node acted on it. The torn one was never
acted on: the sync carries on only after `sync_data` returns. Reading takes
the valid slot with the higher generation, and the next write goes into whichever slot
isn't current, so a torn slot is the first to be overwritten. The file only
appears through the old write, flush and rename dance, once, when it's
created, so there's never a half-written fence file. And a fence with *no*
valid slot is an error, not "no fence": reading it as version zero would let
any delayed sync through. The node refuses every sync until someone looks at
the disk, exactly as it did with an unreadable `control.json`.

Reading a slot is a nice small example of `Option` and `?` together:

```rust
fn decode<'a>(magic: &[u8; 4], slot: &'a [u8]) -> Option<(u64, &'a [u8])> {
    let generation = u64::from_le_bytes(slot.get(4..12)?.try_into().ok()?);
    let length = u32::from_le_bytes(slot.get(12..HEADER_LEN)?.try_into().ok()?);
    let end = HEADER_LEN.checked_add(usize::try_from(length).ok()?)?;
    let crc = u32::from_le_bytes(slot.get(end..end + CHECK_LEN)?.try_into().ok()?);
    if slot.get(..4)? != magic || crc32fast::hash(slot.get(..end)?) != crc {
        return None;
    }
    Some((generation, slot.get(HEADER_LEN..end)?))
}
```

`slot.get(range)` returns an `Option<&[u8]>` instead of panicking when the
range runs off the end, and `?` on an `Option` returns `None` from the
enclosing function. `try_into()` turns a slice into a fixed-size array
(`[u8; 8]`), which is what `u64::from_le_bytes` takes; it fails only when the
lengths differ, and `.ok()` turns that `Result` into an `Option` so `?` can
use it. A torn length can't send the read off the end either: the payload's
end comes from `checked_add`, and `get` refuses a range past the slot. No
`unwrap`, and no way for a damaged slot to panic. The `'a` says the payload
handed back borrows from `slot`, the caller's bytes, so decoding copies
nothing; the caller copies the one payload it keeps.

One detail came from the hung-worker test. It hangs a worker by swapping the
fence for a FIFO with no writer. A sync that read the real fence just before
the swap would now open the path to write, and opening a FIFO for writing
blocks until a reader turns up, which in that test is never. So the write
opens with `O_NONBLOCK` (through `custom_flags`, from the `OpenOptionsExt`
trait we met in Chapter 10). For a regular file that flag does nothing; for a
FIFO the open fails at once with `ENXIO` and the sync answers with a refusal.
`writing_a_fence_swapped_for_a_fifo_fails_instead_of_blocking` pins it.

The tests pin the rest. `a_sync_flushes_the_disk_only_when_the_fence_changes`
now counts three flushes for a new fence file, none to repeat a version and
one for the next. `a_moving_fence_is_rewritten_in_place_without_a_rename`
advances the fence 49 times and checks that the file's inode never changes
(no rename) and that it cost exactly 49 flushes, then restarts the node and
checks that it refuses version 49 and accepts 50.
`a_torn_fence_slot_falls_back_to_the_last_acknowledged_version` damages the
newest slot by hand and checks that the node falls back to the previous
version, still refuses anything older, and overwrites the torn slot rather
than the good one. `a_fence_with_no_valid_slot_refuses_every_sync` damages
both.

Under the same load, the same 200 syncs took 15 to 19 ms at the median, 26
to 62 ms at the 99th percentile, and at most 100 ms. That's about a third of
the time, and the second-long outlier is gone. Idle, nothing changed (about
12 ms): one `F_FULLFSYNC` is the floor for a fence that moves, and we've kept
it on purpose.

#### Grants too

The control fence wasn't the only file that moved every tick. Each array's
directory holds a grant fence: the highest attempt the node has accepted for
each chunk it was granted. When the leader takes a chunk back and grants it
again, the attempt goes up, and the fence makes sure that a delayed sync
naming the older attempt can't start that one again, across a restart too.
It changes on every new grant, and under load the leader hands out chunks
every tick. It was `grants.json`, written by the same replace-and-rename
routine the control fence had just stopped using: two `F_FULLFSYNC`s, a
create and a rename per grant (#902).

The control fence's file couldn't simply be copied. Its payload is always 24
bytes; the grant fence is a map that grows by one entry per chunk, 12 bytes
each (a `u32` chunk and a `u64` attempt). So we pulled the two-slot logic out
into `src/bun/fence_file.rs`, which knows nothing about what it stores, and
left two small wrappers: `control_fence.rs` encodes a `ControlVersion`,
`grant_fence.rs` the map. That's where the generation came from. The control
fence could pick the newer slot by comparing versions, but two grant maps
have no natural order, so every slot now carries a write counter and the
higher one wins.

A growing payload needs room. Each file has a stride, a power of two of at
least 512 bytes: slot 0 sits at offset 0, slot 1 at the stride, and the file
is two strides long. When a payload no longer fits, the write falls back to
the safe route once: a new file whose slots have at least twice the room the
slot needs (rounded up to a power of two), written beside the old one, flushed, renamed into place, its directory
flushed. That's two flushes per doubling, so a node granted 200 chunks of one
array pays it at the first grant and at the 42nd and 170th, and one flush for
each of the other 197. The rename keeps the old guarantee: the old file stays
whole until the new one replaces it.

The node keeps the slot position in memory, in the run's `grant_fence` field,
next to the map it mirrors. It reads the file once, when it opens the run,
and from then on each new grant writes the other slot and stores the new
position. A write that fails marks the run failed for good, as before, so a
stale position is never written through. Compaction (#739) deletes
`grants.fence` (and a leftover `grants.tmp`) with the other launch fences, and
`a_finished_run_keeps_only_its_compact_results` still checks that only
`output` and `results` remain.

Tests first, as always. `a_new_grant_rewrites_the_grant_fence_in_place_with_one_flush`
grants 30 chunks one sync at a time and checks the file's inode and size never
change and that the 29 grants after the first cost exactly 29 flushes (the
first costs two, the file and its directory, counted by the new
`TaskArrayNode::grant_syncs`). Then it restarts the node and sends a stale
attempt, which the node raises to the newest one. `a_torn_grant_fence_slot_falls_back_to_the_last_acknowledged_grants`
tears the newest slot, restarts, and checks that the node falls back to the
previous attempt rather than forgetting the chunk, and that the next grant
overwrites the torn slot. `a_grant_fence_with_no_valid_slot_refuses_its_run`
damages both slots: the run is refused and starts nothing.
`fence_file`'s own tests cover a payload outgrowing its slot (a new file, two
flushes, then in place again), a fence of the wrong kind, and the FIFO.

That still left the map growing (#2429). Entries were only ever added, so the
fence held every chunk the node had been granted, and each new grant rewrote
all of it. A 65,536-chunk array on one node ends with a 768 KiB fence, and
summed over a run that's well over a gibibyte written to record sixteen new
entries a tick. Now, when a sync brings a new grant, the node first drops every
entry the leader's request no longer lists. Is that safe? A chunk leaves the
list when the leader retires it or takes it back. Only a stale leader could
name its old attempt again, and the control fence has refused any request older
than the one the node last accepted before `reconcile` runs. A current leader
never re-grants a retired chunk, and one it takes back comes back at a higher
attempt. The file layout doesn't change, it just holds fewer entries, so this is
no format change. `a_retired_chunk_leaves_the_grant_fence` retires four of
eight one-task chunks and reads back a fence of four, and
`a_restart_after_chunks_retire_still_refuses_an_older_attempt` restarts the
node and checks a stale attempt of a held chunk still runs at the newer one.

The same throwaway measurement, rewritten for grants: one node, 200 syncs,
each granting one more chunk of one array whose tasks never finish (so the
ledger stays quiet and the grant fence is the only flush). With the 40 busy
loops and four flushing loops (load average 50 to 80), interleaving old and
new builds four times each, the old code took 38 to 39 ms per sync at the
median, 52 to 60 ms at the 99th percentile and at most 68 ms. The new code
took 15 to 16 ms at the median, 25 to 29 ms at the 99th percentile and at most
53 ms. That's 203 flushes for 200 grants instead of 400.

### Fair shares: one tenant can't starve the rest

The whitepaper promises that one team can't starve the cluster. For apps that
was true: namespace quotas stop the placement pass. For jobs it wasn't. Every
namespace shared one cap of 64 active runs and 256 job definitions, and quotas
never looked at jobs at all. Sixty-four long arrays in one namespace blocked
everyone's cron jobs and deployment hooks. A refused cron fire left a line on
stderr and nothing else. And a daily `relish run --batch render-$DATE` broke on
day 257, because every name made a definition that lived for ever. Issue #679
fixed all four, following decisions D20 to D22.

Where should a job quota bite? Jobs never enter the app placement pass; the
task-array leader hands out chunks once a second. So that's where the charge
goes. `GrantBudget::new` builds one `QuotaLedger` per tick from the replicated
namespaces, charges every app placement first, then every attempt already in
flight, and only then lets runs plan new grants, oldest first. Apps go first on
purpose: a namespace's jobs use what its apps leave, so a job can never push out
an app that fits.

What does an attempt "in flight" cost? A chunk of 1,024 tasks doesn't run 1,024
at once; a node runs at most its slots for that array. So the charge per node is
`min(tasks held, slots)`, and `fit_grants` walks the planned chunks, adding each
only while the extra attempts it would start fit the room left. Once a node holds
a full round of its slots, deeper chunks cost nothing more, so the lookahead
window from earlier in the chapter survives a quota. A run whose grants were held
back gets a durable `quota_blocked` reason, and `relish batch-status` shows it.
The reason is only rewritten when the *limit* it names changes: the usage numbers
inside a `QuotaError` move with every finished task, and writing a Raft entry per
tick to say "still blocked" would be silly.

Capacity is split into two classes. A run's trigger decides which:

```rust
enum Admission {
    Bulk,
    Triggered,
}

impl Admission {
    fn of(trigger: Option<&RunTrigger>) -> Self {
        match trigger {
            Some(RunTrigger::Cron { .. } | RunTrigger::Hook { .. }) => Self::Triggered,
            Some(RunTrigger::Manual { .. }) | None => Self::Bulk,
        }
    }
}
```

The `|` inside a pattern matches either variant, and `{ .. }` ignores their
fields. Because the `match` is exhaustive, a new trigger kind won't compile
until somebody decides which class it belongs to. Bulk runs stop 32 slots short
of the global cap and at 64 per namespace; cron fires and hooks may use every
slot. A cron fire refused even then becomes a *skipped occurrence*: the same
transaction advances the cursor and records `skipped: capacity` with the minute,
and the leader emits a `job-skipped` event. Nothing retries for the rest of the
minute, and nothing vanishes.

We also raised the global cap from 64 to 128, but only as far as a test could
justify. `control_state_stays_within_budget_at_the_global_cap` fills the store
with the largest active run it accepts (a 16 KiB template, ten thousand failure
ranges, 64 holders) and checks two budgets: the replicated job state stays under
32 MiB, half a Raft frame, and one node's sync call stays under the 8 MiB body
limit the sync route now declares. At 128 those are about 18 MiB and 4 MiB; 256
would break the first. Writing that test turned up a latent bug: the sync route
had axum's default 2 MiB body limit, which 64 large templates could already
exceed.

Definitions without a schedule or a hook now expire in the same deterministic
`prune` that drops their last run (D22). The prune needs the deployments to
know which names are still owned, while it mutates the job catalogue:

```rust
let deployments = &self.deployments;
self.jobs.expire_one_off(|namespace, name| {
    deployments.values().any(|record| record.blocks(name, namespace))
});
```

That looks like it borrows `self` twice, once shared and once mutable. It
compiles because Rust tracks borrows per field: `self.deployments` and
`self.jobs` are different places, so a shared borrow of one and a mutable
borrow of the other don't overlap. Calling a `&self` *method* inside the
closure would borrow all of `self` and fail.

To mark hooks, `JobDefinition` gained a `hook` flag. Definitions are hashed into
every run's digest, so adding a field could have changed every existing digest.
`#[serde(default, skip_serializing_if = "std::ops::Not::not")]` leaves the field
out when it's false; `Not::not` is the function behind `!`, used here as a
predicate. A compile-time check keeps the run-receipt backstop above anything
retention can hold:

```rust
const _: () = assert!(
    MAX_JOB_RUNS >= MAX_ACTIVE_ARRAYS + MAX_TERMINAL_ARRAYS * 64
);
```

`const _` is an unnamed constant evaluated by the compiler, so a future change
to either bound that breaks the inequality fails the build, not a cluster.

Finally, the cron loop takes at most sixteen due schedules a tick, and always
from the front of the list, so the same sixteen could fire every minute while
the rest waited. `due_schedules` now starts after the last key it fired,
wrapping round with `iter().cycle().skip(start).take(n)`, so a long list takes
turns. The tests read like the issue: one namespace can't take
every active run, a cron fire uses the reserved headroom, a refused one is
recorded as skipped, daily named arrays keep working past the definition cap,
and on a real three-node cluster a cron job fires while other tenants fill
every bulk slot.

That last test first raced the wall clock. Its 96 bulk submissions had to land
before the occurrence's minute came round, or the cron run took one of their
slots, which is correct behaviour and a failed test. So it scheduled the
occurrence for the next minute, or the one after when fewer than 30 seconds
were left, and then waited for real time to pass: up to about 110 seconds
against nextest's 120-second kill (#748). Giving it more slack would only move
the cliff. Instead the leader now reads cron time from a `CronClock` on the
task-array service:

```rust
#[derive(Debug, Clone, Default)]
pub enum CronClock {
    #[default]
    System,
    Manual(Arc<std::sync::atomic::AtomicU64>),
}
```

Production never touches it, so `#[default]` makes `System` what
`TaskArrayService` starts with. The test gives all three nodes clones of one
`Manual` clock, which hold the same `Arc` and so the same counter, whichever
node leads. It pins the clock to the current minute, schedules the occurrence
half an hour later, fills the bulk slots, checks nothing has fired, and only
then calls `set`. `set` takes `&self`, not `&mut self`, because the atomic
gives us interior mutability: the leader loop reads the clock through its own
`Arc` while the test moves it. The `Release` store pairs with the leader's
`Acquire` load, so a leader that sees the new time also sees everything the
test did before setting it. The wait went from up to two minutes to about
seventeen seconds, most of it starting the cluster, and twelve runs in a row
under eight busy loops all took the same time. Only the cron loop reads this
clock. Registration, retention and the run timestamps stay on the wall clock,
which is why the occurrence sits half an hour out: a schedule never fires in
the wall-clock minute it was registered in.

### Watching a million jobs

Here's the question that started issue #684: did last night's cron job
succeed? At 08:00 the answer was usually "who knows". Finished runs were kept
for an hour and at most twenty across the whole cluster, so a per-minute cron
in another namespace pushed the 03:00 failure out before anyone had coffee. No
event recorded it, no metric counted it, no webhook fired. And `relish top`
didn't list array tasks at all, because they run in the task executor, not
under the supervisor that `top` asks.

The fix has four parts, and each one is about *where* a fact should live.

**Outcomes live with the definition.** A run's detail (results, logs, failed
index ranges) is big and belongs to the run. Its outcome is small. So
`DefinitionRecord` gained a `history: Vec<RunOutcome>` of at most ten entries,
each a fixed handful of numbers: run id, start and finish time, terminal
status, succeeded, failed and not-run counts, and the lowest failed index.
`mark_terminal`, the one place every write path goes through when a run ends,
appends to it. Pruning then can't lose it, because pruning never touches
definitions it doesn't expire. Retention itself became per namespace: twenty
finished runs each, twenty-four in all, and when the cluster is over, the
namespace keeping the most gives up its oldest. That's a few lines in
`retention_evictions`:

```rust
let Some(units) = kept.values_mut().rev().max_by_key(|units| units.len()) else {
    break;
};
```

`let ... else` binds the pattern or runs the `else` block, which must leave the
scope (`break`, `return`, `continue`). It's the early return Go programmers
write by hand, without an extra level of nesting. The `rev()` is for
determinism: `max_by_key` keeps the *last* maximum it sees, so walking the
`BTreeMap` backwards makes ties go to the first namespace by name. Every Raft
replica prunes the same runs, or their snapshots disagree.

Per namespace needs to know whose a run is, and finite batches got that wrong
(#2519). `relish batch FILE` stores its parent under `default`, whatever its
jobs' namespaces, because one batch may span several. So a tenant in `team-a`
running twenty batches filled `default`'s twenty slots and pushed out runs that
really were `default`'s. Retention now asks `retention_namespace`, which looks
through a finite batch to its jobs: if they all share a namespace, the batch
counts there, and only a batch spanning several stays under `default`. That
reads the children, not a new field, so nothing stored changes and batches
already retained are counted right too.
`finite_batches_are_retained_under_their_jobs_namespace` registers twenty
`team-a` batches beside one `default` run and checks that run survives a prune.

**Counters live on the node that ran the attempts.** The leader already
computed accepted rates, but in memory: they reset whenever leadership moved.
So each node's executor now feeds a `JobTelemetry` on every sync, with each
run's live counters, and Bun's collection loop exports the totals as
`job_attempts_started_total`, `job_tasks_failed_total` and friends, plus a
cumulative duration histogram. The labels are fixed: namespace, definition,
profile, node. We considered labelling by batch id, as the September plan
sketched, and decided against it: every one-off run would mint a new series,
and a daily `render-$DATE` would grow the store for ever. A test checks that
no other label ever appears, and that a node never keeps more than 1,024
label sets however many definitions come and go.

The cap bounded the map but not the samples. The collection loop exported
every label set it kept, every 10 seconds, whether anything had run under it
for hours or not. The 0.2.3 day run gave each of its arrays a new name, so
each node exported one more idle set every few minutes: its metrics export
grew from 6 MiB an hour at the start to 42 MiB an hour at the end, and Bun
built, buffered and queried all those rows (#1417). Now a set records when it
last saw activity, and `samples` leaves it out once it has been idle for
`IDLE_SERIES_AFTER`, 15 minutes. Its totals stay in the map, so a definition
that runs again carries on counting from where it was. A Prometheus target
that stops answering looks the same: its series go stale, and `rate()` over
a counter that comes back still works.

The telemetry is shared by async tasks and synchronous code, so it sits behind
a `std::sync::Mutex`, not a tokio one. That's allowed here because no critical
section contains an `.await`: each is a few map operations. Holding a std mutex
across an `.await` would block the whole worker thread while the future slept,
which is why the project rule says tokio mutexes by default.

Counters only go up. A node that restarts reopens its runs with counters at
zero, so `observe` treats a counter that went backwards as "everything here is
new" rather than subtracting into a huge unsigned number:

```rust
let delta = |now: u64, then: u64| if now >= then { now - then } else { now };
```

**Events come from replicated state, not from tasks.** The leader keeps a
`JobEventTracker` and, at the start of each tick, compares the committed job
state with what it has announced. A run that reached a terminal state gets one
event (`job-completed`, `job-failed` or `job-cancelled`); a run that gained an
unknown owner gets `job-unknown`. Failed and unknown runs also go to the alert
webhook, dressed as an ordinary `AlertTransition`, so Slack and PagerDuty get
their usual payloads with no new code. Because the tracker reads runs, not
results, a million-task run is one event, and there's a test that says so.

What happens when leadership moves? The new leader's first look is silent: it
records what's already finished and announces nothing. Otherwise every leader
change would re-send every retained failure to PagerDuty. The cost is a small
window: a run finishing in the second before the change may go unannounced.
We could close it with a durable "announced" marker per run, one more Raft
write each, and decided the definition's history was a good enough safety net
for now.

**Usage comes from cgroups.** On Linux every attempt already runs inside a
cgroup: the reusable executor's, or a fresh runtime's. So the runner reports
*where* to measure, and the collection loop reads `cpu.stat` and
`memory.current` there. For fresh runtimes the runner has to remember which
attempts are running, and an attempt can end through a dozen early returns.
Rather than remember to clean up at each one, it holds a guard:

```rust
let _listing = task
    .run
    .as_ref()
    .map(|run| AttemptListing::new(&self.attempts, run.batch_id, id.clone(), cgroup.clone()));
```

`AttemptListing::new` adds the attempt to the map, and its `Drop`
implementation removes it. Rust runs `drop` when the value goes out of scope,
however the function returns, including on `?`. It's Go's `defer`, attached to
a value instead of a statement. The leading underscore matters: `let _ = ...`
would drop the guard immediately, while `let _listing` keeps it alive to the
end of the function and only tells the compiler we won't read it.

`relish top` then shows one row per definition and profile on each node, with
`tasks:27` where a PID would be. A singleton run already had its own `run-N`
row, so its usage fills that row instead of adding a second one.

### Dispatch at scale: sixty-four arrays and a node that won't answer

Every throughput number so far came from one array. The leader's tick had
three costs that stayed invisible until there were many (issue #680). It wrote
one Raft entry per running array, one after another, each waiting for its own
fsync. It waited for every node's answer before planning anything. And it
copied more than it needed to: the whole desired state, every tick, plus a
record of accepted chunks with no size limit.

Take the first. With sixty-four busy arrays a tick awaited sixty-four
commits in a row. At a few milliseconds of fsync each, a tick could outlast its
one-second slot, and `MissedTickBehavior::Skip` then dropped the next one.
Every array slowed down together, and the two-second lookahead window, which
assumes a report round of about a second, stopped covering it. The fix is a new
write:

```rust
/// One leader tick's progress for every array, in one entry.
Tick { writes: Vec<TaskArrayWrite> },
```

A `Tick` carries the tick's `Sync`, `Requeue`, `Unknown` and `QuotaBlocked`
writes, at most 1,024 of them, and the state machine applies each on its own.
Each of those writes checks everything before it changes anything, so a refused
one (an array pruned since the leader planned, say) leaves its array as it was
and the rest still apply. The applied result lists the refusals by array, and
the leader logs them. Anything else inside a `Tick`, a registration or another
`Tick`, refuses the whole entry before any of it applies. The test
`tick_writes_one_raft_entry_for_many_arrays` plans three nodes' answers about
sixty-four arrays and checks they come out as one entry. On a real three-node
cluster, `hung_worker_api_does_not_stall_other_nodes_arrays` runs sixteen
arrays and counts Raft entries: no more than one per tick.

Applying a `Tick` means `apply` calling itself, and our first version didn't
compile:

```text
error: reached the recursion limit while instantiating `TaskArrays::apply::<{closure}>`
```

`apply` is generic over its `allocate_id` closure, and Rust compiles a separate
copy of a generic function for each type it's called with
(*monomorphisation*). Every closure has its own type, and a closure written
inside a generic function is a new type for each copy of that function. So
`apply::<A>` called `apply::<B>`, which called `apply::<C>`, and so on for ever.
The fix is a plain function pointer, whose type is the same everywhere:

```rust
let no_ids: fn() -> u64 = || 0;
if let Err(error) = self.apply(write, no_ids) {
```

A closure that captures nothing coerces to a `fn` pointer, so `apply::<fn() ->
u64>` calls `apply::<fn() -> u64>`, and there's only one copy to build.

The second cost was a grey failure. Gossip still lists a node whose API hangs
(a stuck disk, a wedged process), and the leader's tick waited up to three
seconds for the request and three more for the body, every tick, for every
array. A node that's permanently slow but alive never gets dropped at all. Now
each tick has a deadline, half the sync interval, and plans from the answers
that arrived by then. A call that misses it isn't abandoned; it's carried into
the next tick, and the node isn't called again until it answers:

```rust
pub struct SyncCalls {
    pending: FuturesUnordered<BoxFuture<'static, SyncAnswer>>,
    waiting_on: HashSet<NodeId>,
}
```

`FuturesUnordered` (Chapter 9 used it for boots) yields futures as they finish,
in whatever order. `BoxFuture<'static, T>` is shorthand for
`Pin<Box<dyn Future<Output = T> + Send + 'static>>`: a future on the heap, behind
a pointer, so calls of different concrete types can share one collection, and
pinned, because a future that's been polled may hold pointers into itself and
mustn't move. `gather_until` polls the set with `tokio::time::timeout_at` until
the deadline or until nothing's left, and whatever's still running stays in the
set for the next tick. The node that missed the deadline keeps its chunks and
counts towards the 30-second silence timeout as before. Production spawns each
call as its own task, so it keeps making progress between ticks, and wraps the
handle in the box.

`slow_node_does_not_delay_grants_to_other_nodes` drives this with tokio's paused
clock: one call answers in 20 ms, the other in 4.2 s. The tick ends at exactly
half the interval, the fast node gets its grants, and the slow call is collected
five ticks later without being repeated. The cluster test hangs a real worker
by swapping its control fence file for a FIFO with no writer, so its next sync
blocks reading it, then checks that the leader still hears from the healthy
node several times a second and that every array still finishes with each task
counted once.

That test passed on Linux and hung on macOS, and the hang wasn't in Reliaburger.
Each sync the leader gives up on drops its HTTP request, the worker's handler
is dropped with it, and the blocking thread reading the FIFO carries on. The
next sync then blocks on the FIFO too, so by the time the test lets go, two
threads are stuck there. The test released them by opening the FIFO's write end
once and closing it. On Linux that wakes every reader and each read sees end of
file. On macOS a reader could stay blocked in `read` for ever. A small Python
script reproduces it: one reader was always freed, but with two readers one
open and close freed both in only 11 runs out of 20. Dropping a tokio runtime
waits for its blocking threads to return, so the test's assertions all passed in
about 65 seconds, and then the process never exited until nextest killed it at
120 seconds. Now the test renames the
FIFO aside first, so the worker's next sync finds no fence file. Then it keeps
opening and closing the write end until opening without blocking fails with
`ENXIO`, which means no reader holds the FIFO any more. The arrays also shrank
from 6,000 tasks to 4,000. Twenty milliseconds a task on 48 slots still takes at
least 27 seconds, three times longer than the hung window needs work running.

Those two stuck threads were a bug in their own right (issue #770). Dropping the
handler releases the worker's lock on its arrays, so the next sync walks
straight in and starts another read on the same stuck disk. The leader retries
every few seconds, so a disk that hangs for an hour leaks about a thousand
threads. Tokio's blocking pool stops at 512, and once it's full every
`spawn_blocking` in Bun queues behind threads that will never come back,
including work that has nothing to do with task arrays. Timing out the read
itself isn't an option: a `read` blocked on a hung device can't be interrupted,
not even by a signal, so the thread is gone until the disk answers.

What we can bound is how many threads go in after it. A worker now allows one
sync on its disk at a time, and the permit for it has to outlive a dropped
handler. Chapter 3 tied a proxy's connection slots to `OwnedSemaphorePermit`
values; this is the same trick with one more twist:

```rust
#[derive(Clone)]
struct SyncClaim {
    _permit: Arc<tokio::sync::OwnedSemaphorePermit>,
}

fn spawn_blocking<T, F>(&self, work: F) -> tokio::task::JoinHandle<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let claim = self.clone();
    tokio::task::spawn_blocking(move || {
        let _claim = claim;
        work()
    })
}
```

A semaphore with one permit makes the gate. `sync` takes the permit with
`try_acquire_owned`, which fails at once rather than queueing, and wraps it in
an `Arc`. Every blocking call the sync makes goes through
`SyncClaim::spawn_blocking`, and the `move` closure takes its own clone of that
`Arc` onto the blocking thread. The permit goes back only when the last clone
drops: when the sync returns normally, or, if the leader gave up on it, when
the stuck read finally does. The leading underscore in `_permit` tells the
compiler we keep the field for its `Drop`, not to read it. A sync that finds
the permit taken returns `TaskArrayNodeError::SyncBusy`, which the API answers
with `503 Service Unavailable`.

The leader has to see that as a failure, not as an answer. A busy worker that
counted as "heard from" would never reach the 30-second silence timeout, so its
chunks would never move to a healthy node, however long the disk stayed stuck.
So the busy reply lands where the timeout used to: the node is marked failing,
and silence takes its course. The change only costs the worker one thread
instead of one per retry.

`syncs_the_leader_gives_up_on_a_stuck_disk_hold_one_blocking_thread` needs no
FIFO. The node has a test-only `fence_probe`, a closure the fence check calls
first, and the test's closure counts its callers and then waits on a
`Condvar` latch, like a read from a dead disk. The test drops the first sync
after 20 ms, as the leader's deadline would, and then sends 50 more. Each is
refused as busy within 20 ms, and the probe still counts exactly one blocked
thread. Then it opens the latch, the stuck read returns, the claim frees itself,
and the next sync runs normally. A small `Drop` guard opens the latch if an
assertion fails first, so a failing run can't hang the runtime at shutdown the
way the FIFO test did.

The third cost was copying. `desired_state()` clones the whole replicated
state, apps and all, and the leader called it four times a tick. The tick now
reads through `read_control`, which runs a closure against the state under its
read lock and returns only what the closure builds: the sync requests first,
then the planned writes. Planning used to clone each array's state to preview
the finished chunks; now it only copies when there's something to preview:

```rust
let mut preview = std::borrow::Cow::Borrowed(&record.state);
// ...
preview.to_mut().complete(node, result)
```

`Cow` (clone on write) holds either a borrow or an owned value. `to_mut` turns
a borrow into an owned copy the first time it's called and hands back a mutable
reference after that, so an array with nothing finished this tick costs no copy.
`mark_terminal` had a quieter clone of its own: it copied a whole array's state
just to read it while changing the run's `unknown_owners`. Destructuring `self`
into `let Self { arrays, jobs, .. } = self;` splits the borrow by field, as in
the fairness section above, so the record stays readable while the run changes.

What's left is the accepted record itself. A chunk's accepted owner and attempt
are kept so results and logs can be fetched from the node that ran it. With
one-task chunks spread over ten nodes, each node's set splits into a range per
chunk: the test `accepted_state_stays_bounded_with_one_task_chunks_on_ten_nodes`
runs 65,536 such chunks finishing out of order, with a node lost partway, and
the state reached 875 KiB before the fix. Every replica keeps that, and
snapshots carry it. Past 4,096 ranges the per-node record now folds into one
record keyed only by attempt, and the same chunks merge back into a few ranges.
The worst shape now stays under 60 KiB.

Folding forgets owners, which sounds like it breaks results. It doesn't,
because a chunk at a given attempt is granted to exactly one node: re-granting
always bumps the attempt. So `(chunk, attempt)` still picks the right result row
from whichever node offers it, and `accepted_grant` now returns
`owner: Option<NodeId>` beside the attempt. When the owner is gone, the results
page and the logs endpoint ask every node for that grant instead of one.
`compaction_keeps_accepted_grant_answers_correct` checks every chunk's answer
after a round trip through JSON: the attempt always survives, and the owner is
either right or absent.

Asking every node had a side effect (#2473). A node that
never ran any of the array answers "not found", and the results handler filed
that answer under `unreachable`, the list for nodes whose tasks are missing.
On a 30-node cluster where ten nodes ran a folded array, a complete page came
back listing twenty healthy nodes as unreachable. Now a small `node_answer`
function decides what each answer means, and it needs one more fact: whether
the node was asked because the record names it as an owner. A named owner that
holds nothing really has lost its detail, so it's still listed. Any node whose
call fails is listed too. A node asked only because the owners are forgotten,
and that holds nothing, just has nothing to add. The test
`a_node_holding_nothing_for_a_folded_array_is_not_reported_unreachable` checks
all four cases. What the folded page can't do is tell a node that lost its
ledger from one that never had it: both say "not found". The manual's rule
still holds, never read missing detail as success.

One cost was still there in November 2026 (#2444). Every tick, the leader built
a sync request for every node, and each request carried every active run's
whole job template (up to 16 KiB), plus the program, arguments and
environment derived from it. It did that under the council state's read lock,
which a Raft apply waits behind, and did it all again after the tick committed,
for the follow-up calls. Two hundred nodes and 128 active runs made 25,600
template copies a tick, twice, and each node got up to 2 MiB a second it had
already seen.

A run's template never changes, so a node only needs it once. The leader now
keeps a `TemplatesSent` record in its memory: which runs each node has been
sent. A later request sets `template_known` on the assignment and leaves
`template`, `program`, `args` and `env` empty. The node keeps a copy of each
running array's definition and fills them back in. A node that has no copy
(it restarted, or the first call carrying it failed) answers
`template_unknown`, and the leader forgets that one entry and sends it again on
the next tick. A failed call forgets everything sent to that node, and a new
leader starts with an empty record, so the worst a lost copy costs is a tick.
The node treats a run it can't describe the way it treats a passing fault:
zero slots, not a refusal for good, so the unrunnable rule above never fires
on it.

The lock went the same way. Inside `read_control` the leader now builds a
`RequestPlan`: per active run, one shared assignment with no held chunks and
each holder's chunks. The template is copied once per run, and only while some
node still lacks it; in the steady state, not at all. The per-node requests are
built from the plan after the lock is released, so `requests_for` no longer
runs under it. The manifest profile map, which the old code rebuilt for every
node, is built once per plan.

The two new fields are an incompatible wire change: an older node would read a
request with no template and no program as a host job with an empty binary.
That's what the `protocol` number in `src/compatibility.rs` is for, and before
1.0 a bump means a fresh cluster, not a compatibility shim. The test pins the
size rather than the mechanism: `a_node_that_already_has_a_template_is_not_sent_it_again`
checks that the second request for eight runs is under a quarter of the first,
and `control_state_stays_within_budget_at_the_global_cap` now checks that a
node's steady-state call at the 128-run cap stays under 64 KiB. A new
`sync_requests` Criterion group puts numbers on it, with 96 runs (the most bulk
runs admission allows) carrying 1 KiB templates and 200 nodes. On the Mac
Studio, building every node's request the old way took about 12.7 ms, all of it
under the lock, and twice a tick; the requests came to 48 MB. In the steady
state the plan takes about 0.56 ms under the lock, the requests another 0.71 ms
after it, and they come to 5.9 MB, most of it the per-run spec and labels a
node still needs to report its slots.

Two smaller copies were left after that (#2532). The first delivery of a
template still carried the program, arguments and environment the leader had
derived from it, the same bytes twice. Now the template goes alone, and
`ArrayAssignment::derive_definition` on the node works them out the way the
leader used to: `exec`, or `/bin/sh -c` for a script; `command` as the
arguments; the plain environment plus `RELIABURGER_JOB_NAME`, taken from the
run's `definition` label. The node does it once, when the template arrives,
and keeps the result with its copy. Only a run with no template at all still
sends a program, and the wire format says so: an empty `program` is left out.
`with_definition` already returned a `Cow`; the first delivery is now its
owned arm too, because the node changes the assignment before it keeps it.
The test `a_first_delivery_carries_the_template_without_what_derives_from_it`
checks the leader leaves the three fields empty and that deriving them gives
back what it used to send, and
`a_node_derives_the_program_from_a_template_sent_alone` runs tasks from a
template with no program beside it. In the `sync_requests` group, the round
that sends every node every template (a new leader's first tick) went from
48.2 MB to 27.0 MB, and from 9.5 ms to 6.6 ms to build, on the Mac Studio.
The steady state didn't move, as it shouldn't: it carried no templates before
either.

The second was the cron schedules. Once a second, `due_schedules` parsed the
cron expression of every scheduled definition, up to 1,024 of them, under the
same lock. The leader now keeps a `CronCache` in its memory: each definition's
expression and what parsing it gave. A tick parses only an expression it
hasn't seen, which is a string comparison, not a parse, for the rest, and drops
the entries of definitions that are gone. The cache keys on the expression
text rather than the definition's revision, so it can never serve a stale
parse: any change to the expression is a different string. The read that uses
it runs inside `read_control`, whose closure must own what it touches, so the
cache goes in with `std::mem::take` and comes back out in the result, the way
the run-event tracker does. The test
`a_cron_expression_is_parsed_once_until_it_changes` counts the parses across
three ticks and one changed definition.

The Criterion suite now has a `leader_tick` group, so the cost is a number,
not a hunch (`make bench-task-arrays`): one tick for sixty-four arrays on three
nodes, and one for a single array of one-task chunks on ten nodes, planned,
batched and applied. Both write one Raft entry. On the development laptop
(Apple silicon, release build) the sixty-four-array tick took about 1.1 ms and
the one-task-chunk tick about 160 µs, against a one-second budget; the fsync of
the one entry now dominates. With the tick at one entry a
second plus a cron observation a minute, the leader stays inside the 0.2.0
budget of three Raft entries a second (#668).

### A minute nobody asked about

That cron observation turned out to be the busiest thing an idle cluster did.
In November 2026 we traced the disk of an idle one-node appliance under QEMU:
no apps, no jobs, no schedules, and it still wrote 10.9 MB in ten minutes,
1.5 to 1.9 GB a day ([#2587](https://github.com/reliaburger/reliaburger/issues/2587)).
On a Wyse 3040's eMMC that's flash wear for nothing. About 0.7 GB of it was one
Raft entry, `TaskArrayWrite::CronObserve { minute }`, which the leader
committed every minute whether or not any definition had a schedule. A Raft
entry is small, but every voter appends it to its log and fsyncs, and btrfs
turns each fsync into tree-log and metadata writes, every metadata block twice.

Why does the entry exist at all? It's the cluster's cron clock high-water
mark. Each definition remembers the last minute it fired, so it can't fire the
same minute twice. The store-wide mark covers the rest: a leader whose clock
runs behind, or a clock stepped backwards, can't fire any minute older than one
the cluster has already seen go by, because `fire_due_schedules` returns early
and `admit_job` claims a `Fire` for an older minute without starting a run.
Minutes that pass with no leader are skipped, not replayed, and the mark is
what makes "passed" mean the same thing on every leader.

With no schedule, though, the mark guards nothing. So the leader now reads, in
the same `read_control` closure that finds the due schedules, whether any
definition has a schedule at all, and returns before writing when none has:

```rust
let scheduled = view.arrays.jobs().definitions()
    .any(|(_, record)| record.definition.cron.is_some());
// ...
if !scheduled {
    return;
}
```

Is the guarantee still whole? The mark the leader wrote while schedules last
existed stays in the store, so a clock that has gone back still can't get under
it. A schedule that appears later is stamped with its registration minute,
which already stops it firing anything earlier, and the first tick that finds it
writes `CronObserve` for the current minute before firing, exactly as before.
The entry's format didn't change, so 0.3.5 needed no `protocol` bump.

Three tests in `tests/suite/task_arrays.rs` pin it down, all with the manual
`CronClock`. `an_idle_leader_with_no_schedules_writes_no_raft_entries` moves
the clock on five minutes and checks the Raft log didn't grow; before the fix it
grew by one entry a minute. `a_leader_with_a_schedule_observes_each_new_minute`
checks nothing changed once a schedule exists.
`a_schedule_added_after_an_idle_spell_never_fires_an_observed_minute` fires a
schedule, stops it, lets idle minutes pass without a write, sets the clock back
and adds a new schedule. The new one waits for the observed minute, fires once
there and once more later, and never before.

The other two writers in that trace were the metrics and rollup flushes;
[Watching Everything](06-watching-everything.md#writing-less) has those.

### A run nobody can take

Linux turns `[process_workloads] mount_isolation` on by default, and host
tasks don't run under it yet (that's #714). So what happened when you
submitted `runtime = "process"` work to a default Linux node? The node said
no, politely, every second, in its sync answer. The leader noted the refusal,
granted nothing, and moved on. The run sat in `Running` with every task
queued until its deadline, or for ever if it had none. `relish test`'s job
cases hung the same way (#777).

Nothing was wrong with any single piece. The node was right to refuse, and
the leader was right not to grant work to a node that refused it. What was
missing was anyone asking the obvious question: can *any* node run this?

Not every refusal answers that question, though. A node that can't open its
task ledger because the disk hiccuped might be fine next second. A node whose
allowlist lacks the binary, or whose `mount_isolation` is on, will say the
same thing until someone edits its config. So the node's answer now says
which kind it is:

```rust
pub struct ArrayProgress {
    // ...
    pub refused: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unrunnable: bool,
    // ...
}
```

`std::ops::Not::not` is the `!` operator as a function, so serde leaves the
field out whenever it's `false`. Only refusals from `admit` (the checks of the
node's own configuration and runtime) set it.

The leader decides in `unrunnable_reason`. A run fails when nothing holds its
chunks, something is still queued, and every *eligible* node answered about
it this tick with an unrunnable refusal. Eligible means every node the leader
syncs, unless its calls have kept failing for longer than the silence timeout
(30 seconds by default). A node whose call is still out keeps the run open
until it answers or times out, and a dead node falls out of gossip membership.

The first version dropped a node from the eligible set the moment one call to
it failed (#2371). That's wrong for the case the rule was built for: if the
only node that runs host jobs is restarting for an upgrade, one refused
connection takes it out, the other nodes' refusals are all that's left, and a
cron run fails for good two seconds before the node is back. Now the leader
keeps a `HashMap<NodeId, Instant>` of when each node started failing, and a
small pure function decides who still counts:

```rust
pub fn eligible_nodes(
    targets: &[NodeId],
    failing_since: &HashMap<NodeId, Instant>,
    now: Instant,
    grace: Duration,
) -> BTreeSet<NodeId> {
    targets
        .iter()
        .filter(|node| {
            failing_since
                .get(*node)
                .is_none_or(|since| now.saturating_duration_since(*since) <= grace)
        })
        .cloned()
        .collect()
}
```

The grace is the silence timeout, the same patience the leader gives a silent
holder before it takes its chunks back, so both rules read alike. Being a pure
function, it's tested without a clock: one test fails a node "zero seconds
ago" and checks the run stays open, another fails it 31 seconds ago and checks
the run fails. `Option::is_none_or` is true for `None` and otherwise asks the
closure, so a node that isn't failing at all passes without a branch.

The check itself reads like this:

```rust
for node in eligible {
    let (_, progress) = answers.iter().find(|(answered, _)| answered == node)?;
    if !progress.unrunnable {
        return None;
    }
    reasons.insert(progress.refused.as_deref()?);
}
```

The `?` here works on `Option`, not `Result`. In a function that returns
`Option`, `x?` means "if `x` is `None`, return `None` now". A node that didn't
answer about this run, or one that refused without a reason, ends the check
the same way: not yet. Go has no equivalent; you'd write the `if` by hand
twice.

When the check passes, the tick carries one new write,
`TaskArrayWrite::Unrunnable`, instead of that run's sync. It stops the run with
a new `StopReason::Unrunnable`, counts every queued task as not run, and keeps
the reason on the record, so `relish batch-status` can print it long after
the nodes have stopped talking about the run. The status is plain `Failed`,
which means the alert webhook and the job's history treat it like any other
failure. A holder that starts refusing (its allowlist changed mid-run) is
requeued first, as before, and the run fails on the next tick.

A standalone node has no one else to ask, so it doesn't wait for a tick. The
common admission path, `admit_definition`, asks the node's executor the same
`admit` question about host work before writing anything, and a refusal comes
back as HTTP 422 with the reason. We kept it to host work, the case #777 is
about; a container run on a node without a container runtime still goes
through the tick, a second later.

A cluster had no such shortcut at first. The leader admitted the run, wrote
it to Raft, and failed it on the next tick. You got a `202 Accepted` and, a
second later, a `Failed`. That's honest, but it's a strange way to say no.
The fix (#788) was the piece of gossiped state we'd been putting off: every
node now tells the others what kinds of job it runs.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobCapabilities {
    pub host: bool,
    pub host_limits: bool,
    pub containers: bool,
    pub singleton_images: bool,
    pub singleton_image_limits: bool,
    pub encrypted_env: bool,
    pub network_policy: bool,
    pub mount_isolation: bool,
    pub binaries: bool,
}
```

Nine flags, one for each question `admit` asks of the node's runtime and
`[process_workloads]` policy. `Copy` is new here: it tells the compiler that a
`JobCapabilities` is plain bits, so assigning one copies it and the original
stays usable, the way an `int` or a C struct of `bool`s behaves. Without it,
`let b = a;` would *move* `a`, and touching `a` afterwards wouldn't compile.
Rust only lets you derive `Copy` when every field is `Copy` too, so a struct
holding a `String` can't have it.

The summary rides the gossip directory extension, beside the node's labels
and endpoints, on every probe. Since #696 a probe fills a fixed byte budget,
and whatever the extension costs is room a membership update can't use. So
the summary is small on purpose: postcard writes a `bool` as one byte, which
makes the whole thing ten bytes with its `Option` tag. A test stamps the
biggest extension a node can send (63-byte names, IPv6 endpoints, sixteen
labels using the whole label budget, a leader hint, a recovery claim and
every job flag) and checks the probe still carries a membership update.

What the summary can't carry is the allowlist itself. Paths are long, and a
node can name dozens. So `binaries` only says whether the allowlist names
anything at all, since an empty one refuses every host job. The full list
already reaches the leader another way: since #702 each node's capability
report on the reporting tree carries its `allowed_binaries`, so the scheduler
can place `exec` apps. Admission reuses it rather than gossiping a second
copy. Where the leader holds a node's report, it checks the run's binary
against the list; where it doesn't, it falls back to the gossiped flag.

The harder problem was keeping the summary honest. If the leader decided from
the flags with its own logic, the two would drift, and admission would refuse
runs the nodes would take, or quote a different reason from the tick. So
there's only one copy of the logic. `capability_refusal` takes the flags, the
assignment and whether the binary is allowed, and returns the first refusal.
The node's `admit` now calls it with its *own* flags:

```rust
let binary_allowed = self.config.policy.is_binary_allowed(&assignment.program);
if let Some(reason) = capability_refusal(&self.job_capabilities(), assignment, binary_allowed)
{
    return Err(reason);
}
```

The leader calls the same function with each live member's gossiped flags. A
test runs a matrix of runs (host arrays, limits, singleton images, image
arrays, `shared-runc`, egress) against owned, process and fake runners under
four policies, and checks the advertised verdict matches `admit` word for
word.

The leader refuses only when it's sure. Every live member has to have
advertised a summary, and every one of them has to refuse. A member it hasn't
heard from yet might take the run, so the run is admitted and left to the
nodes. Without a node's report, the leader assumes a non-empty allowlist
might allow the binary. In each of those cases the tick from #777 stays the backstop, as it does
for the races: a node that leaves, or changes its configuration, after
admission. When admission does refuse, it quotes the reasons through the same
`quote_reasons` helper the tick uses, so `relish run` prints `no node can run
job default/render: host jobs don't run under [process_workloads]
mount_isolation yet …` whether the leader caught it at the door or a tick
later.

The node publishes its summary through a `tokio::sync::watch` channel, because
gossip starts long before the task executor exists. Gossip reads the latest
value whenever it builds a probe, and lists the node in its own directory too:
the leader is a member like any other, and its own extension never comes back
to it over the wire.

One more thing was quietly wrong. A node's capability report said it ran
process workloads whenever its allowlist wasn't empty, even with
`mount_isolation` on, when it refuses every one of them. `relish test`
believed it and ran the host cases into the wall. The report now says no
unless the allowlist is set *and* isolation is off, so those cases skip with a
reason instead. A capability report that lies is worse than none.

### A drained node that kept taking cron runs

The 0.3.6 rehearsal of the 8-hour soak drained one node for 72 seconds with
`relish fault node-drain`, and three cron runs landed on it during the drain
(#2754). In fact every cron run in the snapshot had landed on that node,
before the drain and during it. Why that one? A cron occurrence is a run of
one task in one chunk. `plan_grants` serves the emptiest node first and
breaks ties by name, and on an idle cluster every node is equally empty. So
the node that sorts first gets every one-chunk run, which is fine, right up
until that node shouldn't take any work at all.

A drain withdraws the node's readiness: Smoker degrades a critical subsystem
called `node:chaos-drain`, the node's reports carry that to the leader, and
the app scheduler stops placing replicas there. Job grants never asked. The
leader granted chunks to whoever offered free slots, and a drained node still
offered them. The same was true of a node that reported itself not ready, a
node whose egress enforcement had degraded, a retired node and a node a bun
upgrade or OS rollout had cordoned. The scheduler's filter checks all five,
and the task-array leader checked none.

The fix puts the job path on the scheduler's terms. Each tick the leader
works out the withheld nodes: the nodes whose latest readiness report says not
ready or whose capability report says egress is degraded (`unready_in`), plus
the retired and cordoned ones from the desired state. That function started
as `withheld_nodes` in the leader; it's now `withheld_causes` in
`src/bun/withheld.rs`, for a reason the next section gives. A review caught the
egress one: our first version only read the readiness report, and the app
scheduler reads both. It hands
them to `plan_tick` in `TickInputs::withheld`, which plans each of their
answers with zero free slots:

```rust
let quiet: Vec<(NodeId, ArrayProgress)> = for_array
    .iter()
    .filter(|(node, progress)| progress.slots > 0 && inputs.withheld.contains(node))
    .map(|(node, progress)| {
        (
            node.clone(),
            ArrayProgress {
                slots: 0,
                ..(*progress).clone()
            },
        )
    })
    .collect();
```

`..(*progress).clone()` is struct update syntax: build an `ArrayProgress`
with `slots` set and every other field taken from a clone of the original.
The `*` is there because `progress` is a reference to a reference (the
`iter()` over a `Vec<(NodeId, &ArrayProgress)>` yields `&(NodeId,
&ArrayProgress)`). Only the free slots change. The node's finished chunks
still go into the `Sync` write, and the unrunnable and refusing-holder checks
still read the answer as the node sent it. A drain stops new work. It doesn't
take back what the node is already running: those chunks finish there and
count. Disk pressure works the same way, from the node's side.

What if every node is drained? Then the run waits in the queue. Zero slots
isn't a refusal, so the run never fails as unrunnable; it starts as soon as a
node is ready again. We considered having drained nodes advertise zero slots
themselves, the way disk pressure does, and turned it down: a node knows
about its own drain, but not about a retirement or a rollout's cordon. Those
live in the leader's desired state. One check on the leader covers all of
them.

One more choice: a node whose readiness report hasn't reached the leader yet
isn't withheld. The app scheduler fails closed there, but right after a
leader change every node is unreported for a moment, and withholding them all
would stall every job in the cluster for that moment. A node that has really
gone stops answering syncs anyway, and the silence timeout deals with it.

`a_run_due_while_its_usual_node_is_drained_goes_to_another_ready_node` in
`src/bun/task_array_leader.rs` plans a one-task run on two idle nodes: the
first by name gets it, and once that node is withheld the other one does.
`a_run_waits_while_every_node_is_drained` and
`a_drained_node_keeps_its_chunks_and_its_results_count` cover the other two
edges, and
`withheld_nodes_are_the_unready_the_retired_and_the_cordoned` and
`unready_nodes_are_those_reporting_not_ready_or_degraded_egress` in
`src/bun/withheld.rs` cover the reasons. On a real three-node cluster,
`a_cron_run_due_while_its_usual_node_is_drained_runs_on_another_ready_node`
degrades `common0`'s readiness the way Smoker does, fires a cron occurrence
and checks that the run's one chunk was accepted from another node.

### A wait that says why

The review of that fix found the next problem (#2763). With every node
withheld, the run waits, and that's right. But the wait was silent. A quota
wait records `quota_blocked`, and `relish batch-status` prints `waiting for
quota: …`. A run waiting on withheld nodes printed nothing. On a one-node
cluster whose node stayed unready, every job sat in the queue until its
deadline, or for ever without one, and `relish` gave the operator no hint.

Where should the reason live? The quota reason is stored: the leader writes
it into the run's record through Raft. We could have done the same, but the
withheld set changes whenever a readiness report does, so the leader would
write to the log every time a node blinked, and the record's format would
change, which means bumping the state version in `src/compatibility.rs`. The
other way is to work the reason out when someone asks. Status reads already
go to the leader (`GET /v1/batch/{id}` forwards there), and the leader holds
everything the reason needs. The maintainer picked that: a leader round trip
per status read, nothing new stored.

So the decision moved out of the tick into its own module,
`src/bun/withheld.rs`, and now says *why* as well as *who*. `withheld_causes`
returns a `BTreeMap<NodeId, WithheldCause>` instead of a set, and the tick
keeps only the keys:

```rust
withheld: super::withheld::withheld_causes(&target_nodes, &unready, view.desired)
    .into_keys()
    .collect(),
```

`into_keys()` consumes the map and yields its keys, already sorted, so
`collect()` builds the `BTreeSet` the tick wanted all along. The tick and the
status read call the same function, so what `relish` says is what the leader
did. `WithheldCause` is a plain enum (not ready, egress degraded, retired,
cordoned by the upgrade, cordoned by the OS rollout) with `#[serde(rename_all
= "snake_case")]`, so the JSON says `not_ready` and the terminal says "not
ready" through its `Display`. A node withheld for two reasons gets the more
lasting one: a node an OS rollout is restarting is also unready, but "cordoned
by the OS rollout" tells you when it ends.

In 0.4.1 the cordoned causes stopped asking the upgrade and the rollout
separately. `council_cause` reads the council's one cordon record (#2106),
and the enum grew `CordonedByOperator` and `CordonedByFault`: a node a
`relish fault node-drain` holds now says so, rather than just "not ready"
([Moving Day](20-moving-day.md#job-grants-status-nodes-and-the-timeline)).

When does a run count as waiting on withheld nodes? `WithheldView::waiting`
answers:

```rust
let mut nodes = Vec::new();
for node in self.targets.iter().filter(|node| !refused.contains(node)) {
    let cause = *self.causes.get(node)?;
    nodes.push(WithheldNode {
        node: node.clone(),
        cause,
    });
}
```

The function returns `Option<WithheldWait>`, and `?` works on an `Option` the
way it does on a `Result`: if `get` finds no cause for a node, the whole
function returns `None` right there. One node free to take work means the run
isn't waiting on withheld nodes, so that early return is exactly the rule. A
node that refused the run (a host array on a node with `mount_isolation`,
say) is left out first: it can't run the run whether it's withheld or not.
Before the loop, the function returns `None` for a run with nothing queued, a
finished or stopping run, one already refused as unrunnable, and one waiting
on its quota. The quota reason stands; nobody needs two reasons at once.

`GET /v1/batch/{id}` and `GET /v1/batch/summaries` add `withheld_reason` and
`withheld_nodes` to each run. The run list used to answer from whichever node
you asked, and the per-node views and rates it shows only exist on the
leader, so a follower's list had them empty. It forwards to the leader now,
like the single-run read. `relish batch-status` prints `waiting for a node:
every node that could run it is withheld from new work: node-1 (not ready)`,
`relish jobs` adds `| waiting: …` to the run's line, and `relish wtf` raises a
`jobs-waiting-on-nodes` warning for each such run. `wtf` asks the node it
talks to for the list and lets that node forward it. It first went through
the node relay to the leader, but the relay carries only per-node reads, so
whenever the entry node wasn't the leader the check came back unknown and
`wtf` exited 3. Like the rollouts check,
it has no OK row when nothing waits: most clusters run no jobs, and a row
saying so would be noise.

The unit tests in `src/bun/withheld.rs` cover each cause, a mix of causes, a
node that refused the run, a run waiting on its quota, and the cut-off at
eight named nodes. `a_run_waiting_on_an_unready_node_says_so_until_it_is_ready`
in `tests/suite/task_arrays.rs` runs a one-node council whose aggregated
reports say the node isn't ready: the run's status and the run list both name
it, and once the report flips, the run finishes and the reason goes.
`a_follower_forwards_the_run_list_to_the_leader` in `src/bun/api/tests.rs`
checks the round trip itself. On the three-node cluster,
`a_run_waiting_on_drained_nodes_names_them_from_any_node` drains every node,
reads the reason through a follower, then readies one node and watches the
run finish.

## Short jobs without fresh containers

What does a job that runs for five milliseconds cost? Until now, a whole
container. Bun pulled or found the image, created namespaces, wrote an OCI
bundle, started runc, waited for the payload and tore everything down again.
Caching image layers takes care of the pull. It doesn't touch the rest. For a
nightly backup that runs for an hour, nobody notices. For an array of a million
tiny commands, the setup *is* the job.

How big is the gap? On one four-vCPU VM, in the same sixty seconds, fresh
containers finished 213 BusyBox `true` jobs. Native host executors finished
294,000. That's the one throughput
comparison this section quotes; the rest live in the
[timed-scenario record](../qualification/2026-10-09-timed-job-scenarios/README.md),
next to what they do and don't prove.

The fix isn't one trick. It's two cheaper runtimes, an explicit way to choose
between them, and a lot of care about when a reused process is really safe to
reuse. The [plan](../plans/archive/2026-10-07-plan-reusable-executors-and-throughput.md)
sets out the qualification we still owe before claiming 100 million successes
a day.

### Choosing the runtime per job

A job now names its runtime:

```toml
[job.prepare-record]
image = "registry.example.com/dataset-tools@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
runtime = "shared-runc"
command = ["/usr/local/bin/prepare-record", "{index}"]
cpu = "100m-500m"
memory = "64Mi-256Mi"
```

There are three choices. `runc` (the default) gives every attempt a fresh
container. `shared-runc` runs each command as a new process inside a container
that's kept warm for compatible commands. `process` runs an allowlisted host
binary or script with no image at all. In Rust they're the three variants of a
`JobRuntime` enum, and `#[serde(rename_all = "kebab-case")]` turns `SharedRunc`
into the `shared-runc` you write in TOML.

Our first version guessed the runtime from the fields: an image meant a
container, `exec` or `script` meant a host process. That's convenient right up
until a job has both, or a node quietly interprets an image name as a host path.
Now the runtime is chosen first, and it decides which fields are legal:

```rust
pub fn is_host(&self) -> bool {
    self.runtime == JobRuntime::Process || self.exec.is_some() || self.script.is_some()
}

pub fn validate_runtime(&self) -> Result<(), &'static str> {
    match self.runtime {
        JobRuntime::Process if self.image.is_some() => {
            Err("runtime=process refuses image; use exec or script")
        }
        JobRuntime::Process if self.exec.is_some() == self.script.is_some() => {
            Err("runtime=process requires exactly one of exec or script")
        }
        JobRuntime::Runc | JobRuntime::SharedRunc if self.image.is_none() => Err(
            "runtime=runc/shared-runc requires an image; host exec/script requires runtime=process",
        ),
        // ... a container runtime also refuses exec and script
        _ => Ok(()),
    }
}
```

Two bits of syntax are new here. The `if` after a pattern is a *match guard*:
the arm only matches when the pattern fits *and* the condition holds, so one
variant can have several arms, tried top to bottom. `A | B` matches either
variant. The error type, `&'static str`, is a borrowed string that lives for
the whole program, which a string literal always does. It's fine for a fixed
message; callers wrap it in their own error type.

`exec.is_some() == script.is_some()` is a compact "exactly one of": it's true
when both are set or neither is. And `is_host` is deliberately broader than the
validated rule. An unvalidated spec that names a host command anywhere still
counts as host, so routing and the `host-exec` permission check can never treat
a host command as a container, whichever order the checks run in.

Worker admission and the owned runner check the same contract, so a control
message can't bypass the API. The job schema and stored definitions changed,
so the protocol and state generations in `src/compatibility.rs` advanced
together. Before 1.0, an old cluster starts fresh rather than reading an old
definition differently.

**One node, two backends.** A node that runs both containers and host commands
uses `bun --runtime mixed`, which builds a `MixedGrill<C, H>`. The type is
generic over its container backend `C` and host backend `H`. Rust
*monomorphises* generics: it compiles a separate copy of the type for each
concrete pair, so production gets a `MixedGrill<RuncGrill, ProcessGrill>` with
no dynamic dispatch, and the portable tests get one built from two mocks.
`--runtime runc` stays container-only and refuses host jobs. The adapter never
falls back to the other backend after a failed launch.

The adapter keeps a small route journal recording which backend owns each
instance, written before creation. Status and recovery read that journal rather
than guessing from a PID. Switching an instance to the other backend needs
positive proof that the original owner retired. A missing route isn't
permission to recreate: both backends' inventories must prove the identity
absent first.

That rule broke the first time the 0.2.0 soak switched a node from
`--runtime runc` to `--runtime mixed` (#823). The harness rewrote the unit file
and killed Bun with `SIGKILL`; the node's containers kept running, as they're
meant to. The new Bun read its launch inventory during startup recovery, found
a runc launch for `frontend-2`, and looked for its route. A runc-only Bun never
writes routes, so the route directory didn't exist, and the first check on it
returned a bare "No such file or directory". Recovery treated that as fatal,
systemd restarted Bun, and the same read failed seventy-four times in a row.
The `runc` and `exe` processes systemd kept reporting weren't a half-finished
`runc create`. They were the container's own launcher (Bun's binary, run
through `/proc/self/exe`) and the `runc run` under it, doing their job.

A launch without a route isn't the same as a lost route, though. Each backend
keeps its own ownership journal, and a launch that exactly one backend lists
has an owner we can prove. So before anything reads the inventory, a mixed Bun
calls `route_unrouted_launches`, which writes a route for every such launch,
pointing at the backend that listed it:

```rust
for (id, hosts) in owners {
    let [(host, true)] = hosts[..] else {
        continue;
    };
    // ... store a route to `host`'s backend, under the route's lock ...
}
```

`hosts` is a `Vec<(bool, bool)>` with one entry per backend that lists the
instance: whether that backend is the host one, and whether the launch fits
it (a host command on the host backend, an image on the container one).
`hosts[..]` views the vector as a slice, and the pattern `[(host, true)]`
matches only a slice of exactly one element whose second field is `true`,
binding the first field to `host`. `let PATTERN = value else { ... };` is
Rust's *let-else*: if the pattern doesn't match, the `else` block runs and must
leave the scope (here, `continue`). In Go you'd write
`if len(hosts) != 1 || !hosts[0].fits { continue }; host := hosts[0].host`,
and nothing would stop a later edit from indexing before the check.

Everything else still gets no route, so recovery refuses it as before. An
instance both backends claim is conflicting ownership, not a runtime switch.
An image app that `--runtime process` ran as a host process wouldn't fit
either: the mixed runtime would run it in a container, so it couldn't adopt
that execution (#827). That case is gone in 0.2.1: the process runtime refuses
image apps (#914), and 0.2.1 starts from fresh state, so no such launch exists. An instance that already has a route keeps it, so running the step
on every start changes nothing after the first.

The fix shipped, and the next soak failed at the same step (#839), this time
with "instance default__frontend-2 was started with a different runtime
configuration". Every runc launch records the configuration it ran under: the
runtime directories, the `runc` program, the node's subnet index and the
address of the workload DNS resolver. Recovery refuses a live launch whose
record differs, because a container prepared with one resolver mounted can't
be adopted by a runtime that would prepare it with another. The runc node had
run with DNS on. The mixed Bun routed its launches straight after choosing the
runtime, and only gave that runtime its resolver a few lines later. To the
routing step, every container looked like it came from some other
configuration.

The tests for #823 built the runc and the mixed runtime with the same
configuration, so they couldn't see the order. The fix moves the step into one
function, `prepare_runtime`, that does both in the only order that works:

```rust
async fn prepare_runtime(
    runtime: AnyGrill,
    section: &DnsSection,
) -> anyhow::Result<(AnyGrill, Option<WorkloadDns>)> {
    let (runtime, dns) = configure_dns_runtime(runtime, section)?;
    route_previous_runtime_launches(&runtime).await?;
    Ok((runtime, dns))
}
```

`configure_dns_runtime` takes the runtime by value and hands back a new one
with the resolver set, so the old, resolver-less value can't be used by
accident: after the first line it has been *moved*, and the compiler rejects
any later use of it. Binding the resolver's sockets is a separate step that
runs afterwards, so a test can call `prepare_runtime` without root. The
regression tests write a launch into runc's own journal the way a runc Bun with
DNS on does, then hand `prepare_runtime` a mixed runtime built the way Bun
builds it. Swap the two lines and the test fails with the soak's error. A
second test does the same with DNS off, where neither runtime has a resolver.
The resolver was the only part of the configuration that differed: both
runtimes build their runc backend with the same function, from the same
directories, `runc` program, user and hostname.

A file lock serialises route changes, and the adapter moves that lock into a
spawned task. If the caller's future is dropped mid-create, the lock stays held
until the runtime operation really finishes. That's right for create and stop.
It was wrong for `exec`. `relish exec app -- sleep 3600` held the lock for an
hour: the agent's 300-second timeout dropped the caller's future, the spawned
task kept going, and `stop` waited behind it. `exec` doesn't change a route, so
it now reads the route without the lock and awaits the backend in the caller's
own future. Dropping that future drops the backend call.

Inventory snapshots had the same disease. We had routed them through the
exclusive lifecycle claim used by create, start and retirement, so a read could
queue behind a mutation. A public run of a thousand fresh containers never
finished, because every snapshot timed out behind live container work. Later,
after a slot switched from containers to host jobs, inventory waited on the
claim now held by the running host replacement. Reads now take no claim. They
read the atomically published route files, or ask the original backend for its
retirement receipt, and change nothing. Anything that changes execution
authority keeps the stronger fence. A snapshot is observation.

Lock-free reading has its own trap. Route files are replaced the safe way:
write a temporary file, then `rename` it over the old one, so a reader sees the
old route or the new one, never half of each. The reader opens the file, then
checks it's a private file with exactly one link, the guard against someone
planting a hard link to a file they control. But a reader that opens the old
file a moment before the rename is left holding a file that has just lost its
only name, and its link count reads zero. Our check called that tampering, and
the orchestrator logged "state unavailable" for an executor about once a run.
A planted hard link has *two or more* links; zero means "replaced while you
were looking". `read_bounded` now opens the path again in that case, a bounded
number of times, and the test reproduces the exact interleaving: open, rename,
validate.

Forgetting has races of its own. An executor pool forgets each executor
as it goes idle (#678): the host backend renames the executor's directory into
a private `forgotten-process-owners` directory and deletes it there, then the
mixed adapter removes the route and its lock. A three-node leader-loss test
failed its very last line, `remove_dir_all` on the fixture, with "Directory not
empty" (#924). Listing the fixture at that moment named the writer: a route
lock, `runtime-routes/<executor>.lock`, created four milliseconds earlier. The
test had waited until no executor was `Running`, cancelled the nodes, and
deleted the tree. But a pool goes on retiring an executor after the runtime
reports it stopped. It still removes the executor's files and forgets its
identity, and taking the route's lock recreated the directory the test had
just removed. Nothing was lying about being retired. The test was asking the
wrong question.

Looping the test in the VM turned up real bugs on the way. Forgets of
different executors run at once and share the garbage directory, and each one
starts by sweeping what earlier forgets left there. So one forget could delete
another's directory mid-deletion, and the loser failed with "No such file or
directory". Its executor was already out of the inventory, but the adapter
gave up before removing the route, and the pool logged `metadata kept` about
once a run. The deletion now treats a tree that someone else finished as
deleted:

```rust
fn remove_forgotten(path: &Path) -> io::Result<()> {
    loop {
        match std::fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                match std::fs::symlink_metadata(path) {
                    Err(absent) if absent.kind() == io::ErrorKind::NotFound => return Ok(()),
                    Err(other) => return Err(other),
                    Ok(_) => {}
                }
            }
            Err(error) => return Err(error),
        }
    }
}
```

A match arm can carry a guard, `if error.kind() == ...`, and only matches when
the guard holds. Any other error still fails the forget. The loop can't spin
for ever: every pass removes what's left of a tree that only shrinks.

The second bug was in inventory, three times over. Every layer builds its
snapshot the same way: list a directory, then read each entry. The host
backend lists its owner directories and loads each record; the runc intent
journal lists its records and loads each one; the mixed adapter lists both
backends and then reads each launch's route. A forget that finishes between
the list and the read leaves the reader holding a name with nothing behind
it, and all three failed the whole snapshot: "No such file or directory",
"runtime intent disappeared during inventory", "mixed-runtime route is
absent". That's the error an agent turn gets when it needs a complete
inventory, so a busy job node could refuse turns while its pools tidied up.
It also broke the forgets themselves, because a forget reads the inventory
to prove the executor has gone, and gave up with the route still on disk.
The runc variant of the leader-loss test, once it checked that every executor
was really forgotten, failed four runs in twenty-nine on exactly that.

Each fix leans on the same fact: a forget unpublishes with one `rename`, and
publication is atomic too, so a published entry is never half there. A name
that was listed and is now absent has left, and the snapshot leaves it out.
(The 0.2.1 train had already met the runc and host halves of this race from
the other side, an app instance forgotten during startup adoption, and fixed
them the same way: chapter 1 tells that story, #877. When the two lines of
work met, the train's version of those two reads stayed.)
The mixed adapter needs one more step, because its two halves live in
different places. A forget removes the backend's launch before the route, so
a missing route means the backend no longer lists the launch, which has just
left, or still lists it, which is a real inconsistency the snapshot still
refuses. The mock runtime can now answer one inventory read from before a
change, which makes that test exact: it failed with the error from the VM
before the fix. The host and runc tests race many forgets against a reader
and failed every run or most runs before.
The runc one does real durable work to get there: 128 generations claimed,
published, retired and forgotten, about nine full syncs each. On macOS every
`sync_all` is an `F_FULLFSYNC`, which waits for the drive's whole cache, so
the test takes about 3 s alone and 32 s beside twelve processes doing the
same. Inside a `make ci` on a busy Mac Studio it once ran out of nextest's
60 s ([#2009](https://github.com/reliaburger/reliaburger/issues/2009)). Its
verdict is an error, not a time, so `.config/nextest.toml` gives it 180 s as a
hang guard rather than fewer rounds.

The test now waits for the real end state while the nodes still run: no
launch in the inventory and no route files left. The lost leader's pool went
with its control plane, so its idle executors stop without being forgotten;
the test runs the startup sweep a restarted Bun would run for them. Only then
does it cancel the nodes. Each node's task-array leader loop is detached and
ends after its current tick, which may still write a ledger, so the test keeps
a `Weak` reference to every node's task-array service and waits for those
references to die. `Arc::downgrade` makes a `Weak` from an `Arc`: it points at
the same value but doesn't keep it alive, and `strong_count` says how many
`Arc`s still do. When that reaches zero the service is gone, and nothing it
owned can write any more.

That startup sweep missed something, and a soak found it. In the fifth 0.2.0
candidate, a follower's Bun was killed and took more than five minutes to
settle, against a budget of 300 seconds (#952). Other follower kills in the
same run settled in thirty. Every finding on the slow node traced back to one
empty directory: `default/executor-<prefix>-reuse/3` under the Reliaburger
cgroup tree. Nothing ran in it, and no runc container, network namespace,
address lease or intent record existed for that executor.

Here's how it got there. A reusable executor's cgroup has two levels: the
slot group, and inside it the runtime's `helper` leaf and the pool's `task`
leaf. The runtime owns the helper, so retiring the container removes it. The
slot group belongs to the pool, which removes it when it retires the
executor. Kill Bun and the pool dies with it. The restarted Bun's startup
retirement stops the old executors and removes everything the runtime owns,
the startup sweep forgets their records, and the slot group stays where it
is. It goes only when the new pool starts an executor in that slot and later
retires it. The pool picks the lowest free slot, so slot 3 is only used when
four tasks run at once, and under the soak's job load that took anything from
forty seconds to over five minutes. So the time to settle wasn't creeping up
from one candidate to the next. It depended on which slot had been left
behind, and on when the load next needed it.

Raising the budget would have hidden a real leak. The cleanup Bun actually
has to do takes seconds. The startup sweep now also removes this node's slot
groups when no launch in a complete runtime inventory owns them:

```rust
let path = slot.path();
if removed(&path.join("task")) && removed(&path.join("helper")) && removed(&path) {
    count += 1;
}
```

`removed` is a closure that counts a missing directory as removed. The sweep
only ever calls `remove_dir`, which is `rmdir`, and the kernel refuses to
remove a cgroup that still holds processes or child groups. So a slot that's
somehow still in use stays put, with no extra check needed. Without a
complete inventory nothing proves a slot vacant, and the sweep leaves them
all. The unit test stands in for the cgroup tree with plain directories, and
it failed before the change. The privileged leader-loss test now also checks
that the lost node leaves no slot groups behind once its sweep has run.

The soak harness made this harder to see than it needed to be. Its inventory
reported the leftover as `invalid owner JSON`, the same words as #946, which
we'd read as a torn write. The record wasn't torn. It wasn't there at all.
The reader wrapped every failure (missing, unsafe, too big) in that one
message, because its own error type inherits from Python's `ValueError`, and
that's what the JSON decoder raises too. Now only a record that was read and
doesn't parse is called invalid JSON, and the message carries its path, size
and first and last bytes. A slot group with no record says so.

That message then caught something that wasn't a leak. The eighth candidate's
job soak failed one heavy check on a slot group with no record, but this time
the slot was brand new (#980). A cold host executor slot gets its cgroup
first, and its owner record only when the process owner prepares the launch,
an fsync later. On a busy node that gap lasts seconds. The inventory already
retried three times to ride out churn, but back to back, in a few
milliseconds, so all three landed in the gap. Now an attempt that still finds
errors waits half a second before the next, for five seconds in all. A
leftover slot like #952's never gets a record, so it still fails, five
seconds later. Settle checks had absorbed the same signature several times
in earlier runs, because a settle waits for two clean checks in a row. A
heavy check gets one go, which is why it took until the eighth candidate to
fail a run.

The next failure looked much worse and wasn't ours either. Six hours into the
same candidate's 12-hour job soak, the kernel's out-of-memory killer killed
Bun on node 1, three times in twenty minutes (#982). Bun itself never went
above 380 MiB. The memory belonged to `lima-guestagent`, Lima's helper inside
the VM, which held 1 GiB and 58,500 open sockets. Every request from the
harness to the API crosses into the VM through Lima's port forwarder, and
the default one leaked a socket per connection (lima-vm/lima#5210, fixed
upstream in 2.2.0). Node 1 serves the API, so it took nearly all of them.
The guest agent protects itself from the OOM killer and Bun didn't, so Bun
was the one killed. The soak now uses Lima's SSH forwarder, the quickstart
will move to a fixed Lima (#983), and Bun should stop being the kernel's
first choice when memory runs out (#984). A soak that only watched Bun's own
memory would have called this a Bun leak. Asking the kernel what it killed,
and what was holding the memory, settled it in a minute, once someone thought
to log in to the live VM and ask. The soak asks now (#985). Every heavy check
and every failure bundle keeps each node's `/proc/meminfo`, its biggest
processes by RSS, the guest agent's RSS and open files, and any OOM report
from the kernel log, cut from "invoked oom-killer" to "Killed process" so the
per-process table comes with it. The same triage found a quieter gap. Bun had
restarted three times without a harness kill, but only the first became a
failure: the checker bundles one failure per check and node every half hour,
and the next two looked like repeats of it. A restart count that rises again
is a new restart, so each rise is now a failure of its own.

The SSH forwarder had a flaw of its own. It sets up each port with one
`ssh -O forward`, and if that fails just after a boot, it logs the error and
never tries again. In the 12-hour jobs final it cut node 3 off from the Mac
after an upgrade walk, and node 1 after a power-off. Inside, the cluster was
fine. Outside, the harness saw settles time out, podinfo answer `000`, a
`version ?` from the upgrade walk and a pulse fail: twelve failures that all
looked like ours. The evidence that would have said otherwise, Lima's
host-agent log, had been truncated by the next time those VMs started. Any
forwarder can lose a port, so the harness now checks for exactly that
(#987). Every check asks each forwarded port for a real HTTP answer from the
host. A TCP connect isn't enough, because Lima's default gRPC forwarder
accepts every connection on the host whether or not anything is behind it.
When the host gets no answer, the harness asks the same port from inside the
guest over `limactl shell`, which goes through SSH rather than the forwarder.
Served inside but not outside, for more than a minute, is one `host-forward`
failure for the whole incident, and the podinfo and registry checks that went
through that port stop counting against the product. The harness also keeps
each VM's host-agent log before every stop. And the job controller now counts
which node missed a request and which node answered it instead, because the
`leak-rss` on node 2 in that run was node 2 serving node 1's share of the API.

A mixed node also has to describe itself honestly. It reported its runtime as
`runc+process`, which the capability classifier didn't recognise, so the
secrets catalogue skipped all its container tests. Now the classifier sees the
container backend on a mixed node, and reports the host backend only when the
executable allowlist is configured. Host commands run with Bun's own authority.
A container capability on the same node must never be read as isolation for a
host workload.

### Keeping a container warm

`shared-runc` keeps the expensive part of a container (its namespaces, network,
mounts and runtime owner) and throws away the cheap part (the process). Which
commands may share one container? Ones that would have got an identical
container anyway. That's the *compatibility key*: a SHA-256 hash of the job
template with the per-command fields removed.

`ExecutorKey::new` clones the template, clears `command`, `exec`, `script`,
`schedule` and `run_before`, fills in the default namespace and resource
ranges, serialises the result to JSON and hashes it. What's left is the pinned
image digest, the namespace, the environment, the CPU and memory ranges and
the process limit. Two
different commands with the same image and limits share a key. A different
memory limit or a rotated credential gets a different container. The key also
refuses an image that isn't pinned by digest: `myimage:latest` can move under a
warm container, and then "compatible" would be a lie.

The profile has a third limit. Every command's task cgroup got `pids.max =
256` from the day executors shipped, and threads count against it. A JVM
starts dozens of threads before it reads a byte, so a heavily threaded command
could hit `EAGAIN` on `clone` with no way out except a fresh container. Issue
#741 made it a job field, `pids = 2048`, beside `cpu` and `memory`:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u32", into = "u32")]
pub struct PidsLimit(u32);

impl TryFrom<u32> for PidsLimit {
    type Error = ConfigError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        if !(1..=Self::MAX).contains(&value) {
            return Err(ConfigError::InvalidResourceValue { /* ... */ });
        }
        Ok(Self(value))
    }
}
```

That's the `try_from` trick from Chapter 5's image mirrors. serde reads a
plain `u32`, then hands it to our `TryFrom`, and a failure there is a
deserialisation error. So there's no separate validation pass to forget: TOML,
the JSON API and a Raft entry all go through the same check, and code that
holds a `PidsLimit` knows it's between 1 and 32,768. Why refuse 0? Because
`pids.max = 0` means a command that can't even be born. Why 32,768? It's the
kernel's traditional `pid_max`, and a command that wants more threads than a
small machine has PIDs wants to be an app.

The default stays 256 for reused executors, and the key treats an omitted
limit and an explicit `pids = 256` as the same container. A fresh `runc` job
takes the limit as the OCI `pids.limit` when it sets one and has none
otherwise, which is exactly what an omitted `memory` does there too. One line
in the executor start is easy to miss. The helper's OCI resources are built
from a clone of the job template, so without `helper_profile.pids = None`
runc would write the job's 2,048 over the helper's own limit of 16.

A pool holds at most 32 of these containers per node, each running one command
at a time. A chunk of a thousand indexes is still a queue, not a thousand
processes. Here's the checkout:

```rust
async fn slot(
    &self,
    key: ExecutorKey,
    reservation: crate::meat::Resources,
    holder: Option<u64>,
    cancel: &CancellationToken,
) -> Option<(usize, Option<Context>, Option<ResourceLease>)> {
    loop {
        let changed = self.changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        // ... return None if already cancelled
        let mut slots = self.slots.lock().await;
        let warm = (!self.budget.has_waiters())
            .then(|| {
                slots.iter().position(|slot| {
                    !slot.busy
                        && slot
                            .context
                            .as_ref()
                            .is_some_and(|context| context.key == key)
                })
            })
            .flatten();
        let selected = warm.or_else(|| choose_cold_slot(&slots));
        if let Some(index) = selected {
            // ... charge the budget for an empty slot before any image I/O
            slots[index].busy = true;
            if lease.is_some() || slots[index].context.is_some() {
                slots[index].holder = holder;
            }
            slots[index].key = Some(key);
            return Some((index, slots[index].context.take(), lease));
        }
        drop(slots);
        tokio::select! { biased; () = cancel.cancelled() => return None, () = changed => {} }
    }
}
```

The function prefers a free slot whose container already has our key. Failing
that, `choose_cold_slot` takes an empty slot, and only when there's none does
it pick the free slot whose container has been idle longest, which it will
retire. Our first version took the first free slot it found, so with two
profiles taking turns, each could throw out the other's warm container while
an empty slot sat next to it. If nothing's free, it waits for a change and
tries again.

`holder` records which run has the slot, but only once there are resources
behind it: a reservation charged right here, or a container that already holds
one. A node reports its busy slots plus the ones that still fit as its
capacity. So a caller that got a slot but is still queued for resources must
not count. If it did, the node would advertise a slot it can't run anything on,
and the leader would send work there instead of to a free peer. Such a caller
becomes the holder only when `admit` charges its reservation. A caller that
retires another profile's container drops back out until its own reservation
is charged. Our first version recorded every caller at checkout, and #654's
author found the phantom slot in review.

A few Rust details carry weight. `bool::then` turns `true` into `Some(value)`
and `false` into `None`, and `.flatten()` collapses the resulting
`Option<Option<usize>>`. So the whole `warm` expression reads: "only if nobody
is queued for resources, find a compatible idle slot". That condition matters.
Without it, a steady stream of tiny jobs could keep reusing warm containers
forever while a large job waited for capacity that never came free.

`Option::take` moves the container context out of the slot and leaves `None`
behind. The caller now owns it. So what happens if the caller's future is
dropped halfway through a command? Our first version left the slot `busy` with
no context and its reservation quarantined, which was safe but permanent: only
a Bun restart freed them. Nothing in production drops that future today
(chunks are cancelled by token, not by abort), but a latent leak is still a
leak.

The fix is a *drop guard*. `run` wraps the slot and its context in a
`Checkout` the moment it gets them, and every normal exit hands them back
through `Checkout::release` or `Checkout::retire`, which set a `returned`
flag. Rust runs a value's `Drop::drop` when it goes out of scope, and that
includes being dropped mid-`.await` inside an abandoned future, like a Go
`defer` that also fires when someone else stops your goroutine. If `returned`
is still false there, the guard moves the context into the slot's `retiring`
place, and the eviction loop retires it on its next tick, the same as any
executor that missed its retirement deadline:

```rust
impl<G: Grill + Clone + 'static> Drop for Checkout<G> {
    fn drop(&mut self) {
        if self.returned {
            return;
        }
        let pool = self.pool.clone();
        let index = self.index;
        let context = self.context.take();
        // Drop can't wait for the slot lock, so a task finishes the hand-over.
        let handoff = async move {
            let mut slots = pool.slots.lock().await;
            match context {
                Some(context) => { /* ... clear the holder, park it in `retiring` */ }
                None => vacate(&mut slots[index], None),
            }
            drop(slots);
            pool.changed.notify_waiters();
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(handoff);
        }
    }
}
```

`drop` is synchronous, so it can't `.await` the tokio mutex. It moves what it
needs into an `async move` block and spawns that instead. This is also why
`run` now takes `self: &Arc<Self>` rather than `&self`: the spawned task has to
own a reference to the pool, and cloning the `Arc` gives it one. The guard owns
the context the whole time, even while a retirement borrows it, so there's no
moment where dropping the future loses it.

The waiting is the subtle part. `Notify::notified()` creates a future, and
`enable()` registers it *before* we look at the slots. Without that, a slot
could be released between our check and our wait, and we'd sleep through the
notification. `tokio::pin!` fixes the future in place on the stack, which
`enable` needs. `tokio::select!` waits for whichever finishes first, and
`biased;` makes it check cancellation first rather than picking at random.

**The helper.** Inside each warm container, PID 1 is a small static C program.
Rust keeps admission, credentials, outcomes and retirement; the helper only
forks commands and reports on them. Static linking means the image doesn't need
a particular libc or a worker framework of its own. Bun ships the helper inside
its own binary, and that's the first time we've compiled C into the Rust build.

A *build script* is a `build.rs` file at the crate root. Cargo compiles and
runs it before compiling the crate, and anything it prints as `cargo:...` is an
instruction back to Cargo. Ours compiles `helper.c` twice:

```rust
fn compile_executor() {
    println!("cargo:rerun-if-changed=src/bun/reusable_executor/helper.c");
    // ... choose the compiler from CC_<target>, CC or plain `cc`
    for (name, host) in [
        ("rb-executor-helper", false),
        ("rb-host-executor-helper", true),
    ] {
        let output =
            std::path::PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo output directory"))
                .join(name);
        let mut command = Command::new(&compiler);
        command.args(["-O2", "-static", "-std=c11", "-Wall", "-Wextra", "-Werror"]);
        if host {
            command.arg("-DRB_EXECUTOR_HOST");
        }
        let result = command
            .arg("src/bun/reusable_executor/helper.c")
            .arg("-o")
            .arg(output)
            .status()
            .expect("failed to execute static Linux C compiler");
        assert!(
            result.success(),
            "static executor helper compilation failed"
        );
    }
}
```

`OUT_DIR` is a scratch directory Cargo gives each build script, so generated
files never land in the source tree. `for (name, host) in [...]` destructures
each tuple in the array as it loops, like Python's `for name, host in ...`.
`main` only calls this when `CARGO_CFG_TARGET_OS` is `linux`, the target being
built for rather than the machine doing the building. And yes, that's
`expect` and `assert!`. Panicking is how a build script says "this build
failed", so the no-panics rule for production code doesn't apply here.

The pool then embeds both executables:

```rust
const HELPER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/rb-executor-helper"));
const HOST_HELPER: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/rb-host-executor-helper"));
```

All three macros run at compile time. `env!` reads an environment variable
while compiling (Cargo sets `OUT_DIR`), `concat!` glues string literals, and
`include_bytes!` copies the file into the binary as a fixed-size byte array,
which the `&[u8]` constant borrows for the life of the program. At run
time Bun writes those bytes into the container's private bootstrap directory.
There's no install step and no chance of a helper from a different build.

That bootstrap directory came from a bug. Our first version bind-mounted the
helper as a file into the shared unpacked image, which made runc create a file
mountpoint there. Two containers starting at once raced to create it, and the
first jobs failed with `file exists`. The helper now runs from a private
directory bind, and the image needs no mountpoint at all.

**What a command gets.** The helper starts each command in a sibling task
cgroup, as a separate uid, without the helper's capabilities or descriptors,
with private mount and IPC namespaces, fresh scratch filesystems and an
explicit environment. The image root stays read-only. The PID and network
namespaces are shared between commands in the same container. That's the
isolation trade-off you opt into with `shared-runc`, and why it's not the
default.

Bun talks to the helper over a private Unix socket. It authenticates the peer
against the container's real init process, rather than trusting a PID written
in a message. Every command carries a sequence number. Each message back
(started, output, exited, cleaned up) repeats it, and Bun refuses any message
whose sequence doesn't match the command it's waiting for, so a late message
from one command can never be read as news about the next.

**Positive retirement.** When is a slot safe to reuse? Not when the command
exits. It may have left a background child running, and that child would share
the next command's cgroup and limits. Bun asks for cleanup; the helper kills and
reaps every remaining descendant and replies with a cleanup receipt for the same
sequence; Bun then checks the task cgroup's `cgroup.events` says
`populated 0`. Only then is the slot free. We call this *positive* retirement:
we act on proof that something is gone, never on the absence of news. A
timeout, a cancellation or a missing receipt retires the whole container
instead. Recovery after a Bun restart carries the same obligation, including
the sibling task cgroup, before any work is replayed.

**Kernels without `cgroup.kill`.** `cgroup.kill` arrived in Linux 5.14. On
Debian 11's 5.10, the file doesn't exist, and cgroupfs won't create files, so
`std::fs::write` (which opens with `O_CREAT`) fails with `EACCES`. Our check
only forgave `NotFound`, so retirement failed forever. Every idle executor was
evicted after a second and quarantined with its slot busy and its reservation
charged to the budget apps share. Thirty-two executors later, the node could
schedule nothing at all.

`src/grill/kernel.rs` now asks the kernel once, the first time a runner wants
an executor. It reads the release for `clone3(CLONE_INTO_CGROUP)` (5.7, inside
the node's 5.8 minimum), checks `/proc/thread-self/children` for the host
helper, and makes a scratch cgroup to try writing its `cgroup.kill`. Any error
from that write means "unsupported", not just a missing file. The answer lives
in a `static OnceLock`, Rust's thread-safe run-once cell, like Go's
`sync.Once` with the value attached. Missing `clone3` or the children file
turns the pool off, so jobs take the fresh path or refuse with a reason.
Missing `cgroup.kill` doesn't: retirement falls back to freezing the task
group, so nothing in it can fork, then sending `SIGKILL` to every pid in
`cgroup.procs`. A frozen process still dies of a fatal signal. The retirement
loop repeats that until `cgroup.events` says `populated 0`, which is the same
proof it waited for before. The write also opens the file without `O_CREAT`
now, so a missing interface file says so instead of hiding behind `EACCES`.

**Cancelling a cold start.** Preparing a cold executor can take as long as an
image pull. That work used to run outside any `select!`, so cancelling an
array waited for the pull to finish. Now the pull runs as its own task and the
attempt races it against cancellation and the deadline. An interrupted attempt
walks away and lets the pull finish filling the cache, rather than dropping it
halfway through unpacking a layer. Starting the helper is different: runc
calls must never be abandoned halfway, or retirement can't tell what they left
behind. So `start` takes a `stop` token that it checks between runtime calls
and races only against the ten-second wait for the helper to connect. Either
way the half-started context is retired, and the slot and reservation come
back. The same change moved the start-up filesystem work (creating
directories, permissions, `chown`, preparing cgroups) onto the blocking pool
with `spawn_blocking`, off the async worker threads.

For a while only half of that was tested. The gated pool tests used a helper
that never connects, which proves the wait for the helper is interruptible.
Nothing proved the pull was, because the test mirror serves a 2 MB layer from
loopback in milliseconds. How do you cancel something mid-pull when the pull
is over before you can blink? You slow the registry down (#740).
`tests/support/slow_registry.rs` is a small axum server that sits in front of
the pinned-image mirror, the way the mirror sits in front of a public
registry. It forwards manifests at full speed and trickles every blob out at
64 KiB a second, so the bytes are still the mirror's own and the client still
checks every digest. The pacing is a stream adaptor:

```rust
let paced = chunks.then(move |chunk| {
    let shared = Arc::clone(&in_flight.0);
    async move {
        tokio::time::sleep(pause).await;
        // ... count the bytes ...
        chunk
    }
});
response.body(Body::from_stream(paced)).unwrap()
```

`then` comes from the `StreamExt` trait and works like `map` on an iterator,
except each item goes through an `async` block, so a `sleep` between chunks
holds the next one back. The `move` closure owns `in_flight`, a guard whose
`Drop` takes one off the count of blobs still being sent. The closure lives
inside the stream and the stream lives inside the response body, so when a
client hangs up mid-blob, hyper drops the body and the count goes down. Go's
`defer` would need the handler to still be running; in Rust the cleanup goes
wherever the value goes.

Two tests in `tests/owned_task_arrays.rs` use it, under `make test-linux`.
`runc_cancelling_an_array_interrupts_a_slow_cold_pull` starts a two-task
shared-runc array on a node that has never seen the image, waits until the
registry is partway through the layer, then cancels. The chunk has to return
within five seconds, with both tasks counted as not run, the reservation
back, and no executor, network namespace or slot cgroup left over.
`runc_a_deadline_interrupts_a_slow_cold_pull` gives its task a three-second
deadline instead, and expects it to fail at the deadline rather than half a
minute later when the pull would have finished. Both also check that a blob
is still on the wire when the attempt returns. That proves two things: the
attempt really did stop mid-pull, and the pull carries on filling the cache
without it. We checked the tests can fail, too. With the pool's pull put
back outside the `select!`, both waited out the whole pull.

**Retrying a cold start that failed.** On 11 October a privileged CI run failed
one task out of six with `container rbtest-batch__executor-…-1 state
unavailable: runtime command … did not finish within 5s`. Every runc call the
owned runtime makes runs under its own durable owner process and gets five
seconds to finish. Starting an executor polls `runc state` until the
container's init is running, and on that loaded runner one poll missed the
bound. The pool reported the failed start as `SpawnFailed`, the outcome for a
binary that doesn't exist, so the task pool never retried it. Yet the user's
command hadn't run anywhere: it's only sent once the helper connects.

We tried to reproduce the slow call in the Lima VM first, as root, with
eighteen busy loops on six CPUs and then twelve busy loops plus four writers
doing `dd conv=fsync` in a loop. In 27 runs of the test, no runtime command
took over a second. So the five-second bound has plenty of headroom, and
raising it would only move the edge. What the failure showed was a real gap:
a transient failure of *our* machinery cost a task one of its attempts, or
all of them with `max_attempts = 1`.

Now a cold start that fails on a runtime, I/O or helper error retires that
executor and starts one fresh one, at most twice in all
(`STARTUP_ATTEMPTS`). Both share the command's deadline, and the retry happens
only once the first executor has positively retired. One that hasn't stays
quarantined with its slot, exactly as before. A refusal about the job itself,
such as an unpinned image, isn't retried: a second executor would refuse it
too. `ExecutorError::is_transient` makes that split.

The loop hit a borrow-checker lesson on the way. `tokio::pin!(started)` pins
the start future on the stack, and that future holds a mutable borrow of the
slot's context until it's dropped. Our first version matched on the result
in the same scope and then called `checkout.retire()`, and the compiler
refused: `checkout` was still borrowed by a future we'd finished with. The
fix is to give the future a smaller scope that ends in a value:

```rust
let startup = {
    let started = self.start(new, &template, profile, &stop);
    tokio::pin!(started);
    tokio::select! { biased;
        outcome = interrupted() => {
            stop.cancel();
            let _ = (&mut started).await;
            Startup::Interrupted(outcome)
        }
        result = &mut started => match result {
            Ok(()) => Startup::Started,
            Err(error) => Startup::Failed(error),
        },
    }
};
```

The block's closing brace drops `started`, the borrow ends with it, and the
`Startup` enum carries out everything we need to decide what's next. In C you
could keep using the struct here and hope the future was done with it. Rust
makes you say so.

`runc_executor_start_that_misses_its_bound_retries_on_a_fresh_executor` wraps
the real runc runtime and reports the CI error after a real start. The first
command succeeds on the second executor; when every start fails, the command
gets the runtime's reason after exactly two starts, with the budget returned
and nothing left running. Against the old pool it fails with the same
`SpawnFailed` CI saw.

**A failed task that said nothing.** The leader-loss test with shared-runc
executors then failed in the Lima VM: one task out of 3,000 ended `Failed` on
its first attempt after 7.8 seconds, with no exit code and no output. That test
stops the leader's control plane halfway through the array, so we suspected a
task lost to leader loss. It wasn't. The task ran on a surviving node, in a
chunk the lost leader never held. Logging the pool's errors showed what had
happened. Before a cold executor starts, the pool pulls its image to resolve
the command, and runc pulls it again to build the bundle. The image is pinned
by digest and already unpacked, but each pull still reads its manifest from
the registry. The VM ran the test straight from `cargo test`, without the
local mirror that `make test-linux` puts in front of the pinned images, so
dozens of cold executors read manifests from `public.ecr.aws` at once. Its
anonymous rate limit answered `TOOMANYREQUESTS`. The registry client retried
that four times with backoff, which is the 7.8 seconds, and then gave up. An
image that can't be pulled is a `SpawnFailed`, so the task failed for good.
(Until #889, that is: "A task that failed before it ran", below, splits that
outcome in two.)

The test now refuses to start without the mirror and says why. The real bug
was that nobody could see any of this. The pool's `SpawnFailed` carried its
reason in the outcome, but the task records only output for a failed task,
and the pool left that empty. A failed shared-runc task showed no reason in
`relish batch logs`. Now the pool writes the reason into the task's output, as
the fresh-launch path always did. The unit test
`a_command_that_never_starts_says_why_in_its_output` asks the pool for more
than its node can hold and checks that the refusal is the task's output.

The mirror only hid the rate limit, though. At a million jobs the same burst
happens in production, against whatever registry a customer's images live in,
and no mirror stands in front of it. So in 0.2.1 we fixed the pull itself
(#790). Think about what the two manifest reads were for. A digest names exact
bytes. If the node already holds bytes that hash to that digest, and has
already unpacked the layers they name, what could the registry possibly tell
it? Nothing. It can only be slow, or say no.

Now a pull that verifies a digest-pinned image also keeps the raw bytes it
verified, each under the digest that names it, in `metadata/sha256/` beside
the layer blobs: the index the pin names (if it names one), the platform
manifest and the config. The next pull of that pin starts with
`pinned_image_from_local`. It reads the pinned root and hashes it, picks the
platform entry exactly as a registry pull does, reads that manifest and
checks its hash and size, then does the same for the config. If the rootfs
generation those layer digests name has its `.complete` marker, that's the
image: no request leaves the node. Any miss (a file that's absent, a byte
that's changed, a generation that never finished unpacking) returns `None`,
and the pull goes to the registry as before and rewrites the files it
verified. The pool's pull and runc's create both call `pull_and_unpack`, so
both get it for free. A cold executor for a warm pin costs zero registry
requests instead of two.

We kept two rules from the registry path. First, local bytes are trusted only
because their hash matches the digest the job asked for, never because of a
file name or a tag. `metadata_path` refuses anything but a well-formed sha256
digest, so a hostile descriptor can't steer it outside the directory either.
Second, a tag reference never takes this path. `nginx:1.29` today may be a
different image from `nginx:1.29` yesterday, and only the registry knows
which. This is one more reason the job API insists on digest pins.

`Option` makes the fallback easy to read. Every step of the local lookup can
miss, so it returns `Option<PulledImage>` and uses `?` on each one. In a
function that returns `Option`, `?` on a `None` returns `None` straight away,
and `.ok()?` turns a `Result` into an `Option` first, dropping its error. It's
the same early return that `?` does for errors, without inventing an error
type for "not here, ask the registry".

The tests use the image store's counting fake registry, which now counts
every request. `a_warm_digest_pinned_pull_makes_no_registry_requests` pulls a
pin once, then pulls it again through a second store over the same directory
(what runc's create sees after the pool's pull) and expects zero requests,
for a pinned manifest and a pinned index.
`warm_pinned_cold_starts_survive_a_registry_that_rate_limits_every_request`
switches the registry to `429` for everything after the warm-up and runs 32
pulls at once: all succeed, with no request. Before the fix they waited out
the client's retries and failed. Two more tests pin down the security side:
tampered local metadata is ignored, refetched and verified, and a tag always
asks the registry. On Linux,
`runc_warm_pinned_executor_cold_starts_make_no_registry_requests` puts a
counting proxy in front of the test mirror, warms the image, makes the proxy
answer `429` to everything and cold-starts four shared-runc executors at
once. Every task runs, and the proxy sees no connection at all.

The failed run also left executor network namespaces behind. A test that
panics drops its nodes without retiring their executors, and the next runc
test in the VM failed with `RTNETLINK answers: File exists`. Rust runs `Drop`
while a panic unwinds, so the test now holds a guard that kills the fixture's
runc containers and deletes their namespaces, host veths and cgroups. On a
pass it also asserts that retirement had already removed every namespace.

Retirement can't wait forever either. A process stuck in an uninterruptible
kernel wait, say on a hung NFS mount, ignores `SIGKILL` until the kernel lets
go. `RETIREMENT_DEADLINE` gives up after ten seconds: the caller gets its
timeout back, while the slot and its resource reservation stay quarantined. The
eviction loop keeps retrying and frees both once the cgroup finally empties.

Our first version of that deadline was a loop that checked the clock between
attempts. #654's author pointed out in review that this bounds nothing if one
attempt never comes back. Each attempt awaits the runtime's `state` and `kill`,
and runc's lifecycle lock can make either wait indefinitely. So the deadline
now wraps the whole operation, every attempt and the final file removal
included:

```rust
let retired = tokio::time::timeout(budget, async {
    while !self.retirement_step(context).await {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    self.remove_files(context).await
})
.await
.unwrap_or(false);
```

In Rust, a timeout cancels a future by dropping it, at whichever `.await` it
happens to be paused. Nothing inside gets a chance to clean up. Go has no
equivalent: a goroutine only stops if it checks its `context`. Python's
`asyncio.wait_for` is closer, but it at least raises `CancelledError` inside
the task. So everything under the timeout has to be *cancel-safe*: dropping it
halfway must leave nothing inconsistent. Three pieces weren't.

The first was the runtime calls themselves. If an abandoned `kill` were simply
started again on the next attempt, a runtime that hangs would collect one stuck
call per retry. The `state`-then-`kill` probe now runs as its own spawned task,
and the context keeps its `JoinHandle`. Awaiting a `&mut JoinHandle` doesn't
consume it, so a cancelled attempt leaves the handle in place. The next attempt
waits on that same probe instead of starting another.

Filesystem cleanup needs the same ownership. Tokio's `fs` functions hand work
to a blocking thread; dropping the future that awaits a removal doesn't stop
that thread. Our first fix kept the caller's wait bounded, but a retry could
start another removal while the old one was still outstanding. Executor paths
come from the slot number. Once reused, the same path names the next executor,
so a delayed removal could delete its files. The context now also retains one
cleanup `JoinHandle`, awaited by mutable reference. A timeout leaves that handle,
the slot and its reservation together. Only completion permits reuse. The
regression test holds cleanup at a gate across repeated timeouts, retires another
executor alongside it, then opens the gate and checks that capacity comes back.
It doesn't need a hung disk to exercise that ownership rule.

The third was releasing the executor's namespace binding. That takes a lock
and then decrements a counter, and cutting it off in between would leak the
binding. It now runs in its own task, once retirement is proven.

The eviction loop had the same flaw one level up: it retired executors one
after another, so a single stuck one held up all the rest. Each executor now
gets one second per eviction tick, and if it hasn't retired by then, it goes
back into quarantine and the loop moves on. The tests use a fake runtime whose
`kill` never returns. With the old loop, both tests hang until their guard
fires.

Reading the mixed-runtime route journal exposed a different race. The writer
publishes a complete record by renaming it over the previous one. A reader that
already opened the old inode then sees a link count of zero. That is a normal
replacement, while two links still mean an unsafe hard-linked record. Checking
for zero links and *then* inspecting metadata again for privacy leaves a gap:
the rename can happen between the two inspections. We now decide whether to
retry and whether to accept the record from one metadata snapshot. An
`Exclusive` reader, which requires a single link, reopens at most eight times
and checks ownership and permissions on every accepted record. All readers
still refuse symlinks. A deterministic test renames the journal at the validation
boundary; the unsafe-replacement tests keep the security checks honest.

A local upgrade qualification exposed another distinction: `Regular` and
`OwnerOnly` readers do not require a live link. Reopening on every rename could
exhaust their budget even though the already-open record was complete and met
its privacy policy. Those readers now validate and read that snapshot directly.
The complete old record is a valid concurrent observation, just as it would be
if the rename happened after validation. Tests replace the path at every
inspection and require one bounded snapshot read; a separate test refuses an
unsafe original snapshot even when its replacement has valid permissions.

Environment filtering also exposed a test dependency. The OCI crash fixture's
runc wrapper read `OCI_CRASH_ROOT` from Bun's environment, which belongs to the
admission injector, not runtime commands. The rootless gate correctly lost it.
The wrapper now finds its fixture beside its own executable. Bun keeps the
private variable for the injector, and descendants keep their filtered
environment. Fixing the test's dependency preserves the boundary we're testing.
Another cancellation fixture put a fake `ip` on `PATH` inside the owner
wrapper, after recording the command's environment. That override no longer
reaches the command. The test now starts an isolated caller with the fake tool
already on its `PATH`, so the recorded environment includes it without changing
the test runner's environment.
The reviewed OCI test registry pins the source file's hash as well as each
test's identity. Changing the fixture also requires refreshing that pin after
review and runtime validation; otherwise CI correctly refuses the old approval.

**What the real Linux tests found.** Most of the bugs in this path were
invisible to mocks:

- A command allocated 128 MiB under a 32 MiB `memory.max` and still succeeded,
  because the VM had swap. `memory.max` limits resident memory, not memory plus
  swap. Memory-limited image jobs now also set `memory.swap.max = 0`, and the
  test demands a real OOM kill in `memory.events`.
- Eight 300 ms commands with one-second timeouts shared one slot. Three
  succeeded, because the timer started while they were still queueing for the
  slot. The timeout now starts once a command is admitted.
- A warm container's 10 millicores and 8 MiB of helper overhead stay reserved
  while it's idle. Ignoring that let a node advertise three slots where two
  fitted, while ignoring idle compatible helpers made a busy node advertise
  none. Offers now count both. Idle containers retire after a second, and
  sooner if someone is queued for resources.
- A queued command's encrypted environment was decrypted *before* it waited
  for a slot. When the namespace's key was retired during the wait, the
  plaintext still ran. Encrypted values are now resolved against live keys
  again after the wait, and must still match the container's compatibility
  key. The pool receives this as a closure, a small function that borrows the
  runner and template and returns a future. Its `Fn` bound means it can be
  called repeatedly without consuming what it borrows. No plaintext ever
  reaches the replicated template or the worker's ledger.
- A Bun crash beside a running application left the replacement refusing to
  start: `kernel source entries have no original ownership`. Delegated jobs
  publish their namespace into the same kernel map as applications, but
  startup only consulted the application journal. Startup now also validates
  the delegated journal (names, boot identity, cgroup inodes). Recognising an
  entry still isn't permission to clear it: that waits until the old runtime
  owners have positively retired.

### When cleanup killed the next command

The real Linux regression ran two commands through one warm container. The
first succeeded. The second died with `SIGKILL` before it did any work.

Our first cleanup wrote `1` to the task cgroup's `cgroup.kill` file, which
kills everything in the group in one go, then waited for the group to empty and
reused it. An empty cgroup looked safe. The kernel remembered something we
couldn't see. We saw this on Ubuntu's 6.8 kernel with runc 1.4; that's what we
tested, not the full list of affected versions.

To follow it, you need two pieces of Linux. The first is how the helper starts
a command. The classic way is `fork()`, then write the child's PID into the
target cgroup's `cgroup.procs`. For a moment, the child runs outside its
limits. `clone3` with `CLONE_INTO_CGROUP` closes that gap: you pass an open
descriptor for the destination cgroup directory, and the child is born there.
It needs no capability, only write access to that cgroup's `cgroup.procs`.
That's cgroup v2 *delegation*: Bun creates the task cgroup and `chown`s its
`cgroup.procs` to the helper's uid, so the helper can place children there and
nowhere else.

The second piece is how `cgroup.kill` catches a child that's being forked
while the kill sweeps through. Each cgroup has an internal counter, `kill_seq`,
which goes up on every kill. A fork compares the counter before and after; if
it moved, the new child is killed too. On affected kernels,
`CLONE_INTO_CGROUP` read the *parent's* counter (the helper's cgroup) before
the fork and the *destination's* counter after it. Our kill bumped only the
destination's. Every later child into that cgroup saw a mismatch and was
killed at birth, even with no kill anywhere near it. Emptying the group didn't
reset the counter.

There's an [upstream fix](https://kernel.googlesource.com/pub/scm/linux/kernel/git/tip/tip/+/8e359920216689b3b79e0fe8961a77fe312a511f)
that reads the destination's counter both times. We can't assume every node
has it, or a distribution backport, and a version string can't tell us. So
ordinary cleanup no longer touches `cgroup.kill`:

```c
static pid_t launch(int directory) {
    struct clone_args arguments = {.flags = CLONE_INTO_CGROUP, .exit_signal = SIGCHLD,
                                   .cgroup = (uint64_t)directory};
    return (pid_t)syscall(SYS_clone3, &arguments, sizeof(arguments));
}

static int cleanup(int fd, uint64_t sequence) {
    unsigned char receipt[9];
    if (all(fd, receipt, sizeof(receipt), 0) || receipt[0] != 'C' ||
        decode64(receipt + 1) != sequence) return -1;
#ifdef RB_EXECUTOR_HOST
    if (retire_owned_children()) return -1;
#else
    if (kill(-1, SIGKILL) && errno != ESRCH) return -1;
#endif
    int status;
    while (waitpid(-1, &status, 0) > 0 || errno == EINTR) errno = 0;
    if (errno != ECHILD) return -1;
    return event(fd, 4, sequence);
}
```

(We've trimmed a test-fixture branch that uses plain `fork()` off Linux.)
`launch` calls `clone3` through `syscall`, because older C libraries have no
wrapper for it. (It doesn't any more: for #1030 the child borrows the helper's
memory, which needs a few lines of assembly. See "Borrowing the helper's
memory" below.) `cleanup` first checks that Bun's request carries the sequence
of the command that just ran. In a container, `kill(-1, SIGKILL)` signals every
process in the helper's PID namespace except PID 1 itself, which covers a
background child that changed its process group or its uid. The `waitpid` loop
reaps them all until the kernel says `ECHILD`, no children left. Only then does
the helper send event 4, the cleanup receipt, and Bun checks the cgroup is
empty.

`cgroup.kill` still has a job: retiring a whole executor after a timeout,
cancellation or uncertain cleanup. Then the killed task cgroup must never run
another command. Our first version intended that but didn't enforce it. It
ignored a failed `rmdir`, and the next executor's `create_dir_all` quietly
adopted the surviving directory, poisoned counter and all. Now retirement
doesn't count until the task cgroup is really gone, and setup creates it with
`create_dir`, which fails rather than adopting an existing one. A root-gated
test plants a killed cgroup at the next executor's path and checks the command
runs in a fresh directory. A mocked launch would never have found any of this.

### Two numbers read at the wrong moment

The 0.3.0 review found two values taken from the right place at the wrong
time. The shared-runc and host executor pools sized themselves from the
node's slots the first time a shared task arrived, and they counted the
*free* slots ([#2043](https://github.com/reliaburger/reliaburger/issues/2043)).
The pool lives in a `OnceLock`, a cell the standard library fills once and
then only reads, so a first task that arrived while fresh runc attempts held
nearly all 256 slots built a pool of one executor, and it stayed that size
until Bun restarted. `OwnedRunner` now keeps `slot_total`, the number of
slots it was configured with, and `executor_pool_size` sizes the pool from
that (still at most 32 executors). Its test takes seven of eight slots before
asking.

The other was a timestamp. A deployment operation's
`cancellation_requested_at` was filled with its *submission* time, because
`DeploymentRecord` kept a `cancelled: bool` and nothing else, even though
the `DeployCancel` write carries the leader's clock
([#2047](https://github.com/reliaburger/reliaburger/issues/2047)). The flag is
now `cancelled_at: Option<u64>`, and `cancelled()` is a method that asks
whether it's set. A bool and a time side by side could disagree; one
`Option` can't. A second cancel keeps the first time: `get_or_insert` only
writes when the `Option` is `None`. The record is council state, so this
changes the durable format, which 0.3.0's compatibility bump already covers.

### Room for runc to start

The helper's cgroup had an 8 MiB `memory.max`, and for months that was
plenty. The helper is a small static binary that waits on a socket. Then the
0.3.0 rehearsal's soaks all failed at the same step: a `run_before` hook on the
`shared-runc` runtime never ran, so the deploy it guarded was cancelled (#1957).
Bun's log said `helper connection timed out`, and the guest's kernel log said
why: `runc:[2:INIT]` was OOM-killed in the helper's cgroup.

`runc init` is the process runc starts inside the new container's namespaces
and cgroup to set it up, before it `exec`s the container's own program. Its
memory is charged to the container's cgroup, not to Bun. 0.3.0 moved the
quickstart guest from Ubuntu 24.04 to 26.04. Ubuntu 26.04's runc 1.4.0
keeps a copy of its own 10.9 MB binary in that memory. (runc copies itself
so that a container can't overwrite the host's runc through
`/proc/self/exe`.) On a soak node, a bundle shaped like the helper peaked at
13,266,944 bytes before the helper ran. With an 8, 10 or 12 MiB limit,
runc refused with `container init was OOM-killed`. The runc 1.5.2 on our test
VM needs about 4 MiB, which is why 0.2.8 and CI never saw it.

This is the same trap as #1955, where an 8 MiB `memory.high` throttled an
app's `runc init` (see Chapter 1). A container's limit covers the
runtime's setup as well as the workload. So a shared-runc helper now gets
`CONTAINER_HELPER_MEMORY_BYTES`, the helper's own 8 MiB plus 16 MiB for
runc init, and the executor's reservation counts all of it. A
reservation that left the 16 MiB out would let a node promise memory it
doesn't have. A host executor's helper is a process Bun starts itself, with no
runc involved, so it keeps the 8 MiB and the host job slots that buys.
`ExecutorProfile` carries the value as `helper_memory`, and both places that
set the limit read it from there: the OCI spec runc writes into the cgroup,
and `prepare_cgroups`, which writes the cgroup before runc does. The helper's
`memory.high` is now `max`, so nothing throttles runc init below the limit.
The 16 MiB is `RUNC_INIT_MEMORY_BYTES` in `src/grill/oci.rs`, the same
constant that sets the smallest memory limit an app may ask for (Chapter 1),
so one measurement of runc init feeds both rules.

The task cgroup next to the helper had the #1955 mistake too. It wrote the
job's memory request to `memory.high`, after Chapter 1 had stopped doing that
for every container. runc init never runs there (commands are cloned straight
into it), so nothing stalled at start, but a command that grew past its
request was throttled long before its limit. A request is a reservation, so
the task cgroup's `memory.high` is now `max` as well, and its limit is its
only ceiling. `ExecutorProfile::task_cgroup_files` lists every file and value
the task cgroup gets, so a unit test can check them on any machine, where
`prepare_cgroups` itself needs root and a cgroup filesystem.

With the fix in place, the soak's job campaign failed next, for the same
reason. Its memory-limit fixture runs an `awk` that grows until the limit
kills it, and expects exit 137. A fresh `runc` job's limit covers runc init
as well, and the fixture asked for 8 MiB, so the container never started and
the job failed as a launch, not a kill. That was the harness's mistake, not
Bun's: a user who gives a job less memory than its runtime needs to start
should see it fail. The fixture now asks for 32 MiB, which runc can start in
and `awk` still outgrows.

The bigger helper cost room elsewhere. At target load the soak runs eight
shared-runc executors a node, and each now reserves 56 MiB, not 40. That's
128 MiB more a node, on guests with 1,438 MiB to give. The next rehearsal's
jobs tier powered off two nodes, and when they came back the executors had
taken nearly every free MiB on all three. `redis` asks for 32 MiB and
couldn't be placed anywhere for ten minutes. An app's admission refuses
straight away, while a job waits its turn and gets every MiB that's freed, so
batch work wins a full node. The soak now runs five shared-runc executors a
node, under 0.2.8's reservation, and a test fails if a reservation change
eats that room again. Giving apps first claim on freed memory is a product
change of its own ([#1967](https://github.com/reliaburger/reliaburger/issues/1967)).

### Native host executors

Shared containers fixed the container setup. Host jobs still paid for their
own: each attempt launched a new durable owner, published its ownership record
and polled for the outcome. On rootful Linux, host `exec` and `script` jobs now
borrow the same bounded pool, with a host build of the same helper
(`-DRB_EXECUTOR_HOST`). The compatibility key drops the image and keeps the
namespace, environment and resource profile, so different allowlisted binaries
can share a slot.

The resource story is the same. Each command is born into its limited task
cgroup with `CLONE_INTO_CGROUP`, so CPU, memory, swap and PID limits apply
before user code runs. The helper lives in its own charged cgroup and doesn't
eat the command's allowance. A durable owner holds the helper for the life of
the slot, and the existing group-commit task ledger records each command's
outcome, so there's no new owner record per command. Other platforms keep the
original one-owner-per-attempt backend and refuse explicit CPU or memory
limits, since they can't enforce them.

What's different is that this is *trusted* host execution with resource
controls, not a sandbox. Commands run as Bun's user, with the host filesystem.
That made us look hard at what the helper itself is allowed to do, and the
answer was "too much" in three places:

- **Capabilities.** The container helper keeps `CAP_SYS_ADMIN` and
  `CAP_SETPCAP` to give each command private mounts. Inside a user namespace
  those are harmless. Our first host helper kept them too, and on the host
  they're real: `CAP_SYS_ADMIN` alone lets you mount filesystems. The host
  helper now keeps only `CAP_SETUID`, `CAP_SETGID` (to switch to Bun's user)
  and `CAP_KILL` (to clean up). The gated test reads `CapEff` and `CapPrm` from
  `/proc/<pid>/status` and expects exactly those three bits.
- **Environment.** The helper `exec`s with exactly the environment it's sent.
  Our first version sent only the job's own variables, so `/usr/bin/env`
  printed nothing on Linux, while the same job on macOS inherited everything
  Bun had, cloud credentials included. Every host backend now calls one
  function, `host_environment`, which keeps a short allowlist of Bun's
  variables (`PATH`, `HOME`, the locale and a few more) and lays the job's
  `env` over it. The in-process backend calls `Command::env_clear()` first,
  because Rust's `std::process::Command`, like `subprocess` in Python,
  otherwise inherits the parent's whole environment. Clearing has a cost if
  you miss a caller, and we did: the owner's exec gate now cleared its
  environment too, but `relish exec` built its owner record with an empty map,
  so an exec'd `/usr/bin/env` printed nothing. #654's author caught it in
  review. Exec now copies the workload's own recorded environment, the
  in-memory backend's exec applies the same function, and tests run a command
  found only on the workload's custom `PATH`.
  Recovery exposed a second mistake: validating that saved environment by
  rebuilding it from the recovering Bun's defaults. A restart with a different
  `PATH` rejected a valid owner before it could retire. Inherited values are a
  snapshot of the preparing Bun. Recovery now checks every explicit workload
  override against that snapshot and rejects unrequested variables outside the
  allowlist; it does not compare inherited values with the new caller. Tests
  preserve a historical `PATH` and missing `HOME`, while rejecting changed or
  missing workload values and an injected private variable.
- **The socket.** The helper's socket used to live in `/tmp` under a
  predictable name. Authentication stopped impersonation, but not another user
  creating that name first, which made Bun refuse the slot forever: a cheap
  denial of service. Sockets now live in `/run/reliaburger/host-executors`
  (mode 0711), where only root can create names. The test plants a file at
  the old `/tmp` name, owned by `nobody`, and checks the next command starts.

Cleanup is harder without a PID namespace. `kill(-1, SIGKILL)` on the host
would signal every process Bun's user owns. So the host helper makes itself a
*subreaper* with `prctl(PR_SET_CHILD_SUBREAPER)`: orphaned descendants are
re-parented to it rather than to init, even after a `setsid`. Its
`retire_owned_children` reads its own children from
`/proc/self/task/<pid>/children`, opens a *pidfd* (a file descriptor that
refers to one specific process) for each and signals through it, then reaps
and repeats until none are left. A pidfd can't be fooled by PID reuse, and
because the helper is single-threaded and hasn't reaped the child yet, the PID
it read is still that child. Then the same cleanup receipt and empty-cgroup
check apply. Losing Bun's connection makes the helper retire its children
before it exits.

One more host bug was about output. The helper relays stdout and stderr with
`poll`, at most sixteen 4 KiB reads per stream per pass, so a flooding command
can't starve the exit check. After the command exited, our first version made
just one more pass. A pipe holds 64 KiB by default, so that looked like plenty,
but a command can grow its pipe to a megabyte with `fcntl(F_SETPIPE_SZ)`. One
that wrote 500,000 bytes and exited lost most of them, and still reported
success. Now the helper reads each stream to end-of-file after exit. If a
background descendant still holds the pipe open, it stops once that's been
quiet for 10 ms or after 16 MiB, and appends a visible
`[reliaburger: output written after exit truncated]` line. The test makes the
race deterministic: it sends `SIGSTOP` to the helper while the command fills
its pipe and exits.

That fix had a bug of its own, and only a benchmark found it. Each loop pass
reads the pipes and then checks whether the command has exited. For a quiet
command both pipes are already at end-of-file in the pass that sees the exit,
but the "both streams closed" check ran only after the next `poll`. With the
command gone, that `poll` waits its full 10 ms. Ten milliseconds sounds
harmless, but a `busybox true` takes well under one, so every command now cost
about 11 ms. Host jobs fell from the roughly 4,000 a second we'd measured
before to 1,233 a second, the same in every round. The check now runs before
polling. A gated test times 200 quiet commands on one warm executor: 2.35
seconds with the bug, 0.17 seconds without. It used to hold the whole run to
two seconds, which a busy host could break with no bug at all, since every
command it slows counts against the total ([#2801](https://github.com/reliaburger/reliaburger/issues/2801)).
Now it times each command and counts those under 10 ms. The bug was a `poll`
timeout, and a `poll` with nothing to read never returns before its timeout,
so with the bug not one command can beat 10 ms. Without it most take about a
millisecond, and a loaded host slows some of them, never all. The test asks
for 20 of the 200.

The third bug showed up once on a CI runner (#715). The gated test runs
`yes & sleep 0.2; exit 0` and expects the truncation line after 16 MiB. One
run returned 22 MB with no line at the end. Nothing in Bun caps output, and
every error path in the helper fails the command, which hadn't happened. That
left the quiet period. On a busy runner `yes` can go unscheduled for more than
10 ms, and to the helper that looks just like a descendant that's finished
talking. So it stopped reading, sent no line and closed the pipe. Whatever
`yes` wrote next was lost, and nothing said so. A longer quiet period wouldn't
fix this, because a long enough stall beats any timeout. What we can promise
is that output never vanishes silently. So the rule is now simpler: if the
helper stops reading while any stream is still open, it appends the line,
whether it stopped at the cap or on silence. The protocol test makes the stall
deterministic. It sends `SIGSTOP` to a looping writer just as the command
exits and resumes it 300 ms later. Before the fix, standard error came back
empty. There's a cost. A command that leaves a silent daemon holding its
stdout now gets the line too, even if the daemon never writes again. The
helper can't tell those two cases apart, so it warns in both.

The same test failed again in December, with 52 bytes of output and an
empty tail ([#3029](https://github.com/reliaburger/reliaburger/issues/3029)).
The 52 bytes were exactly the line: on a loaded VM, `yes` hadn't written
anything in the 0.2 s before the command exited, so the helper stopped after
10 ms of silence and said so, as promised. The test was what broke.
`CapturedOutput` keeps the first 2,048 bytes in `head` and starts filling
`tail` only once `head` is full, so an output as short as the line lives
entirely in `head`. The test looked for it in `tail`. It now checks the end of
`head` and `tail` taken together, and a second case starts a writer that
sleeps for 2 s before it writes anything, which made the old check fail on
every run. Bun was never wrong here: it stores `head` and `tail` together, so
the line was in the task's output all along.

None of this keeps a *model* loaded. Each command is still a new process that
loads whatever it loads. Keeping a model resident between requests is a
separate piece of work, #641.

### Feeding fast workers

With commands this cheap, the bottleneck moved. Workers finished their durable
completions fast, but public jobs crawled. The cause was the leader's grant
loop. Recall that a node holds a couple of granted chunks at a time and asks
for more as it finishes. Each one-second control tick, the leader accepted the
node's receipts, and only on the *next* tick did it deliver the grants that
replaced them. A fast worker emptied its chunks and spent most of each
two-second cycle waiting.

The fix is *grant lookahead*: give fast nodes enough queued work to cover the
gap. How much is enough? That depends on how long commands take, so the leader
learns it from the final-attempt duration histogram the nodes already report.
Bucket `i` counts commands that took up to `2^i` ms. Using the upper bound of
each bucket gives a conservative estimate of throughput: slots × two seconds ÷
average duration. Learned depth was capped at sixteen chunks; 0.2.3 raised
the cap to 32 and 0.2.4 put it back, for reasons we'll come to.

That's the idea. The edges took four more fixes:

- **A slow start mustn't stick.** The last bucket has no upper bound, and our
  first version fell back to the small window if it held a single sample. One
  cold image pull switched lookahead off for the rest of the array, and since
  the counts only grew, it was never forgotten. The planner now uses a second,
  *decaying* histogram, and falls back only when more than one in sixteen
  recent samples overflowed.
- **The tail must be shared, by capacity.** `plan_grants` tops up the
  emptiest node first. Near the end of an array, the first fast node could
  take sixteen of the last twenty chunks while another sat idle. Our first
  cap split what was left evenly, and #654's author showed in review that this
  is wrong too. With 27 slots on one node and 8 on the other, the last twenty
  chunks went 10/10, so the bigger node finished early and the smaller one
  owned half the tail. The cap is now each node's share of every outstanding
  chunk, queued or already held, in proportion to its slots: 15/5 in that
  example. Counting held chunks means a node still working through a big
  grant doesn't get more on top. Rounding each share up would hand out more
  chunks than exist, and rounding down would strand some. So the whole parts
  go out first, and the leftover chunks go to the largest fractions (the
  *largest remainder* method that some countries use to share out
  parliamentary seats). The baseline window still applies, so even a node
  with a thousandth of the capacity gets two chunks.
- **Lookahead needs automatic replay.** If a node dies, every chunk it held
  has an unknown outcome. Arrays that replay automatically don't mind. Arrays
  that need an operator to acknowledge and replay would turn the whole
  lookahead into manual work. Those keep the baseline window, and the leader passes the
  run's policy to `plan_grants` as a plain `bool`.
- **The durations must be honest.** The executor used to time the whole
  `runner.run` call, which for a pool includes waiting for a slot and, on a
  cold start, an image pull. A 5 ms command queued behind 256 callers reported
  50 to 200 ms. `Attempt` now carries `ran: Option<Duration>`, filled from the
  helper's start receipt to its exit receipt. `None` says "this runner can't
  tell", which is not the same thing as zero and doesn't look like a very fast
  command. Fresh containers keep the old clock: starting the container is part
  of their cost.

The decay is the part with a distributed-systems twist:

```rust
while self.recent_duration_counts.iter().sum::<u64>() > RECENT_DURATION_SAMPLES {
    for recent in &mut self.recent_duration_counts {
        *recent /= 2;
    }
}
```

Once the recent histogram holds more than 4,096 samples, every bucket is
halved. That's exponential decay, the same thing an exponentially weighted
average does with a factor like 0.9. Why not use a float? Because this state
lives in Raft. Every replica applies the same receipts and must end up with
byte-identical state, and integer division gives the same answer on every CPU
and compiler. Floating-point rounding mostly would, but "mostly" isn't a word
you want near a replicated state machine. `&mut self.recent_duration_counts`
iterates over mutable references to the array's elements, and `*recent`
dereferences each to update it in place. The planner's arithmetic then runs in
`u128`, so multiplying sixteen `u64` counts by durations can't overflow. This
is pure planning from committed state. The decaying histogram is the one new
durable field, so it rode on this release's existing state-format bump.

Lookahead only works if nodes advertise honest capacity, since queued grants
still wait for the node's concurrency and CPU/memory admission. Our first
version counted every caller inside `runner.run` as running, including callers
still waiting for a pool slot. A node whose budget fitted two executors
advertised 32 slots.

The first fix swung too far the other way. It counted commands between the
helper's start and exit receipts. A `busybox true` lives for about a
millisecond, so a node running 27 executors flat out would sample only the few
commands caught mid-flight, and advertise far less than it was doing. (We first
blamed this for a benchmark plateau; the drain bug above was the real cause, but
the under-count is real too.) The right count sits between the two. Each
pool slot records which run's caller holds it, from the moment resources are
charged to it until release, setup and cleanup included. A caller waiting for
a slot or for admission doesn't count, and a millisecond command does. One regression fills a two-executor budget with 64
two-second commands and checks the node advertises two. Another stops the
helper with `SIGSTOP` so a submitted command holds its slot without starting,
and checks the slot counts as busy while no command counts as started.

The started-command count still has a job: it feeds `relish batch watch`,
which shows verified commands beside other attempts. A backend without start
receipts, including fresh containers, reports it as unknown rather than
guessing from a launcher PID.

The price of lookahead is ownership. More granted work may need reconciliation
or replay after a worker is lost. That window is bounded, and stale attempts
keep their existing fences.

### Sixteen chunks in lockstep

Lookahead gave the node more to hold. It didn't make the node any busier,
and the [0.2.3 host-job profile](../qualification/2026-10-20-host-job-profile/README.md)
(#1029) showed why. Polling `relish batch-status` every 150 ms on a node
running BusyBox tasks at the default cap of 27 gave a sawtooth:

```
   t(s)   held  accepted  started   active
   2.37  16000     34000    44106       24
   3.49  16000     50000    50000        0    <- all 16 chunks done together
   5.39  16000     50000    60157       19    <- 1.9 s with nothing running
```

Inside a burst the node ran about 10,000 tasks a second. Averaged over the
three-second cycle it ran 5,100, and a third of the VM's CPU sat idle. The
node held sixteen chunks, finished all sixteen at the same moment, sent sixteen
receipts in one sync, and then waited for the leader's next grant with nothing
to run.

Why would sixteen chunks finish together? Each held chunk had its own dispatch
loop, and each loop asked the pool's semaphore for a permit, one task at a
time. Tokio's semaphore is fair: waiters get permits in the order they asked.
So the sixteen loops queued behind one another, took one permit each, went to
the back of the queue, and took the next. That's round-robin. Every chunk
advanced by one task per round, so none got ahead, and the first one finished
only when nearly every task of every chunk had started. A fair semaphore did
exactly what it promised, and that was the problem.

The leader wasn't the bottleneck. `plan_sync` already applies a node's
receipts and plans the replacement grants in the same entry, so a node that
reports one finished chunk gets the next one a tick later. It just never had
an early receipt to report.

So for #1030 a chunk now waits its turn before it takes any slots. The pool
hands out a `DispatchTurn` when the node accepts the grant, and a chunk starts
asking for permits only once every chunk ahead of it has a permit for each of
its tasks. The tail of one chunk still overlaps the head of the next, since a
chunk lets the next one go as soon as its last task *starts*, not when it
ends. But the first chunk now finishes first, its receipt goes out on the
next sync, and the leader tops the node up while the other fifteen still run.

The turn is a chain of one-shot channels:

```rust
pub fn take_turn(&self) -> DispatchTurn {
    let (next, closed) = tokio::sync::oneshot::channel();
    let previous = match self.last_turn.lock() {
        Ok(mut last) => last.replace(closed),
        Err(poisoned) => poisoned.into_inner().replace(closed),
    };
    DispatchTurn { previous, next }
}
```

A `tokio::sync::oneshot` channel carries at most one value, and its receiver
also wakes when the sender is *dropped*, with an error saying so. We never
send anything. Each turn keeps the sender of its own channel and the receiver
of the turn before it, and the pool keeps the newest receiver for whoever comes
next. A chunk waits on `previous`, dispatches, and drops `next`, and that drop
is the signal. Drop runs on every path out of the function, including an early
return and a panic, so there's no "release" call to forget. It's the same RAII
trick as the semaphore's owned permits.

`last_turn` is a `std::sync::Mutex`, not tokio's. Our rule is tokio locks for
shared state in async code, because a std lock held across an `.await` blocks a
whole runtime thread. Here the lock covers one `Option::replace` in a plain
function and is never held across an await, so the cheaper std lock is fine.
`lock()` returns a `Result` because a std mutex is *poisoned* if a thread
panics while holding it. Go's `sync.Mutex` has no such idea. The value here is
just a receiver, so `into_inner()` takes it anyway rather than panic.

The turn is taken in `reconcile`, when the grant arrives, not inside the
spawned task. Tokio may poll freshly spawned tasks in any order on a
multi-threaded runtime, so taking it there would make the order whatever the
scheduler felt like. Taking it before `tokio::spawn` makes it the grant order,
lowest chunk first within one sync.

Cancellation needed one more step. A chunk the leader takes back while it's
still queued should end at once, with every task counted as not run. But if it
simply dropped `next`, the chunk behind it would stop waiting for the chunks
ahead and run alongside them. So a cancelled turn hands its `previous` and
`next` to a small spawned task that waits for the one and then drops the other.
The order holds, and the cancelled chunk doesn't wait.

Nothing else moved. Retries still ask the same semaphore for a permit, so a
retried task competes with the next chunk's first tasks rather than jumping
the queue. Each task still holds an owned permit, the node's admission
semaphore and its resource lease. Records still stream to the ledger, and the
receipt still goes out only once every record of the chunk is durable.

Three tests pin it down. `chunks_sharing_slots_finish_in_the_order_they_arrived`
runs four eight-task chunks through two slots and checks the first one
finishes after at most twelve of the 32 attempts have started. Before the
change, it finished after 24. `held_chunks_run_one_after_another_and_the_first_is_reported_first`
does the same through a node's `sync`: eight held chunks and a cap of two.
Chunk 0's receipt has to come first, and every task of chunk 0 has to finish
before any task past chunk 1 does. Run in lockstep, the chunks finish
interleaved, `0, 1, 2, …, 7, 0, 1, …`, to the end.
`a_chunk_cancelled_while_queued_ends_at_once_and_keeps_the_order_behind_it`
cancels a queued chunk and checks the one behind it still waits.

The node test's first version counted the attempts started when the first
receipt arrived, and required fewer than 40. It failed both of CI's Linux
coverage runs, at 49 and 80. The order was right. The count was timing the
disk. A receipt goes out only once its records are durable, which means the
ledger's group commit and an fsync, and with 5 ms fake tasks the whole array
takes about 200 ms. On a runner whose disk was busy with coverage profiles,
the fsync outlasted the array. Slowing the fake tasks only moved the line:
at 50 ms each, six local writers doing full fsyncs still failed it one run in
thirty. So the test now records the order in which tasks finish, which no
disk can change, and checks the receipt only for which chunk comes first.

The profile predicted the node would then run at its burst rate all the
time, about 10,000 host jobs a second on that rig. It didn't, quite, and
[What four changes bought](#what-four-changes-bought) below says why.

### Borrowing the helper's memory

The same profile split each task's own process into parts: 32 µs in `clone3`,
47 µs in page faults, 49 µs in `execve` and 35 µs tearing the process down,
out of about 313 µs per task in all. The page faults stood out. A raw
`posix_spawn` loop paid 27 µs of faults for the same BusyBox `true`. Where did
the other 20 µs come from? From how the helper made its child.

If you've written C on Unix, you know `fork()`. The kernel copies the
parent's page tables and marks every writable page read-only in both
processes. The first write to a page, by either side, faults, and the kernel
copies the page then. That's *copy-on-write*. It's cheap for a small parent
and a child that will `exec` at once, but it isn't free. Our child wrote to
its stack and a few globals before `exec`, and the helper, once running
again, wrote to every page it touched: its stack, the frame buffer, the C
library's data. Each of those writes was a fault. Our clone3 had
`CLONE_INTO_CGROUP` and no other flag, which made it a `fork` with a
destination cgroup.

`vfork()` is the old answer. The child shares the parent's memory, nothing
is copied or write-protected, and the parent is suspended until the child
calls `exec` or `_exit`. In `clone` terms that's two flags:

- `CLONE_VM`: share the address space. The child's writes land in the
  parent's memory.
- `CLONE_VFORK`: don't return in the parent until the child has exec'd or
  exited.

`posix_spawn` is the portable wrapper around the same idea. glibc builds it
on `CLONE_VM | CLONE_VFORK`, which is why the raw loop was faster. We can't
use it, though. Between `clone3` and `exec` the helper's child drops its
supplementary groups, switches to the job's uid and gid and sets a
parent-death signal; in a container it also gets private mounts, drops every
capability and locks its securebits. `posix_spawn` can't do any of that, and
glibc's spawn takes no cgroup on the Ubuntu 22.04 we build releases on.

So the helper now asks `clone3` for `CLONE_VM | CLONE_VFORK | CLONE_INTO_CGROUP`.
The price is discipline. Until it execs, the child is running inside the
helper's memory while the helper is frozen mid-call, so it must behave like a
signal handler: only *async-signal-safe* calls (the short list POSIX says you
may call from a handler, mostly plain system calls), no `malloc`, no locks
and no writes to the helper's variables. Our child broke that in four places.

- **`perror`** goes through stdio, which locks the `stderr` stream and may
  allocate its buffer. A new `report` function writes the same
  `executor command: No such file or directory` line with one `writev`. Its
  text comes from glibc's `strerrordesc_np`, which reads a constant table,
  rather than `strerror`, which may consult the locale.
- **`environ = env`** wrote a global. Now the helper points `environ` at the
  task's environment just before `clone3` and puts it back as soon as
  `clone3` returns, by which time the child has exec'd. Why not pass the
  environment to `execvpe` instead? Because both `execvp` and `execvpe` look
  the command up on the `PATH` in `environ`, not in the array you hand them,
  and a task's own `PATH` has to decide.
- **`setuid`, `setgid` and `setgroups`** in glibc aren't the plain system
  calls. POSIX says credentials belong to the process, Linux keeps them per
  thread, and glibc bridges the gap by taking a lock and signalling every
  other thread to change too. The child makes the raw system calls instead,
  as glibc's own `posix_spawn` does. It has one thread, so the effect is the
  same.
- **The stack.** With `CLONE_VM` the child can't share the parent's stack the
  way `vfork()` does without the C library's help, so it gets its own:
  256 KiB mapped once at start-up, with a guard page below it. That's far
  more than the setup and `execvp`'s path buffer need.

The stack is also why there's assembly in a C file. `syscall(SYS_clone3, …)`
returns twice, and in the child it returns on the new, empty stack, where
there's no return address to go back to. glibc's own `__clone3` solves that
with a few instructions that call a function on the new stack, but it's
private to glibc. So the helper has its own, `rb_clone3`, for x86-64 and
aarch64, the only architectures we release. In the parent it returns the
child's pid. In the child it calls `task_child` on the new stack and exits
with its result, which never happens, since `task_child` ends in `exec` or
`_exit`.

Everything else the child does is a system call on its own kernel state.
`clone3` without `CLONE_FILES`, `CLONE_SIGHAND` or `CLONE_THREAD` gave it its
own descriptor table, signal handlers, credentials, limits and namespaces, so
closing descriptors, dropping capabilities, `unshare` and `mount` don't touch
the helper. One thing is shared that we can't avoid: `errno`, which lives in
thread-local memory, and every failed call sets it. The helper never reads
`errno` after a successful spawn, so that's harmless. The child also resets
the helper's `SIGCHLD` handler first, so that handler can't run in the child
and write to a pipe the child is about to close.

How do you test that a fault went away without timing anything? Count it.
The kernel counts minor page faults per process in the tenth field of
`/proc/<pid>/stat`. The protocol test runs 64 `/bin/true` commands through a
warm helper and reads the helper's count before and after. With the old
clone the host helper took 576 faults, nine per spawn. With the new one it
takes none, and the test allows fewer than 16. A gated test does the same with
Bun's real host helper. Other protocol tests pin down what had to stay the
same: a command gets exactly the environment Bun sent, a bare command name is
found on the task's own `PATH`, and a command that can't run reports its
`errno` on stderr with exit 127 while the next one still runs.

The profile expected this to save most of the 47 µs of faults and some of
the 32 µs clone, about 15% of a task once the node is CPU-bound. The bench run
after all four changes measured 24 µs of faults and 13 µs of `clone3` per
task, on a faster host than the profile's. The node isn't CPU-bound yet,
though, so the saving doesn't show in the rate.

### A core spent watching the log

The same profile found the second cost somewhere nobody would look for a
batch-job problem: the GitOps loop. It woke on every change to Raft's
metrics, which means every commit and every heartbeat reply, and each time it
cloned the whole `DesiredState` before checking whether GitOps was even
configured. Each held chunk's receipt is a commit, and `DesiredState` holds
every task array's record, so the busier the node, the bigger and more
frequent the copy. That was 41% of Bun's CPU in a host-job window, and 64%
with no tasks running at all.

Experiment E2 simply dropped that wake. In a 62-second window of raw
dispatch, Bun's CPU went from 61 s to 0.7 s, and the raw rate from
18,026.5/s to 22,074.3/s. On top of the deeper grant from experiment E1, host
jobs went from 6,766.7/s to 7,066.7/s, with a steady rate of 8,465/s. It may
also explain why host windows that follow container scenarios run slower:
those scenarios leave a bigger `DesiredState` behind to clone.

Dropping the wake wasn't the fix, though, because a new leader must start
syncing without waiting for its poll. So for #1030 the loop now wakes only
when the term or the leader changes, and reads just the GitOps configuration
until it knows a sync will run. Chapter 7 shows how. In the bench run below,
Bun used 0.5 s of CPU in a 62-second raw window, down from 60.5 s.

### Sixty-four microseconds of bookkeeping

With the GitOps wake gone, the profile could see Bun's own share of a host
task: about 64 µs of CPU, against roughly 270 µs for the helper and the
BusyBox process it starts. The helper's socket protocol (15.1 µs) is a
separate change. Here's most of the rest:

| Where | µs per task |
|---|---:|
| The rest of `ReusablePool::run`: the slot lock, two or three times; a 100 ms policy timer per attempt; the Smoker listing; logs | 14.8 |
| Chunk streaming and attempt bookkeeping, including a copy of the invocation | 11.9 |
| `wait_empty_task`'s read of `cgroup.events` | 8.8 |
| The namespace policy check before every command | 7.6 |
| The OCI spec and host environment, rebuilt for every task | 4.9 |

None of these is big. Together they're a seventh of a host task's CPU, and
on a VM that is CPU-bound for host jobs, CPU is throughput. So for #1030 we
took out the ones we could remove without weakening anything, one commit
each.

**One lock less per command.** A warm command locked the pool's slots to check
an executor out, again to mark its command started (so metrics count it as
active), and a third time to hand the slot back. The first and last are the
point of a lock: two callers must never take the same executor. The middle
one only flipped a flag. Now each slot has an `AtomicBool` beside the locked
`Vec<Slot>`:

```rust
started: Box<[AtomicBool]>,
```

`Box<[T]>` is a fixed-size array on the heap. It's a `Vec` that can't grow,
which says exactly what we mean: one flag per slot, for the pool's lifetime.
Checkout clears the flag under the lock and records which run took the slot,
and the command's own task sets it when the helper says it started, with no
lock at all:

```rust
fn command_started(&self, index: usize) {
    self.started[index].store(true, Ordering::Release);
}
```

That `Ordering` argument is the part C and Go hide from you. Go's
`sync/atomic` is always sequentially consistent, the strongest and dearest
ordering, and C's `<stdatomic.h>` defaults to the same. Rust makes you pick.
`Relaxed` only promises the flag itself is read and written whole. `Release` on
the store and `Acquire` on the load add a promise about everything *else*: a
reader that sees `true` also sees every write the storing task made before it.
We need that here. The metrics reader must never count more active commands
than callers (V02 candidate 5 caught it doing so once), and a caller counts
itself before it checks a slot out. With `Release` and `Acquire`, a reader that
sees a command as started sees its caller's count too. With `Relaxed`, it
might not.

`a_warm_command_takes_the_slot_lock_only_to_check_out_and_hand_back` counts
the locks. A test-only counter sits behind `lock_slots`, the one way a task's
path takes the lock, and the test runs three commands through a warm executor.
Its helper is fake: a task on the other end of a `UnixStream::pair()` that
speaks the protocol, answers every command with "started" and "exited 0", and
confirms the cleanup. So the whole warm path runs without root, cgroups or a
real process. Each command takes two locks. Put the old lock back and it fails
with three.

**No timer per command.** A running command re-checks its namespace's eBPF
policy every 100 ms, so a command whose enforcement is lost mid-run gets
stopped. Each attempt made its own `tokio::time::sleep` for that, even in
builds without eBPF and pools without a policy, where the loop checked
nothing. Most host tasks finish long before 100 ms, so almost every one of
those timers was registered with the runtime and torn down without firing.

Now a pool without a policy supervises nothing, and a pool with one runs a
single ticker task that bumps a counter in a `tokio::sync::watch` channel every
100 ms. A watch channel keeps only the latest value, and any number of
receivers can wait for it to change. Each running command clones a receiver,
calls `mark_unchanged()` so a tick from before it started doesn't count, and
re-checks on every change:

```rust
loop {
    if ticks.changed().await.is_err() {
        return std::io::Error::other("namespace supervision stopped");
    }
    if let Err(error) = check().await {
        return error;
    }
}
```

`changed()` fails only once the sender is gone, and the ticker owns the
sender. If the ticker ever stops, every command it supervises ends rather
than run on unwatched. The ticker is its own task, not the eviction loop that
already wakes every 100 ms, because a stuck retirement can hold that loop for
seconds. The tests drive the future by hand on a paused clock: an hour passes
with no check, then each tick brings exactly one. A version that sleeps on
its own fails them.

**Build the process, not the container.** Each warm command called
`generate_job_oci_spec`, built the mounts, namespaces and cgroup resources of a
whole container, and kept only the process. A host command then read Bun's
entire environment with `std::env::vars_os()` and filtered it down to the
allowlist (`PATH`, `HOME`, `LANG` and so on). Now `oci::job_process` builds the
process alone, and `generate_job_oci_spec` calls it too, so the fresh and the
reused paths can't drift apart. A host executor reads Bun's allowlisted
variables once, when it starts, and each command overlays its own:

```rust
let inherited = match &context.host_environment {
    Some(inherited) => inherited.clone(),
    None => crate::grill::process::inherited_host_environment(),
};
process.env = crate::grill::process::host_environment_over(inherited, &process.env)
```

`host_environment_over` takes the map *by value* and gives it back with the
command's variables inserted. Taking ownership tells the caller "I'll change
this, so hand me a copy you don't need", and the caller's `.clone()` is that
copy. That's the whole build-once-and-patch idiom: the shared part stays
untouched in the context, and every command patches a fresh copy of it. The
risk with any cache like this is one command's variables leaking into the
next. `each_warm_command_gets_exactly_its_own_arguments_and_environment` runs
three different commands through one warm executor and checks each received
exactly what a fresh command for that task alone would get. Save a command's
environment back into the context and it fails on the second.

**Share the template.** Every attempt built a `TaskInvocation` with its own
copy of the job's template: an `Option<Box<JobSpec>>`, cloned deeply,
environment map and all, for every attempt of every task. `Box<T>` is sole
ownership of a heap value, like `unique_ptr` in C++, so cloning one clones
what it points to. The template never changes within a chunk, so it's now an
`Option<Arc<JobSpec>>`, in the chunk and in each invocation. `Arc<T>` is
shared ownership with an atomic reference count. Cloning one bumps the count
and copies a pointer, and the value is freed when the last owner drops it.
Go gets this from its garbage collector and Python from its own reference
counting. Rust makes you say which you want, and then won't let anyone mutate
a value through an `Arc` others share. That's why the switch was safe:
nothing could have been changing the template in place, or it wouldn't have
compiled. `every_attempt_of_a_chunk_shares_one_template` checks with
`Arc::ptr_eq` that all sixteen attempts of an eight-task chunk, retries
included, point at the chunk's own template.

**What we left alone.** The profile suggested moving the per-command policy
check onto the 100 ms monitor, "gated on the same generation the monitor
checks". The trouble is there's no generation. The check reads the live eBPF
map and asks whether the hook is still attached, because enforcement can be
lost by things outside Bun's code paths: a program detached, a map entry
removed. A cached "checked a moment ago" would let a command start in the
window after the loss and before the next tick, and nothing Bun does marks
that window. Until enforcement changes publish a generation a command can
compare against, the check stays where it is, before every command.
`wait_empty_task`'s read of `cgroup.events` stays too. It's how a command
proves its task group is empty before the executor is reused (#715), and
there's no cheaper way to ask the kernel that question.

The profile estimated 25 to 35 µs from trims like these, 5 to 10% of host-job
throughput. After all four changes, Bun's per-task path measured 36 µs against
the profile's 64, on a faster host, so we can't say how much of that is the
trims alone.

### What four changes bought

#1030's target was 8,000 host jobs a second on one 4-vCPU node, as a
five-round median. With all four changes in, the
[26 October record](../qualification/2026-10-26-host-job-throughput/README.md)
measured **7,500 a second**, up from 5,100 on the build the profile measured,
with no terminal failures and cleanup verified every time. The release script's
host windows doubled, from 3,767 to 7,500. Shared containers share the
dispatch path, and the core the GitOps loop used to burn, and they went from
2,583 to 6,483. Against the published 0.2.0 reports, through
`relish bench --compare`, host jobs gained 58% and shared containers 133%.

So, close, and not there. What's in the way now? Not the CPU. The VM sat 60%
idle. Here's the probe again, polling `relish batch-status` every 150 ms:

```
   t(s)   held  accepted  started   active
   1.76  16000     65000    65000        0    <- 15 chunks run and accepted
   2.73  16000     66000    66002        0    <- 1 chunk
   3.85  16000     81000    81000        0    <- 15 chunks
```

The node runs 15,000 tasks in about 0.8 s, close to 19,000 a second, and then
has nothing to do. A `perf` timeline in 0.1-second buckets shows the same
thing: 0.8 s at 98% busy, a short blip for the sixteenth chunk, then a second
of idle.

The profile expected in-order dispatch to keep the node busy, because the
first chunk's receipt would go out while the other fifteen still ran. That
only holds if sixteen chunks take longer than a tick. With the GitOps loop's
core freed and a cheaper spawn, they take 0.8 s. Every chunk finishes before the
next sync, so the receipts still travel together, and the node still waits
out the round trip.

How long is the round trip? That comes from the shape of the leader's loop.
`spawn_leader_loop` ticks on a tokio interval:

```rust
let mut interval = tokio::time::interval(state.task_arrays.sync_interval);
interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
```

`interval` fires every `sync_interval`, one second. If a tick runs late,
`Skip` drops the ticks it missed rather than firing them back to back, which
is what you want from a heartbeat. Each tick reads the committed state, sends
each node its grants, collects the answers and commits one entry with the
results and the next grants. Those next grants go out with the *next* tick's
request. So a grant committed at tick *k* runs after tick *k*+1, is reported at
*k*+2, and its replacement runs after *k*+3. Each of the 16 chunks a node may
hold turns over once every two seconds, however fast its tasks are:

> 16 chunks × 1,000 tasks ÷ 2 s = 8,000 tasks a second

The steady rate between 15 and 58 seconds was 7,921. That's the ceiling, not
noise under it.

We built that ceiling ourselves, and nobody could see it until the other
fixes landed. That's the usual way with bottlenecks: you don't remove one,
you promote the next.

There are two ways through, and either doubles the ceiling. The profile's
change 3 lets the node hold more: 32 chunks turn over twice as many tasks per
two ticks, at the price of more unknown outcomes when a node is lost. Or the
leader can send the grants it has just committed straight away, so a chunk
turns over in one tick and the node holds no more than now. That one changes
when syncs happen, and every node checks and writes its control fence on each
new version, so it needs care. Change 5, a single round trip per task between
Bun and the helper, makes bursts cheaper, but bursts aren't the limit while
the CPU waits. Past either doubling change, the next ceiling is CPU: about
222 µs of VM time per task, or 18,000 a second on this rig.

For 0.2.3 we took the first way, and it's one line:

```rust
pub const MAX_LEARNED_GRANT_DEPTH: u64 = 32;
```

That's 32 chunks × 1,000 tasks ÷ 2 s, or 16,000 a second, close enough to the
CPU's 18,000 that the node should spend most of each cycle working. It isn't
free. A lost node now strands up to twice as much work, which the leader hands
to other nodes and runs again, and a cancel or drain has twice as many held
chunks to write off. Arrays that need an operator to replay unknown outcomes
never get the lookahead, so they don't pay that price. And the extra depth
only matters for very short tasks: a node running 100 ms commands learns a
depth far below sixteen, so it never reaches either cap.

That's why it's a stopgap. The wait between ticks is still there; we've just
made room for more work during it. Sending grants in the tick that commits
them ([#1360](https://github.com/reliaburger/reliaburger/issues/1360)) removes
the wait, helps every array rather than only the fastest, and lets the cap go
back to sixteen. It changes the ordering of control versions that every node
fences on, though, and that is code we'd rather not rush into a patch release.
It's planned for 0.2.4.

One more lesson came from the bench rig rather than the code. The first
release-script run of the baseline fell apart in round 3: Bun stopped
answering mid-window, and the rounds after it ran at a third to a half of the
rate. The VM's journal told the story. Ubuntu's `unattended-upgrades` had
started in round 2, upgraded glibc and systemd, re-executed systemd and
restarted `rb-bun`. It installed a new kernel too, which every later boot ran.
A disposable VM is still a whole operating system with its own plans. The
record discards that run, turns the timers off and repeats every session the
upgrade could have touched.

### Grants in the tick that commits them

For 0.2.4 we took the second way (#1360), and the stopgap went: the cap is
one line again, back at sixteen, and the lookahead tests that pinned 32
chunks pin sixteen again.

The change itself is small. Once a tick's entry has committed, the leader reads
the committed state again and calls every node that entry gave a chunk it
didn't know about:

```rust
pub fn follow_ups(
    told: &HashMap<NodeId, HeldSet>,
    requests: Vec<(NodeId, Option<String>, NodeSyncRequest)>,
    calls: &SyncCalls,
) -> Vec<(NodeId, Option<String>, NodeSyncRequest)> {
    let nothing = HeldSet::new();
    requests
        .into_iter()
        .filter(|(node, _, request)| {
            let before = told.get(node).unwrap_or(&nothing);
            !calls.is_waiting_on(node) && !held_chunks(request).is_subset(before)
        })
        .collect()
}
```

`HeldSet` is a `BTreeSet<(u64, ChunkId, u64)>`: array, chunk and grant attempt,
built from the request the tick sent at its start (`told`). Rust lets you name
a type like that with `type`, which is an alias, not a new type; the compiler
treats `HeldSet` and the `BTreeSet` as the same thing. A node gets a follow-up
only if the committed request lists something the tick's own request didn't,
which `is_subset` answers. A chunk the node just finished and lost isn't news,
so a node whose work only shrank isn't called. A chunk granted again at a
higher attempt is news, because the attempt is part of the tuple.
`unwrap_or(&nothing)` covers a node that joined after the tick read its
targets: it was told nothing, so any chunk it holds counts.

Nobody waits for the follow-up's answer. The call goes into `SyncCalls` like
any other, and the next tick folds the answer in. The next tick starts by
taking every answer that's already there:

```rust
pub fn gather_ready(&mut self) -> Vec<SyncAnswer> {
    let mut answers = Vec::new();
    while let Some(Some(answer)) = self.pending.next().now_or_never() {
        self.waiting_on.remove(&answer.node);
        answers.push(answer);
    }
    answers
}
```

`now_or_never` polls a future once and gives back `Some(output)` if it was
ready and `None` if it wasn't, without waiting. Go has no direct equivalent;
the nearest is a `select` with a `default` case. Here the future is
`FuturesUnordered::next()`, which itself yields `Option<SyncAnswer>`, `None`
once the set is empty, hence the two layers of `Some`. Taking these first
matters. If the tick sent its requests before collecting, a node whose
follow-up had answered would still look busy, the tick would skip it, and
its report of the chunks it just finished would wait another tick. That's the
two-tick cycle again, by a different road.

So a node with fresh grants is now called twice a tick: once by the tick, to
hear what it finished, and once after the commit, to hand it the
replacements. One tick can therefore hold two answers from one node.
`latest_per_node` keeps the later one, which is safe because a node repeats
every finished chunk on every sync until the leader stops listing it. The
later answer says everything the earlier one did, and more.

Where can that go wrong? The control fence. Each node keeps the newest
control version (recovery epoch, Raft term, applied index) it has acted on,
and refuses anything older. The follow-up reads its version *after* the
commit, so its index is never below the one the tick's own request carried,
and the next tick reads later still. Three paths needed a closer look, and
each has a test:

- **A call that's still running.** The node refuses a second call while its
  first one is busy with the disk (`SyncBusy`, from the stuck-disk work
  earlier). `follow_ups` never calls a node the leader is still waiting on,
  and `only_nodes_given_chunks_they_were_not_told_of_are_called_again`
  checks that alongside the other cases: new chunk, same chunks, fewer
  chunks, a new attempt, a node that joined late.
- **An answer that lands after the next tick has started.** The follow-up
  stays in `SyncCalls`, the node isn't called again until it answers, and a
  later tick collects it. `a_tick_takes_answers_already_in_and_leaves_calls_still_out_for_later`
  drives that on tokio's paused clock. On the node,
  `a_follow_up_and_the_next_ticks_request_pass_the_fence_but_a_late_older_call_does_not`
  plays the versions in the order the leader sends them, then an old one
  late: the first three pass, and the late one is refused.
- **A leader change mid-tick.** The leader checks it still leads before it
  sends any follow-up. A deposed leader can still lose that race, so
  `a_deposed_leaders_follow_up_is_refused_once_the_new_leader_has_called`
  plays both orders. If the new leader's call (term 2) reached the node
  first, the old leader's follow-up (term 1) is refused and its grant never
  runs. If the follow-up got there first, it's a committed grant like any
  other, and the new leader's call still passes.

The test that shows the actual gain is the simplest:
`a_grant_reaches_its_node_in_the_tick_that_commits_it` starts a standalone
node with a one-*hour* sync interval. The loop's first tick fires at once,
and the next one isn't due for an hour. Before this change the first tick
granted chunks and sent them nowhere, so the fake executor never ran a task.
Now the tasks run within milliseconds, and the node's fence holds the store's
revision *after* the tick's entry, which shows the follow-up carried the
committed version. Waiting an hour for a test to fail isn't a plan, so the
test waits twenty seconds and calls that never.

The review of 0.2.4 spotted a loose end in it (#1442): the test cancelled
its shutdown token and returned, without checking that the leader loop had
stopped. The loop doesn't watch that token. It stops when the agent's
command channel closes, and the test's stand-in agent drops its receiver on
cancel. So the test now waits for the loop to go, and it can tell because the
loop owns a clone of the `ApiState`, which holds an `Arc` of the task-array
service. `Arc::strong_count` counts the owners. When the count gets back to
one, the test's own, nothing else is running with the service.

What does it cost? Every new control version is a fence write and an fsync
on the node, and on macOS an fsync flushes the whole device (#809). A busy
node used to see one new version a tick; it now sees two. The leader sends at
most one follow-up per node per tick, and only to nodes the tick gave work.
An idle node costs what it did before. The gain should be the ceiling above,
doubled: sixteen chunks turning over every tick, not every two, so 16,000
host jobs a second on the same rig. "Should" because the bench numbers come
from the profiling step (#1358), not from this test.

### A profile in every release

Look at what found the GitOps loop's wasted core. Not a test, and not a soak:
both of those check that things work and don't leak, and a core spent cloning
state broke neither. A person with `perf` found it, by hand, once. So from 0.2.4
on, the profile is a release step ([`releasing.md`](../releasing.md#staging-a-candidate),
step 9, after the tag), and `scripts/release/qualify-profile.sh` runs it in one command.

The hard part isn't running `perf`. It's comparing the result with anything.
The 0.2.0 throughput record ran on an M2 Max and the profile on an M1 Max, so
a number stored with one release says nothing about the next. The script
doesn't store numbers, then. It measures the previous release too, in the same
fresh VM, in alternating rounds: previous then candidate, candidate then
previous, and again. Whatever the host does to one build it does to the other.
Each scenario's rate is also divided by the same version's raw-process rate,
so a slower rig doesn't read as a slower release.

Two builds of each version go into the VM. The rates come from the release
binaries, byte for byte the ones we ship. The stacks come from a profiling
build of the same commit, which `build.yml` now makes beside the candidate and
never ships. It's the release build with two settings changed:

```sh
RUSTFLAGS="-C force-frame-pointers=yes" \
CARGO_PROFILE_RELEASE_DEBUG=line-tables-only CARGO_PROFILE_RELEASE_STRIP=false \
    cargo build --locked --release --features ebpf --bin bun --bin relish
```

`perf record -g` finds a sample's callers by walking frame pointers, a chain
of saved stack addresses each function keeps in a register. An optimised
build normally uses that register for something else, so the chain breaks
after one frame. `-C force-frame-pointers=yes` tells `rustc` to keep it, for a
cost of a percent or two. `line-tables-only` keeps just enough debug
information to turn an address back into a function name, and not stripping
the binary keeps the symbol table that holds those names. `CARGO_PROFILE_RELEASE_*`
variables override `[profile.release]` in `Cargo.toml` for one build, so the
shipped profile stays as it is.

The comparison step, `compare_profile.py`, reports the ratio of medians with
a bootstrap interval: resample the rounds with replacement a couple of
thousand times, take the ratio each time, and keep the middle 95%. A scenario
more than 10% slower whose interval excludes "no change", Bun above 2% of a
core in an idle cluster, or a new category above 5% of Bun's CPU would fail. A
category moving more than 5 points, or a scenario more than 10% *faster*, needs
explaining. Faster needs a reason too: a speed-up nobody can explain is as
likely to be a broken measurement as a win. For now none of it gates a
release. The record says what each rule *would* flag, and whoever qualifies
the release writes why, until a few releases show how noisy the rig is.

The category map has a guard of its own. `profile_categories.py` names Bun's
costs by frame: the GitOps loop, the Raft core, the ledger, the pool path and
so on. Code moves, and a map that silently stops matching would make every
release look the same. So when more than 5% of Bun's samples match no rule,
the record says to extend the map. A hot path nobody has named is exactly
what the step is there to find. The 0.2.8 record found one: Mayo's `sysinfo`
walk of `/proc` runs on rayon's threads, where no `reliaburger::` frame
survives, so the map now files any `sysinfo::` frame under metrics. It
matches `sysinfo::` rather than rayon: `sysinfo` is the only crate that uses
rayon today, but the next one to bring it in won't be Mayo's.

"Every release" didn't survive contact with the calendar. Releases came two
to four days apart, the profile wants the quiet host for an hour or more, and
after 0.2.4 only 0.2.8 got one. Then 0.3.1's job demo ran 22 to 28% slower
than 0.2.8's (#2209), and there was no profile from 0.3.0, 0.3.1 or 0.3.2 to
say where the time went. When [0.3.3's](../qualification/2026-11-28-v0.3.3-profile/README.md)
came, it ran 0.3.3 and 0.2.8 side by side on one guest and found them equally
fast, which points at the quickstart guest's move to Ubuntu 26.04, not at
Reliaburger. A rule nobody keeps is worse than a smaller one,
because it reads as if the work were done. So the rule is now every minor
release, plus any patch release that touches the job path or follows a
throughput regression, and a test holds it: it finds the newest `X.Y.0` in
the release log and fails until `docs/qualification/` has a profile record
from that series (#2488). It stayed ignored until the 0.3 series had its
record, since that took the quiet host, not a code change; the record turned
it on.

### What the measurements do and don't show

Measuring this turned out to be as instructive as building it, mostly because
of the measurements that lied. The numbers live in two records: the
[earlier matched and one-hour runs](../qualification/2026-10-09-host-job-executors/README.md)
and the [current equal-minute scenarios and concurrency sweep](../qualification/2026-10-09-timed-job-scenarios/README.md).
Here's what we learned reading them.

**Compare like with like.** The first landing-page experiment made host jobs
look ten times slower than shared containers. It also reserved a whole CPU for
each host job and a tenth of one for each shared command, so on a four-CPU node
the two paths ran different numbers of commands at once. Every path now uses
the same CPU request, limit, memory and concurrency.

**Equal counts aren't equal work.** A million raw processes and a thousand
fresh containers take wildly different times, so the totals can't be lined up.
The demonstration now gives every path the same sixty seconds and credits only
outcomes the leader accepted before the cutoff. A minute's count times 1,440 is
a daily *projection*, and we label it as one.

**Receipts have a granularity.** The first equal-minute run reported zero
fresh-container successes despite real progress. Fresh containers couldn't
finish a thousand-job receipt chunk inside a minute, and an unfinished chunk
earns nothing. Fresh runs now use one-job chunks; fast paths keep a thousand.
That changes reporting, not resources. An empty accepted window now fails the
harness instead of quietly printing zero.

**Cold and warm are different questions.** Each concurrency point starts with
cold executors and a warm image, then measures a cold minute and a warm minute
in the same submission, subtracting the counters at the boundary so no job is
counted twice.

**The raw baseline isn't a floor.** Raw `fork` and `exec` in the VM have no
limits, durability or outcomes. Adding the same cgroup limits to the raw path
made it *slower* than our native executor, because the raw runner moves each
child into its cgroup from a large Rust parent, while the helper clones
straight into it from a tiny one. So you can't subtract one rate from another
and call the difference "scheduler overhead". Isolation and durability have
real work to do.

**A no-op measures overhead.** Every run used BusyBox `true`. That isolates
per-job cost, which is exactly what this work attacked, but it says nothing
about a command that does real work. Size a real workload with real commands
on your own hardware.

**More concurrency isn't always faster.** Twenty-seven slots came from
admission arithmetic: what fits in the VM's job budget. The sweep from 1 to 64
showed host jobs plateau from 8 and fall off past 32, while shared containers
liked 27 once warm. We keep 27 as a common comparison point because it makes
the comparison fair, not because it's the best setting for each runtime. The
host plateau also says the next limit is work supply through grants and
receipts, not process creation.

**A minute isn't an hour.** Each path then ran for an hour at admitted speed,
one after another, beside the same live application. No path had a terminal
failure and the application answered every probe. The hours also showed how
much a cold minute understates a warm pool: shared containers averaged more
than three times their first-minute rate over the hour. And the VM's CPU was
only a little over half busy for the public paths, against more than 90% for
raw processes, so the next limit is feeding work and accepting receipts, not
starting processes.

**An hour is not a day.** Storage is the unfinished part. Free disk in the VM
fell to about 200 MiB by the end of the host hour, and every bounded storage
scan was incomplete, so none of this proves storage stays bounded. A fixed pool
of 32 live slots doesn't bound history either: slot identities include the
namespace, so rotating through new namespaces leaves retired ownership and
routing journals behind. The fresh-container hour also recorded four retries
that later succeeded, and we couldn't say why: a bulk success record keeps the
final outcome and the attempt count, not the earlier failure's reason. At this
volume you want bounded summaries of failure causes, not millions of log lines
for successful jobs. A real daily run, faults and collection of that history
remain in #668.

**Benchmark your own fixes.** The review that hardened this code was checked
by rerunning the benchmarks on the fixed build, and the reruns found three
regressions in the fixes themselves. One was the 10 ms drain wait above. The
second was a single line. Bounding retirement had made the "is the task group
empty?" check async, and the read moved to `tokio::fs::read_to_string`. Tokio's
file functions hand each call to a pool of blocking threads, because ordinary
file I/O can stall a thread. That's the right default for a disk. But
`cgroup.events` lives in cgroupfs, which, like `/proc`, is answered from kernel
memory and never waits. The read happens once per command, and the thread hop
cost about 3% of host-job throughput. It's a plain synchronous read again,
with a comment saying why.

The third was memory. Bun's resident memory after five minutes of host jobs
moved by up to 170 MiB between builds, with changes that had nothing to do
with memory. Reverting them one at a time never brought it back to #654's
figure. The cause was glibc's allocator. To avoid lock contention, glibc gives
busy threads their own *arenas*, up to eight per core, and keeps freed memory
in each arena for reuse rather than returning it to the kernel. Tokio's worker
and blocking threads all count. So resident memory tracked how many threads
had ever been busy, not how much data Bun held. Go and Python manage their own
heaps, so you meet this mostly in C, and in Rust, which uses the system
allocator by default. Setting `MALLOC_ARENA_MAX=2` brought the same run down to
about 190 MiB. Bun now does it for itself, before the runtime starts any
threads:

```rust
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn limit_malloc_arenas() {
    if std::env::var_os("MALLOC_ARENA_MAX").is_some() {
        return;
    }
    // SAFETY: mallopt only tunes the allocator, and runs here before Bun
    // starts any other thread. A value glibc rejects is reported by the return
    // value, which we can ignore: the default arenas simply stay in place.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
    }
}
```

`#[cfg(...)]` compiles the function only on Linux with glibc. musl and macOS
have different allocators and no such knob. Calling a C function is `unsafe`
in Rust because the compiler can't check what C does. The `// SAFETY:` comment
records why this call is fine, and an operator's own `MALLOC_ARENA_MAX` still
wins. Bun now ends the same run at 165 MiB, against 587 MiB for #654, and
accepts at least as many jobs: its hot paths wait on I/O, not on the allocator.

**Keep the failures.** One rerun of the direct matrix forgot its private
hostname wrapper, collided with the live node and produced a thousand startup
failures. The record keeps it beside the successful rerun. Runs use the normal
three attempts and report accepted retries separately, because a retry that
succeeds hides its cause rather than fixing it.

**Put the experiment in the tool.** Reproducing a benchmark shouldn't mean
remembering a dozen paths from someone's temporary directory, so the four
scenarios are now part of Relish. `relish bench --scenario
jobs-shared-containers` runs with sensible defaults; there are scenarios for
fresh containers, host processes and the raw baseline too. The runner counts
through an `AcceptedCounts` value that refuses a counter going backwards or a
changed total, so polling twice can't turn one success into two. The active
submission is an `Option`: `None` means we may submit, `Some` means we must
keep watching the work we own. Ctrl-C triggers a `CancellationToken` that stops
submission and observation without skipping cleanup. The raw baseline keeps its
child waiters in a Tokio `JoinSet`, a set of spawned tasks you can await as
they finish, and drains exits after the deadline without crediting them.

Adding the benchmark's flags taught a Rust lesson of its own. Clap's derive
macro generates the parser from the command enum, and with every benchmark
option inline the generated code overflowed the test threads' default stack,
in tests for unrelated commands too. A Rust enum is as large as its largest
variant, and that size lands on the stack wherever the value is built. The
options moved into their own `#[derive(clap::Args)]` struct, held as
`Bench(Box<BenchOptions>)`. `Box<T>` puts the value on the heap and stores only
a pointer, so every variant shrank back to a few words. When you add a
specialised command, keep running the ordinary command tests: generated code
can change their stack use too.

Inside each pool, admission, cold setup, command execution and cleanup each
record into a fixed sixteen-bucket histogram of `AtomicU64` counters, so
concurrent slots record without taking a lock. A small guard records the
elapsed time in its `Drop` implementation, Rust's destructor, which runs on
every exit path, error returns included. Its lifetime spans exactly one phase,
so waiting for a slot can't leak into execution time.

### Counting per node

0.2.3's headline is two billion host jobs a day on three nodes. A three-node
total that's three times one node's sounds like proof that the scheduler
spreads the work. It isn't. One node could be doing most of it while the
others wait for grants, and the total would look the same until that node ran
out of room. So #1031 needs the window's successes broken down per node, and
a lopsided split counts as a failed measurement, not a result.

The data was already there. Each batch summary carries the leader's view of
every node: the slots it offered and the counters it reported at its last
sync. `relish bench` now reads those counters on every poll, through a
`NodeCounts` value keyed by array and node, and keeps the per-node deltas
alongside the accepted total, with the same cutoff. A counter that goes
backwards means the node restarted, so counting carries on from the new value
and the report flags it. These are what each node *said* it finished. The
headline total stays the leader's accepted count, and on a healthy run the two
agree.

Each node's fair share is its slots over everyone's. A node may go 20% over
its fair share, so a third of the work on three equal nodes may grow to 40%,
and anything more fails the command. The first version compared percentages
as floats and called exactly 40% unbalanced: 33.33… × 1.2 comes out a hair
under 40 in binary floating point. The check now cross-multiplies whole
numbers in `u128`, Rust's 128-bit unsigned integer, wide enough that the
product of three `u64`-sized counts can't overflow:

```rust
over_fair_share: u128::from(*successes) * u128::from(total_slots) * 100
    > u128::from(slots) * u128::from(total) * tolerance,
```

`u128::from` is a lossless conversion; Rust won't silently widen a `u64` in
arithmetic the way C promotes integers, so you say it each time.

Older reports have no breakdown, and `--compare` still has to read them. The
new field is an `Option<NodeBreakdown>` marked `#[serde(default)]`, which
tells serde to fill in `None` when the key is missing instead of refusing the
file. The human report then says `per node: not recorded`.

### What the candidate measured

We measured both claims on the staged release candidate itself, the signed
binaries `stage.yml` published, rather than on builds made for the purpose
([candidate record](../qualification/2026-10-27-v0.2.3-candidate-throughput/README.md)).
One node ran 14,916.7 host jobs a second, against 7,500 before the cap change
and 5,100 in 0.2.2. The node still waits two ticks for each chunk, but it now
holds 32 of them, and the steady rate sits at 99% of the new 16,000 ceiling.

Three nodes ran 29,350 a second, and two ran 27,400. Every window was
balanced, and no node took more than 34.8% of the work. Two nodes scale almost
perfectly; three don't, and the per-node breakdown is what let us say why
without guessing. The work was spread evenly. The leader committed one Raft
entry a second whatever the load, and when leadership happened to land on a
node running no jobs, leading two busy nodes cost it 0.02 cores. What ran out
was the Mac: three 4-vCPU VMs on twelve cores left nothing for the host, and
each VM got less than its four. A benchmark that runs every node on one
machine measures that machine too, so the record calls 29,350 a lower bound,
not the cluster's limit.

### A day in one script

The last step before publishing is the day itself: two billion host jobs in
one real 24-hour day on three nodes (#1032). The issue had one rule about the
harness: anyone should be able to repeat it, so nobody hand-drives it. It
became a third tier of the job soak, `qualify-jobs-sustained.sh --tier day`.

The day tier reuses almost everything the release soak already does. It
builds the same three-node cluster from the staged candidate, runs the same
data-bearing apps and checks the same invariants every 30 seconds: agent-loop
budgets, panics, restarts, leaks and the job controller's heartbeat. What it
drops is the fault schedule. A day run with killed agents and powered-off VMs
would measure how fast we recover, not how fast we run, so its whole length is
the quiet wait every tier ends with. It also adds one step. Quickstart makes
2 vCPU / 2 GiB VMs, sized for a laptop, but the scale-out numbers the day rests
on came from 4 vCPU / 6 GiB nodes. The tier stops each VM in turn, resizes it
with `limactl edit` and starts it again, the same way the power-off fault does,
waiting for the council to be whole before moving to the next. Doing it one
node at a time keeps two of three council members up, so Raft never loses its
quorum during setup. The leak checkers like that: in a final
they get a two-hour quiet tail to arm in, and here they get the whole day.

The first day run on 0.2.3's candidate taught us a second thing to match. It
ran at 15,100 jobs a second, a third short of the 23,149 that two billion a
day needs, while the scale-out record had measured 29,350 on the same Mac. The
VMs were busy, so the CPU was going somewhere. The record's host jobs ran
Ubuntu's statically linked BusyBox, and the soak runs the copy from the
container image it pulls. That copy costs twice as much CPU per process, and
when each job is a process that does nothing, the process is all you measure.
So the day tier now downloads the record's binary from Ubuntu's archive,
checks the package and the binary against pinned SHA-256s, and fails setup on
a mismatch rather than falling back. The lesson is an old one: a benchmark and
the run that is meant to confirm it have to agree on what a job is, not just
on how many machines run it.

The job controller gains a `day` load. Host work runs as the biggest arrays
the API accepts, 16,777,216 tasks each, about 120 a day, so the tail of each
array, where only some nodes still have chunks, is a small part of the day.
The controller adds up each node's successes the way `relish bench` does, and
notes the host-job total on every hour from the start. The record then shows
each node's share against its fair share, every hour's rate as a bar, and the
last hour against the first. The run fails if host jobs average less than the
target, if any node goes more than 20% over its fair share, or if the last
hour runs more than 10% slower than the first.

The default rate taught a small lesson. The issue says 23,148 a second, and
that's what 2,000,000,000 ÷ 86,400 rounds to. But a day at 23,148 a second is
1,999,987,200 tasks: 12,800 short. The default is 23,149, and a test checks
that a day at it reaches two billion and a day one below doesn't. The floor,
a billion a day, gets the same treatment: 11,575.

Before booking 24 hours of the bench host, we wanted tests to say the counters
and retention survive that scale, so the run confirms them rather than finding
them. Two tests drive a day's worth of work through the code that counts it.
One registers 120 maximum-size arrays in the task-array store, one every 12
minutes, runs every chunk on three nodes and checks that the successes add up
to exactly 120 × 2²⁴ while retention keeps only the last hour's finished runs
and the replicated state stays under 256 KiB. The other feeds the same day
into one node's job telemetry, 64 syncs per array, and checks the exported
counters come out exact. They do. Every counter that spans arrays is a `u64`,
and the exported value is an `f64`, which holds every whole number up to 2⁵³
exactly, so a day's two billion is nowhere near the edge. Per-array counters
are `u32`, but an array can't hold more than 2²⁴ tasks.

The test works out how many arrays a day needs with `u64::div_ceil`, integer
division that rounds up. In C you'd write `(a + b - 1) / b` and hope the
addition doesn't overflow; the standard library method can't.

### What the day measured

Day run 2 started at 17:30 on 27 October and counted 1,807,742,226 host jobs
by 17:30 the next day: 20,920 a second, three nodes within a point of their
fair shares, no errors and one retry
([record](../qualification/2026-10-28-v0.2.3-day-run.md)). That's 1.81
billion, not two. The benchmark had run 29,350 a second on the same candidate,
so why the gap? A benchmark runs for minutes. A day runs long enough for a
laptop to settle. The rate slid from 22,200 to 19,900 a second over the first
14 hours, then held between 19,900 and 20,700 to the end, and the last hour
was 6.9% slower than the first, inside the 10% the tier allows. The
maintainer had already accepted the measured number on a 2023 MacBook whose
twelve cores the three VMs fill. Two billion needs a host with more cores,
not a code change. Counted, not extrapolated, was the promise, and 1.81 is
what we counted.

The harness's verdict was still FAIL, and the record publishes it as written.
Bun's memory grew on every node for the whole day: about 200 MiB at the
one-hour mark, 316 to 345 MiB at the end. The leak checker fails a process
once it's 25% over its one-hour value, and it failed all three about seven
hours in. The growth slowed, from about 15 MiB an hour early on to about 3
late, and never reached the 384 MiB budget, but slowing isn't stopping. The
8-hour jobs final passed the same checker on the same binaries at a third of
the rate. So either something holds on to memory per task, and only a day at
full speed shows it, or the working set really is bigger at 20,000 a second
and the one-hour baseline is too early. Both fit the numbers. Telling them
apart takes a heap profile, which is
[#1417](https://github.com/reliaburger/reliaburger/issues/1417) for 0.2.4.
Node 1's disk also filled up near the end, mostly with job instance storage
the other two nodes didn't keep
([#1418](https://github.com/reliaburger/reliaburger/issues/1418)).

Neither of these was what the day run was built to find. That's the case for
running it anyway: give the leak checkers 23 hours instead of two, and they
see things a gate tier can't.

Seeing that RSS grows isn't the same as seeing what grows, and Bun can't
tell us itself: it allocates through glibc's malloc, which keeps no
statistics anyone can scrape. The kernel can, though. `/proc/PID/smaps`
lists every mapping in a process with its resident size, so each heavy
check now runs one `awk` pass over Bun's (`sustained/bun-memory.awk`) and
sorts the memory into kinds: the main heap (`[heap]`), glibc's thread
arenas, thread stacks, other anonymous memory (large allocations get a
mapping of their own) and file-backed pages. The arenas need a heuristic.
On 64-bit glibc each one lives in a 64 MiB reservation aligned to 64 MiB,
with the part in use read-write and the rest `---p`, so a read-write
mapping that starts on a 64 MiB boundary and runs into such a reserve is
an arena. A stack is the read-write mapping just above a small `---p`
guard page. Every sample goes into `memory.jsonl`, and the record shows
each node hour by hour, with one line naming the kind that grew most after
the first hour. A heap that keeps climbing points at live data or
fragmentation; arenas that fill and stop point at a cache warming up.

That still couldn't tell live data from fragmentation, and the 0.2.7 run
needed exactly that: node 2's heap was still climbing at hour 24. smaps
counts pages the process has touched; it can't say whether malloc has
handed them to the program or holds them free for later. Only malloc knows,
and glibc will say if you ask from inside the process. So the day tier now
attaches `gdb` to Bun at hours 6, 12, 18 and 24 and makes Bun call two
glibc functions: `malloc_stats()`, which prints each arena's *system* bytes
(taken from the kernel) and *in-use* bytes (held by the program), and
`malloc_trim(0)`, which gives free pages back. A C programmer will know the
trick; nothing in Rust is involved, because Rust's default global allocator
on Linux is the C library's `malloc`, so every `Vec` and `Box` Bun frees goes
back to glibc, which decides what to keep. The attach stops Bun for under a
quarter of a second (`sustained/malloc-point.sh`, `malloc_points.py`).

The answer, from the published 0.2.8's 24 hours (the
[14 November record](../qualification/2026-11-14-v0.2.8-memory-run.md)):
in-use bytes fell on every node, by about a third from hour 6 to hour 24,
while the free memory glibc kept rose, on node 2 from 28 to 95 MiB, and
each trim handed 30 to 56 MiB of it back late in the day. The growth was
the allocator's high-water mark, not a leak. A second experiment said what
raises it. The checks tail node 2's logs every 30 seconds, and a tail is a
DataFusion query over every Parquet file in the store, so node 2's slowly
filled store of 1,200 small files made each query a little bigger than the
last. The run added a source of the same kind on node 3 that nothing ever
reads. Its store filled file for file like node 2's, and node 3's memory
stayed flat; node 2's rose with its store and levelled when the store
stopped growing at hour 20. Getting there also took one trick: `relish
logs` fans out to every node, so even "node 2's" tail had queried node 3's
store, and the day tier now asks each node's own `/v1/logs/entries`.

"Not a leak" is a fine answer for us and a poor one for someone watching
`top` on a 2 GB appliance for a week. To them, a Bun that climbs by
200–330 MiB is leaking, whoever holds the bytes. The gdb trick already said
what fixes it, so from 0.3.3 Bun does it itself
([#1936](https://github.com/reliaburger/reliaburger/issues/1936)): every ten
minutes it calls `malloc_trim(0)`. There were cheaper-looking options. Bun
already caps glibc at two arenas, so fewer arenas has little left to give.
glibc's automatic trim threshold (`M_TRIM_THRESHOLD`) only ever returns the
free space at the very top of the main heap, and long-running Bun's free
space is scattered through the middle, between blocks still in use. A
different allocator, such as jemalloc with background threads, returns
memory on its own, but it adds a C dependency to every build, including the
Linux release binaries and the appliance image, to do what one glibc call already
does. `malloc_trim` walks every arena and hands each whole free page back
with `madvise(MADV_DONTNEED)`, wherever it sits.

The code is in `src/bun/malloc_trim.rs`. The FFI is one call:

```rust
pub fn trim_now() -> bool {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: malloc_trim takes no pointers and touches only malloc's
        // own state, under the same per-arena locks malloc and free take, so
        // it is safe to call from any thread at any time. The argument is
        // the padding to leave at the top of the heap; 0 keeps none.
        let released = unsafe { libc::malloc_trim(0) };
        released != 0
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        false
    }
}
```

`libc::malloc_trim` is a declaration of glibc's C function, written out by
the `libc` crate: an `extern "C"` signature, `fn malloc_trim(pad: size_t)
-> c_int`, with nothing behind it in Rust. The linker finds the symbol in
glibc, exactly as it would for a C program; Go's cgo does the same with a
`// #include` comment and generated stubs. Rust calls every such foreign
function `unsafe`, because the compiler can't see into C and can't promise
it upholds Rust's rules about pointers, aliasing and threads. `unsafe { ... }`
doesn't switch any checks off for the code around it. It marks the one place
where a human made that promise, and the `// SAFETY:` comment, which this
project requires on every such block, is where they say why. Here the
argument is easy to make: no pointers cross, and glibc takes its own locks.

The two `#[cfg]` blocks are the function body for each kind of build, and
the compiler sees only one of them. On macOS, `libc::malloc_trim`
doesn't exist at all, so naming it outside a `cfg` would fail to compile
there, not just do nothing. The block's last expression is its value, and
the function's, so each build returns a `bool` with no `return` keyword. The
loop that calls it checks the compile-time `cfg!` boolean `SUPPORTED` first
and returns at once where there is no glibc.

`malloc_trim` locks each arena while it walks it, and any thread that
allocates in the meantime waits. That's fine for a sliver of a second, but
not on one of Tokio's async worker threads, where it would stall every task
queued behind it. So the loop sends the call to the blocking pool:

```rust
pub async fn run_trim_loop<F>(interval: Duration, shutdown: CancellationToken, trim: F)
where
    F: Fn() -> bool + Clone + Send + 'static,
{
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // The first tick completes at once; skip it.
    ticker.tick().await;
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = ticker.tick() => {}
        }
        let trim = trim.clone();
        // Timed on the blocking thread, so a wait for a free one in a busy
        // pool doesn't count as a slow trim (#2323).
        let timed = move || {
            let started = Instant::now();
            trim();
            started.elapsed()
        };
        // A join error means the runtime is shutting down.
        let Ok(took) = tokio::task::spawn_blocking(timed).await else {
            return;
        };
        if let Some(warning) = slow_trim_warning(took) {
            eprintln!("{warning}");
        }
    }
}
```

The trim is a parameter so the tests can pass a fake. `F` is a generic type
with bounds in the `where` clause: anything callable with no arguments that
returns a `bool` (`Fn() -> bool`), that can be copied for each tick
(`Clone`), moved to another thread (`Send`), and holds no borrowed
references (`'static`), because the blocking pool may run it after this
function's stack frame has moved on. Production passes `trim_now`, a plain
function, which meets all four for free. A test passes a closure that
sends on a channel each time it's called. With `start_paused = true`, Tokio's
clock stands still and jumps straight to the next timer whenever every task
is waiting, so the test sees trims at exactly 600, 1,200 and 1,800 virtual
seconds without waiting ten minutes. Two more tests cancel the token, before
the first tick and halfway between two, and check that the loop returns at
the cancel and never trims again. A trim slower than 100 ms goes to stderr,
so a long pause on a big heap shows up in the journal. The clock starts and
stops inside the closure, on the blocking thread. The first version timed the
`spawn_blocking(...).await` from the async side, which also counts the wait
for a free blocking thread, so a busy pool, with image pulls or cgroup work
queued, would have reported a slow trim that never happened.

We measured it before trusting it, on a one-node Bun in a VM, with host
job arrays and a loop of `relish nodes`, `top`, `metrics` and `logs`
([the 24 November record](../qualification/2026-11-24-bun-malloc-trim.md)).
After a 15-minute burst of load, the old Bun went quiet at 114 MiB of
anonymous memory and stayed there; the first trim took the new one from 104
to 77 MiB, and twelve minutes in it was at 92. Under steady load the two
builds were the same, 113 MiB on average over 40 minutes. That's the honest
limit of the fix: a trim returns what is free at that moment, and under
load the free pages are the next second's allocations, so they come straight
back. What it's for is the slow build-up of free memory that nobody reuses,
which #1417's day run saw over hours. A 40-minute run can't show that, so
the next day tier's malloc points will. Each trim took 2 to 41 ms.

The run before that one taught a lesson about the test bed rather than
Bun. Installing `gdb` meant an `apt-get update` in each guest, which gave
Ubuntu's daily unattended upgrade something to install, and at 06:00 it
upgraded systemd and friends and `needrestart` restarted Bun on all three
nodes, 16.7 hours into a 24-hour run. Every soak now disables those timers
and refuses to start until each guest shows them off. A soak's guests are
part of the experiment, and anything on them that runs on its own clock is
a fault you didn't schedule.

The ten-minute clock caused trouble of its own a few releases later
([#2946](https://github.com/reliaburger/reliaburger/issues/2946)). A soak
throttles one node's disk for up to three minutes (`node-slow-fsync`, which
[Finding Friends](02-finding-friends.md) has more on), and queues fill
behind the stuck writes and empty once the disk catches up. glibc keeps
the freed pages until the next trim, but the soak's `leak-rss` check looked
at the node again within a minute of the hold, so it measured where the
allocator's high-water mark happened to be. Whether that read as a leak
depended on where in its ten minutes the trim clock stood. The day tier's
gdb attach would have settled it, but the gate tiers deliberately never stop
Bun with a debugger. So Bun now takes the same malloc point itself when
asked: `SIGUSR2` makes it call `malloc_stats()` and `malloc_trim(0)` and log
one line saying how long the trim took. After every slow-disk hold the soak
sends that signal to the node it throttled, then reads the node's memory
(`malloc_point_after` in `qualify-sustained.sh`), so `leak-rss` judges what
Bun holds rather than what glibc kept. Anyone else can do the same with
`kill -USR2`.

```rust
#[cfg(unix)]
pub fn listen_for_points() -> Option<tokio::signal::unix::Signal> {
    use tokio::signal::unix::{SignalKind, signal};
    match signal(SignalKind::user_defined2()) {
        Ok(requests) => Some(requests),
        Err(error) => {
            crate::diag!("bun: failed to install the SIGUSR2 malloc point handler: {error}");
            None
        }
    }
}
```

In C you'd install the handler with `sigaction` and then be careful: a
signal handler may run between any two instructions of any thread, so it
may call only async-signal-safe functions, and `malloc_stats` and
`malloc_trim` are not among them. They take malloc's own locks, which the
interrupted thread might be holding. Tokio does the careful part for us.
`signal(SignalKind::user_defined2())` installs a tiny handler that only
records that the signal arrived and wakes the runtime, and hands back a
`Signal`, a stream whose `recv().await` completes once for each delivery
(several deliveries close together may arrive as one). `run_point_loop`
waits on that stream and runs each point later, as ordinary code, on the
blocking pool like the timer's trim, timing only the trim. `use` inside a
function body is allowed in Rust and keeps the Unix-only imports next to
the only code that needs them, and `#[cfg(unix)]` leaves the whole function
out of a build for any other platform.

The handler is installed everywhere, glibc or not, for a reason that's easy
to miss: `SIGUSR2`'s default action is to end the process. A Bun on macOS,
where there is nothing to trim, logs that there's no glibc to ask instead of
dying. That's also why installing the handler and running the loop are two
steps. `run_agent` calls `listen_for_points` on its first line that's about
being an agent, before it reads its config, and starts `run_point_loop`
much later, once the shutdown token it needs exists. The review of the first
version caught that it did both at the later spot, so a `SIGUSR2` sent in
the seconds while Bun opened its stores killed it. Now a signal in between
waits in the stream, and `a_signal_before_the_loop_starts_waits_for_it`
raises one before the loop exists and expects its point once it runs.

The same default is why the soak checks before it signals. An older Bun, say
one mid upgrade walk, has no handler, so the script reads the `SigCgt` line
of `/proc/PID/status`, the bitmask of signals the process catches, and sends
nothing unless bit 11 (signal 12, `SIGUSR2`) is set. The Rust tests raise a
real `SIGUSR2` in the test process, through `nix`'s safe `raise` wrapper.
That's only safe because the `Signal` stream exists before the first
`raise`; the other way round, the test runner would die. The script's own
tests run it with `systemctl`, `journalctl`, `kill` and `date` replaced by
shell functions and a fake `/proc`: a Bun that doesn't catch the signal
isn't sent it, and a Bun that never logs its line gives up with exit 124.
A point that fails is a harness error in the record, because `leak-rss`
then judged a node nobody trimmed.

Both 0.2.8 day runs still ended in FAIL, for a reason that had nothing to do
with memory: "missing coverage: hook". The job campaign never saw the
`shared-runc` and `process` deploy hooks finish. They had run, and they had
succeeded. The controller looks for its named fixtures in
`/v1/batch/summaries` every 30 seconds, but the task-array store keeps only
the 20 newest finished runs in a namespace. At the day tier's load, more
than 20 runs finish in `default` before the first scan, so the hooks were
pruned before anyone looked. The gate tiers got away with it because their
cycles redeploy, and every redeploy runs the hooks again; a day run deploys
once. The fix leans on the same record the jobs card uses for schedules: a
`run_before` definition stays for good and carries the outcomes of its last
10 runs, so the controller now reads `/v1/jobs/definitions` in the same scan
and counts a hook from either place. A failed outcome in that history fails
the campaign, just as a failed row does (#1935). That history survives a
re-apply, so on a cluster adopted with `--home` it can still hold the last
campaign's runs; only outcomes that started after this campaign did, give or
take five minutes of clock skew, count either way.

That fixed what the checker could see, not what the day tier did. A day
run still deployed once, in the campaign's first seconds, so its hooks ran
once, and a one-off `after` job, which has no definition to keep a history,
still had to be caught in a summary row before it was pruned. The 0.3.0
rehearsal's day run covered both. That says the race went our way that day.
It doesn't say it always will. So the day tier now applies the job fixtures
again every hour, with the workloads at the generations they already run.
No app changes, so nothing rolls, but an apply is the desired state: every
`run_before` hook and every plain job runs once more, with the controller
long since scanning every 30 seconds. That's 23 more chances a day instead
of one lucky one. `hook_apply` goes through `jobs_applied` like every other
apply, so none lands once the drain is asked for or within the minute before
it, and `test_no_hook_apply_once_the_drain_is_asked_for_or_due_within_a_minute`
runs the real function in bash, with `rel` stubbed out, to show it (#1935).

### Soak jobs while the apps keep running

A fast command completing a million times tells us little about what happens
when Bun dies halfway through owning it. The release soak already kills agents,
powers off nodes and loses quorum while data-bearing apps run. It now drives
all three job runtimes through the same faults, within the existing fast and
final tiers (90 minutes and eight hours then; an hour and eight hours now).

The [extension plan](../plans/archive/2026-10-10-plan-release-job-soak.md) describes a
bounded controller with two resource profiles per runtime. It persists each
submission intent before sending it, then reuses that exact request ID after
a lost reply or controller restart. Accepted counters must conserve indexes
and never regress. A small authenticated verifier on each VM independently
records the audited cohort's logical effects; repeated attempts are counted,
not claimed as exactly-once execution. Cron, publication-triggered singletons
and deploy gates use the same common job path. Fresh containers do not expose live
command activity through the summary API, so their fault-overlap proof joins an
independent boot/start-time receipt to the current private generation and a
populated cgroup. Counting queued callers as active would fabricate coverage.

The controller deliberately tests non-zero exits, deadlines with descendants,
memory limits and cancellation. Long jobs opt out of automatic replay. If a
fault leaves an unknown outcome, the test operator acknowledges only a known
replay-safe fixture, after observing its exact grant fingerprint twice.
That explicit decision is part of the evidence, not a production recovery
policy.

Reusable executors outlive their commands, so the app-only leak checker needed
to change. It now recognises an exact executor only when its private journal,
current boot, generation, pool slot and cgroup identity agree. A prefix is no
proof. Complete disk inventories and actual cgroup limits accompany the owner
proof; they do not substitute for the scheduler's commitment ledger. Missing
job evidence, stale heartbeats, orphaned owners or incomplete drain fail the
release verdict. Drain begins once the last cycle is over, with no new settle
allowance.

The first soak to get past setup with all of this switched on (0.2.0
candidate 3) failed every heavy check, and the cluster had nothing to do with
it. The harness stamps a snapshot's `meta.json` and only then asks the three
guests for their inventories, so a proof stamped four seconds later looked
like one from the future, and "stale" really meant "too fresh". Every
recovery waits for a clean check, so most faults then "didn't settle" either.
The snapshot now records when its collection ended, and a proof counts if it
was taken between 90 seconds before the snapshot started and that moment, plus
two seconds for two clocks rounding to whole seconds (#887).

The same run found a second trap. One task failing in ordinary work raised
the same error on every poll, so its run never left the controller. The final
drain ran out of time and the controller's heartbeat went stale for the rest of
the run, failing every check after it. Now the failure is reported once, with
the failed task's attempts, exit code and first line of output, and the run
stays in the campaign only until it drains (#888). That detail matters: a
run's results expire after an hour, and by the time anyone looked, the cause
of that one failure was gone (#889).

Candidate 4 failed 17 times, and three of the causes were the harness again.
The worst was a list. #909 taught Bun a sixth retry cause, `launch`, for an
image pull a registry rate-limits, and the controller still summed five. The
first launch retry made run 2 "not add up" on every poll, so it never drained,
and that one stuck error failed every settle for the next hour. The cause
names now live in one Python tuple that validation, the totals and the record
all read. A test reads the `RetryCauses` struct out of
`src/meat/task_array_state.rs` and fails when the two disagree, and a summary
naming a cause the harness has never heard of is refused by that name, not as
a sum that's mysteriously off (#942).

The other two were the checker asking for things it couldn't have. Light
checks run every 30 seconds and never ask the guests anything, yet the
checker demanded a kernel inventory from them outside fault windows. Now only
settle and heavy checks, which collect one, have to show it (#943). And the
veth count caught Bun mid-setup: `ip link add` creates the pair with the
container side still in the host namespace, under a temporary name
`vtc-<hash>`, and the next command moves it into the task's netns. An
inventory taken between the two saw one veth too many. The checker now
computes that name for every owner the job inventory proves live (the same
wrapping `h * 31 + byte` hash the runtime uses) and excuses it once. A peer
still there at the next inventory isn't mid-setup any more, so it counts
(#944). Replaying candidate 4's 408 snapshots through the fixed checker
removed the light-check inventory findings and the veth findings and changed
nothing else.

Candidate 5 failed because of a single poll. This time the product was wrong,
though no task ran twice. Thirty seconds after the leader was killed, node 3
reported one verified command and zero callers for a shared-runc run. Only a
caller can start a command, so the controller refused the summary. The error
stayed for the rest of the run and failed every settle after it. The node had
built its answer from samples taken at different moments. First it counted
the pool slots whose command had started, which takes the pool's slot lock.
Then it awaited three more samples that take the same lock. Only after those
did it read the run's `running` counter. The run's commands take a few
milliseconds, so one could finish in that gap. Its caller vacated the slot
and decremented the counter, and the next caller hadn't counted itself yet.
Each number was true when it was read, but not at the same moment.

The fix reads both at the same moment. `ReusablePool::command_activity`
counts the started commands and loads the callers counter in one hold of the
slot lock. The counter is a plain `AtomicU64` updated with
`Ordering::Relaxed`, which on its own promises nothing about the order of any
other memory access, so the lock has to supply the ordering. A caller
increments the counter before it takes the lock to check a slot out. It
decrements it only after it has taken the lock again to vacate that slot.
Suppose the sampler holds the lock and sees a slot's command running. That
caller's increment has already happened, because it came before the caller's
earlier hold of the lock. Its decrement can't have happened yet, because it
comes after the caller's next hold. This is the C++ memory model, which Rust's
atomics follow: releasing a mutex *synchronises with* the next acquire, and
that edge carries every write made before it, relaxed or not. A unit test
runs a caller through thousands of start-and-vacate cycles on one worker
thread while another thread samples. It fails if any sample counts more
commands than callers. Before the fix it failed (#950).

Candidate 6 failed 33 times, and 693 of its 695 settle checks carried the
same single finding. It was the harness again, and the timing was almost
comic. Shared-runc run 15 is the fixture that's meant to fail: one task,
exit 7, two attempts. It finished at about 11:25:29, the same second the
soak killed Bun on node 1 with `kill -9`, and node 1 held the run's one
result row. Four seconds later the controller asked the leader for that row.
The leader couldn't reach node 1, so it listed it under `unreachable`, which
is exactly what that field is for. The controller treated any unreachable
node as missing evidence and recorded a permanent "failure result
incomplete". By the next snapshot, nine seconds on, it had read the row and
accepted it, but the error stayed, and every recovery for the next three
hours "didn't settle". The job campaign stops at a fixed time, so with each
settle eating its full five minutes, no fault reached node 3 before the
campaign ended. That produced three more "missing coverage" findings.

Now a page that names an unreachable node leaves the run in the campaign,
and the controller reads it again on the next poll. The run fails only if
the node is still unreachable after 600 seconds, the soak's longest settle
budget, and the error then names the node and how long it was out.
Replaying candidate 6's snapshots through the checker without that error
turned every one of the 26 settle timeouts into a clean settle within 40
seconds of its fault (#954).

Candidate 7 failed once, at its last heavy check, and the harness had caused
it. The campaign drains two minutes before the soak's end, disabling its three
cron definitions on the way. But a cycle that has started finishes, and this
one's rolling deploy came 3½ minutes after the drain. That deploy applied the
whole workloads file, job fixtures included. An apply is the desired state:
it ran the `run_before` hooks and the plain jobs once more, and it put back
every cron schedule the drain had just disabled. The checker then found node
1 launching a cron occurrence and called it a leak after the drain. It
wasn't a leak. Every owner was live work, correctly attributed, and gone 15
seconds later. Now the harness leaves the job fixtures out of any apply once
the drain is asked for, or within a minute of it, because an apply's schedules
commit after its hooks. Apply doesn't delete job definitions a file leaves
out, so they stay exactly as the drain left them (#963).

That fix kept the clock-timed drain, and the same overlap came back for 0.2.2
candidate 4. An 8 h final runs a graceful whole-cluster stop and start at
hour 8, at the end of the last cycle, and that cycle finished after the
soak's nominal end. The drain started at 14:17:27, 33 seconds into the stop,
and the controller's 110-second allowance ran out at 14:19:17. The cluster
wasn't back until 14:19:55. Three long batches each still had a few chunks
held on node 1, waiting for the harness's replay acknowledgement. That
acknowledgement is a call to the API, and a stopped cluster can't answer it.
Now the harness doesn't set `job_stop_at` until the cycle loop has finished,
so the drain starts only once every fault and special is over. The harness
then waits for the controller's exit status before the final heavy check
(#1338).

The harness lost a verdict of its own too. It starts the job controller with
`&` and, at teardown, used to `wait` on the controller's pid to learn how it
exited. At the end of one 0.2.1 fast soak that `wait` printed `pid 16852 is
not a child of this shell` and returned 127. The harness runs under
`#!/usr/bin/env bash`, which on macOS is `/bin/bash` 3.2, and an hour of soak
forks enough short-lived commands (`date`, `python3`, `limactl`) to wrap the
pid space. When a new child gets the controller's old pid, bash 3.2 deletes
the controller's dead job without saving its status, so the shell forgets it
ever had that child. That soak had already failed, but any
run whose controller drained and exited on its own would have been failed
whatever its status. Now the controller writes its exit status to
`jobs/exit-status` as it returns, crash included, and `finish()` reads that
file instead of calling `wait`. A missing file means something killed the
controller, and fails the run. The file also tells the harness that the
controller has gone, so it never signals a pid that now belongs to someone
else (#1035).

Candidate 7's jobs fast tier then turned one refused summary into eight
failures. A shared-runc run reported two active commands against one held
task. The run-level count adds up what each node said at its last sync, and
the leader keeps a silent node's view until it answers again. Node 3 had been
powered off holding the run's last chunk with one command running. The leader
took the chunk back after the silence timeout and granted it to node 1, which
reported its own command. Node 3's last view still said one, so the sum said
two. (We're inferring that last step: the controller kept the message but not
the body.)

The rule now is that a node counts for at most what the leader says it holds:

```rust
let holds = state
    .held_by(&node.node)
    .map_or(0, |chunks| state.tasks_in(chunks));
sum.checked_add(node.counters.active_commands?.min(holds))
```

`held_by` returns an `Option`, `None` for a node with no grant, and
`map_or(0, ...)` turns that into zero tasks. The `?` inside the closure
returns `None` from the whole fold when a node can't count its commands, so
the summary says "unknown" instead of guessing. Grants never overlap, so the
clamped sum can't exceed `held`, however stale a view is. A node that lost
its chunks counts for nothing; its command still shows up in
`other_in_flight_attempts`, because the leader can't prove it has stopped.

The harness half was the old problem from candidates 5 and 6: the campaign
keeps every error for the whole run, and the checker failed every settle that
saw one. Now the checker fails on a campaign error once, records it in its
state, and shows it as `info` on later checks, so each later fault is judged
on its own recovery. The final verdict still fails on it, because
`coverage_failures` reads the campaign's errors. And the controller now saves
the refused summary body under `jobs/refused/` beside the error, so the next
refusal won't need inferring (#968).

The first 12-hour jobs final to get that far ran out of runs. The controller
admitted at most 256, a number picked when the longest tier was eight hours,
and it prepares about 25 an hour. At 10.5 hours `prepare` raised "retained run
budget exhausted", and because it raised out of the whole step, the
controller never reached the polling below it. Every progress counter froze.
An hour and a half later the drain asked to cancel runs it hadn't looked at
since, and Bun answered 404: it had pruned them, as it does an hour after a
run finishes (sooner when newer runs push it out). The drain retried those
cancels until its deadline. The budget was bounding the wrong thing. It
counted runs ever admitted, while the cost it guards against is runs held:
the controller's state and the candidate's run store. Now a run counts from
admission until an hour after the controller sees it drain, when the
candidate would have pruned it anyway. A 12-hour run holds about 31 at its
busiest, and `--plan` prints the expected count and that peak beside the
limit, refusing a schedule that wouldn't fit. When the budget is full, the
controller records it once and keeps polling, so the runs it has still drain
and free their slots. A 404 is now a `Gone` error (a subclass of
`InvalidEvidence`, so code that catches the parent still sees it), and the run
leaves the campaign either way. Whether it drained is a separate question. If
the controller's last look showed it drained, it did. Anything else, including
a run last seen nearly finished, is an unknown outcome and fails the record.
"Probably finished" is exactly the guess the soak exists to refuse (#989).

0.3.0's candidate 4 failed its fast tier on a single line: "runc missing
coverage: active power-off overlap". Everything else passed. The soak had cut
power three times, and each time only `shared-runc` and `process` runs were
active on the node. The gate is right to ask for that evidence, since a fault
no job lived through proves nothing about jobs. But the harness asked the
controller what was running at the instant of the cut, once. A runc task
sleeps 20 seconds and then spends a while starting its next container, so a
node is between runc commands for a good part of every minute. Three cuts, three
coin tosses, and the seed lost all three. The next run of the same candidate
would probably have passed, which is exactly what's wrong with it: a red tier
that a rerun turns green teaches everyone to rerun.

So the harness now waits for its witnesses. Before a power-off, a Bun kill or
a node fault, `job_soak.py mark --wait` reads the controller's snapshot every
two seconds until a run of each mode is active on the target node, and only
then lets the fault strike, for at most 90 seconds. The kinds it waits for
are the ones the gate owes, `GATED_KINDS`; a deploy kill, which has to land a
set number of seconds into its rollout, marks at once. A wait that runs out
doesn't hold up the schedule. It records a `job-overlap` event naming the
mode it never saw, and the fault goes ahead, so if the gate fails after that,
a mode really had no work on that node for a minute and a half. That's worth
a look. The check itself didn't change at all.

`mark` takes the clock and the sleep as parameters, `clock=time.time` and
`pause=time.sleep` by default, so a test can drive it on a fake clock
without waiting. Python lets a default be any object, functions included,
and evaluates it once, when the `def` runs. That's the classic trap with a
mutable default like `[]`, but for a function it's what you want. Two tests
lean on it. `test_a_power_off_waits_for_a_runc_run_on_its_node` replays
candidate 4's cut: runc starts on the node six seconds after the fault was
due, and the mark lands then. `OverlapEverySeed` reads each tier's schedule
from the harness's own `--plan`, then, for each of 150 seeds, places every
gated fault in its slot, picks its node and draws every mode's activity on
every node. Every fault in every tier must overlap all three modes. The
activity model has gaps of up to four seconds between tasks of 20 to 30,
which means some moment in any 90-second wait has all three running; that's
the part of the run the harness can't choose. The same seeds without the
wait leave faults uncovered, so the test can fail (#2105).

This machinery still needs the normal staged fast and final qualification on
the integrated candidate. It records reliability under app load and faults;
the hourly saturation measurements and #668's retained-storage work answer
different questions. No extrapolated daily rate determines a soak pass.

### The exit gate: half a day of faults

So when can 0.2.0 say "100 million jobs a day"? The roadmap said the release
"still requires real-runtime qualification", #668 had one list of conditions
and the September plan had a table of targets nobody had measured. Three
answers is no answer. The audit settled it (decision D18-C): #668's list is the
gate, on at least three nodes. As written, that meant 24 hours at 1,158
accepted successes a second or more (100 million divided by 86,400 seconds)
plus headroom, with apps running, several resource profiles, and worker loss,
leader loss, delayed messages and disk faults along the way. For 0.2.0 the
maintainer halved the duration (12 October 2026): 12 hours at the same rate,
still on the three-node quickstart cluster with every fault, at the default
1,390 a second, as a reasonable approximation of the day. The September table
survives as measurements every run records, but none of them can fail it.

We didn't write a new harness for this. The soak controller above already
admits work idempotently, audits effects and proves fault overlap, so the job
qualification is the same soak with three switches, which
`qualify-jobs-sustained.sh` sets per tier. `--job-load target` turns the
shared and host short runs into 1,048,576-task arrays of `true` and fails the
record if the campaign averages less than the target rate, faults included.
`--node-faults` adds one node-level fault to every cycle: netem delay towards
a peer, a disk filled to its last 64 MiB, or Bun's own writes throttled to 20
IOPS with a systemd property. And every run writes a `.jobs.json` beside its
record with the accepted rates and the M8 measurements. `--plan` prints the
schedule without touching a cluster, which is how the CI tests check that the
fast tier's first four cycles carry every fault kind and every special.

Twelve hours didn't last past 0.2.0. Its release gate ran two final soaks back
to back: the 8-hour V02 final, then the 12-hour job final, which is the same
soak with the jobs and node faults added. The second checks everything the
first does, so running both bought nothing but a day. For 0.2.1 the
maintainer set one 8-hour slot for all the final soaks (17 October 2026,
[#991](https://github.com/reliaburger/reliaburger/issues/991)): the job final
runs 8 hours and replaces the V02 final in the gate, and
`qualify-sustained.sh --tier final` stays for running the V02 soak alone. The
fast tiers, which the fix-and-rerun loop runs again and again, went from 90
minutes to one hour. That fits because the compressed schedule already put
every fault kind and every special in its first four ten-minute cycles, which
the harness always finishes however far the slots overrun. The node faults
needed one change. They used to visit a node three cycles in a row (delay,
disk, fsync on node 1, then the same on node 2), so in six cycles node 3 never
got one. Now each round of three puts one kind on each node and the next round
shifts them along by one, which reaches every node in the first three cycles
and every kind on every node in nine. The 8-hour final's eight node faults
cover eight of those nine pairs.

Why node-level faults only? In 0.2.0, `relish fault kill` against a job was
refused by the same replica rail that protects apps, and an array's attempts
inside a shared executor weren't anything Smoker could name. Killing Bun,
delaying a node or filling its disk needs no per-job targeting, and it's what
an operator's hardware does anyway. 0.2.2 made chaos job-aware (#704): a
fault can now name a job and a task index, and the replica rail stands aside
for work that is meant to finish. Chapter 8's "Faults for things that finish"
tells how.

Two measurements needed a little product code. A retry used to be a number:
the bulk ledger keeps final outcomes, so when four fresh-container retries
recovered during the hourly runs, nobody could say why the first attempts had
failed. Now each chunk report carries counters by cause:

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryCauses {
    pub exit_code: u64,
    pub signal: u64,
    pub timeout: u64,
    pub unknown: u64,
    pub launch: u64,
    pub unrecorded: u64,
}

impl RetryCauses {
    pub fn total(&self) -> Option<u64> {
        [self.signal, self.timeout, self.unknown, self.launch, self.unrecorded]
            .into_iter()
            .try_fold(self.exit_code, u64::checked_add)
    }
}
```

Six numbers per chunk, never a row per task (`launch` came later, for the
failure in the next section). `try_fold` walks the array with
an accumulator and stops at the first `None`, and `u64::checked_add` returns
`None` on overflow, so `total()` can't wrap around to a small number the way
an unsigned `a + b` does in C (and in a Rust release build, where overflow
checks are off). The leader refuses a chunk whose causes don't sum
to its `retried` count, just as it refuses one whose outcomes don't sum to its
size. The `unrecorded` bucket is the honest part: the node's ledger stores
attempt counts but not reasons (22 bytes a record, and #678 is busy shrinking
that), so a chunk resumed after a restart reports the retries it can't explain
as exactly that. The node only counts a cause once the next attempt has really
started, which keeps the sum equal to `attempts - 1` on every early return.

The duration buckets get the same treatment. The state's decoder refuses any
array whose buckets hold more samples than tasks that ran, so a report that
broke that rule would be applied live and then fail on the next snapshot
install, and no new follower could load the state. `complete` now sums the
report's buckets with `checked_add` and refuses the report, before it changes
anything, when the total exceeds `succeeded + failed_count`. The live apply
and the decoder now enforce one invariant, not two, and
`accepted_duration_counts_survive_a_snapshot_round_trip` checks that what one
accepts the other can read.

The other was start lag. The reusable pools already time the command itself,
so the gap between the pool taking an attempt and the command starting falls
out of a subtraction, binned into the same power-of-two millisecond buckets as
the run times. `std::array::from_fn(|bucket| counters[bucket].load(..))` turns
sixteen atomics into the plain `[u64; 16]` the node sends to the leader: the
closure runs once per index, so there's no loop and no uninitialised array to
fill.

The harness covers real VMs; a test has to cover the case the issue called
untested. Every leader change test so far moved leadership with cron, never
while an array held grants. The new cluster test kills the leader *after* it
starts running its own share. It reads which chunks the dead leader held from
the new leader's state before the silence clock can take them back, then waits
for the array to finish and checks three things: every task succeeded exactly
once, the accepted retry count is exactly one per flaky index (with its cause),
and every chunk accepted at a later grant attempt is one the dead leader held.
Two Linux versions of the same test use real shared-runc and host executors.
There the old leader's executor keeps running after its control plane stops,
which is the nastier case: its commands finish, and none of their reports may
ever count.

"None" turned out to be one word too strong. In CI the test once failed with
"chunk 0 was accepted from the dead leader", on an array that had otherwise
finished perfectly ([#1007](https://github.com/reliaburger/reliaburger/issues/1007)).
The test killed the leader as soon as its view showed a succeeded task, and the
leader writes a tick's accepted chunks a moment after it records that view. If
the leader's own chunk 0 landed in that tick and the tick committed first, the
leader had accepted its own report while it was still the leader. That's
correct, and the old assertion failed it anyway. The same goes for a tick the
old leader appended just before it died: the new leader commits it as part of
its election, because Raft never drops an entry a majority already holds.

So the question the test asks is *when* a report was accepted, not whose it
was. Raft gives us a clean line. A new leader commits a blank entry in its own
term straight after its election, and once it has applied an entry of its own
term, every entry the old leader wrote is applied too. The test records the
chunks accepted from the leader just before the kill, waits for
`applied_own_term` (the applied log id's term equals the current term), records
them again, and checks that the first set is inside the second. At the end, any
chunk still owned by the dead leader must be in that takeover set, at attempt 1.
A report accepted after the takeover, which is what the test exists to rule out,
still fails it. `leader_id.get_term()` is openraft's accessor for the term half
of a log id; the leader id is a struct rather than a bare number, so it's a
method call and not a field.

To make sure the legitimate case is always exercised, the kill now waits until
the leader has had at least one chunk of its own accepted *and* still holds
more. With the old assertion put back, that version failed five runs out of
five with the CI message; with the new one it passed a hundred runs in a row on
a busy laptop, each with two of the leader's chunks accepted before the kill.

Finally, a regression guard. `relish bench --scenario` and `--compare` used to
be mutually exclusive, so the throughput we were proudest of had none.
`--compare OLD.json` now checks a scenario against an earlier report of the
same scenario and fails on a drop beyond `--tolerance`. A different window or
concurrency makes the verdict informational, because comparing unlike runs is
how the misleading numbers above happened. The five-round rerun's forty reports
are committed as the first baselines.

The September table also didn't transfer as cleanly as we'd hoped. Its targets
describe one 1M-task batch on a quiet cluster, and a soak is nothing like that.
Take "leader RSS growth at most 64 MiB". The record computed it as the highest
sample minus the first, but over 90 minutes a node runs ten or so Bun
processes: crashes, kills, an upgrade exec'ing in place. The first sample came
from a process that had just started and the highest from a different one that
had been serving apps for an hour, so the difference measured nothing. Now each
process (its boot, pid and image, since an upgrade keeps the pid) gets its own
steady state, the median of its samples once it has been seen for ten minutes,
reported with its peak. The node serving the API (node 1, the one the harness
and the job controller talk to) gets 512 MiB and the others 384 MiB, since
the Raft leader can be any of them. Storage
moved to 64 MiB per million, above the measured 45. And the Raft counter reads
the council's commit index, so it counts every write in the cluster: app
deploys, leases and certificate renewals as well as task arrays. Comparing that
with a per-batch budget would be meaningless, so the row is recorded without a
target until the evidence separates task-array writes. The maintainer settled
these on 15 October 2026 ([#668](https://github.com/reliaburger/reliaburger/issues/668)).
They're still recorded, never gated: a leaking Bun fails the soak through
`leak-rss` and the wtf report, as before.

A table of first, last and highest samples hides when things happened, and the
evidence directory with the full series never leaves the release host. So the
record now draws the series too: `sustained_check.py render` writes SVG charts
of each node's Bun memory (with the 512 and 384 MiB lines), open fds, CPU and,
for a job soak, accepted jobs a second against the target, with every fault,
upgrade walk and special marked along the bottom. It's a few hundred lines of
Python string formatting rather than a plotting library, because the release
scripts use only the standard library, and the output is deterministic so a
re-render shows no diff. The 0.2.0 jobs final shows why it was worth it: the
jobs chart drops to zero at 10.5 hours, the moment the controller ran out of
its run budget ([#989](https://github.com/reliaburger/reliaburger/issues/989)),
while the memory chart beside it stays flat. The table said the same thing, but
you had to know where to look.

Charts show what happened. They don't show what *didn't*. Until 0.2.3 the
final verdict checked four things: no open failures, the full schedule, eight
hours on the clock and a candidate digest string in `metadata.json`. Forget
`--soak-bun` and every upgrade slot logged "skipped" and moved on; the record
still said the gate passed. Adopt an existing cluster with `--home` and the
digest was whatever you typed, since nothing had downloaded the candidate. A
quiet run and a thorough one looked the same
([#1061](https://github.com/reliaburger/reliaburger/issues/1061)).

So the record now carries an execution inventory: what the schedule owes
against what the run completed, built from its events and the bytes it kept.
A fault counts once it was injected (a chaos fault the rails refused doesn't)
and the cluster settled after it. A walk counts once the nodes reached the soak
build, rolled back and settled. Quorum loss needs quorum back. The candidate
counts only if this run bootstrapped it and the `candidate.json` it kept
hashes to the qualified digest. A final tier is held to the 8-hour full
schedule whatever its metadata says, so relabelling a fast run as final, or a
V02 final as the job final, lowers nothing. Anything short fails the record.
The harness refuses to start a final without a soak build, a digest or with
an adopted home, because such a run could only end incomplete.

Writing the inventory turned up a gap nobody had noticed. The final ran two
chaos kinds in each of its four chaos slots, eight in all, and there are nine
kinds since `cpu` and `memory` arrived (#699). Every 8-hour final had quietly
skipped the memory fault. A full-schedule slot now runs three. The checker
keeps its own copy of the schedule, and a test holds it against the harness's
`--plan` output, so the two can't drift apart again.

The hosted workflow can't sign a soak build, so its runs can never complete a
tier. It now says so: it passes `--tier custom`, and the record calls the run
a diagnostic.

Two smaller blind spots sat next to the inventory
([#1062](https://github.com/reliaburger/reliaburger/issues/1062)). Fault
choices came from bash's `$RANDOM`, unseeded, so nobody could replay the run
that found a bug. Worse, `$RANDOM` inside `$(...)` runs in a subshell, and
bash reseeds a subshell's generator, so even a seed at the top wouldn't have
helped. Now every choice goes through `sustained_check.py choose`, which takes
draw *n* of the run's seed from a fresh `random.Random(f"{seed}:{n}")` and
counts draws in `choices.json`. Same seed, same choices, in the same order,
and a resumed run picks up at the next draw.

The other was the leak checkers. `leak-rss` starts judging a Bun process an
hour after it appears, and every kill, power-off or upgrade exec makes a new
one. The 0.2.0 final's own evidence shows the gap: the longest Bun on node 2
lived 48 minutes, so `leak-rss` never once judged that node in eight hours.
The record now reports each checker's armed minutes per node, and a final
gates on them. The fix wasn't in the checker. Its hour-long warm-up is there
for a reason: a young process's memory is still growing for honest reasons.
The fault schedule was the problem, since it never let any Bun get old. So a
final now ends with a quiet tail, two hours and a quarter after the last
cycle with no faults, walks or specials. The apps and jobs keep running, so there's still
something to leak. Every node gets an hour to arm `leak-rss` and an hour of
comparison samples, and the final fails unless each checker was armed for an
hour on every node, with one unbroken half-hour among them. The final grew
from eight hours to about ten and a half. We chose that over cutting the faults to six,
because the faults are what the eight hours were for.

The hour itself turned out to be too simple a baseline for long runs. In
0.2.7's 24-hour memory run, node 2's RSS followed its log store, which the
volume writer's eight lines a second took 15 hours to fill, so at the hour
node 2 was at 76% of where it ended and `leak-rss` failed it 13 times.
Moving the hour to two or four hours still failed it. So outside a final
the warm sample now waits for the node's log and metrics stores to be 90%
full, between the hour and six hours. On its own that would hide a real
leak that starts late, so the record also gives each node's RSS slope over
its last six hours, fitted by least squares. Nodes 1 and 3, which levelled
off, show about 0.6 MiB an hour and node 2 about 2.4, and the next memory
run decides what slope fails. A final keeps the plain hour, because its
quiet tail is sized for it. The test replays that run's 867 samples, so
the rule is checked against the data that prompted it.

My first proposal for the tail was 90 minutes, an hour to arm and half an
hour to compare, beside a 60-minute exposure threshold. Do the arithmetic and
that fails every final. The last cycle ends with an upgrade walk and a
graceful whole-cluster stop, so the tail is all the exposure a node gets, and
90 minutes arms `leak-rss` for 30. Writing the fixture first caught it before
an eight-hour run did.

The fixed two hours had the same mistake one size smaller, and the fixture
didn't catch it, because the fixture wrote the exposure straight into the
checker's state instead of producing it from samples. The checker can only
date a Bun from the first sample that shows it, and samples come every five
minutes. The graceful stop runs after the last cycle's sample, so each new
Bun is first seen up to five minutes into the tail. And the harness sets the
next sample's time *after* each observe finishes, so a 30-second observe
stretches every interval to 330 seconds. Feeding the checker that grid, from
a restart at the tail's start to the observe after it, gave `leak-rss` 54
minutes of the hour it needs. The tail is now two hours and a quarter, and the
test that guards it drives the sampling, not the result.

The tail had one more assumption in it: that a quiet cluster is a normal
one. The 0.4.1 rehearsal's final failed once, in the tail, on
`memory_high: Memory usage above 85% for 10 minutes`
([#3223](https://github.com/reliaburger/reliaburger/issues/3223)). Bun wasn't
leaking. Every process climbed for about 35 minutes after its start, then
held at 370 to 390 MB. What had changed was where the apps ran. One of
the final's specials stops and starts the whole cluster, and the nodes come
back one after another. The scheduler places each replica on a node that's
up, and nothing moves it back when the others return. So the placements
went from 17/30/15 to 34/13/15, and node 1, a 2 GiB VM that's also the API
node, sat at 88% for an hour and a half. The 0.4.0 final had the same skew
on its node 3 and passed only because the node dipped under 85% once every
ten minutes.

Raising the threshold, or the VMs' memory, would have hidden a real signal
to pass a test. So the harness now does what an operator would: before the
tail starts, it spreads the apps back out with `relish move`, the cold move
0.4.1 adds. The planning lives in `soak_rebalance.py`, a pure function from
the council's placements to a list of moves, so the tests can feed it the
rehearsal's 33/13/15 and check where it lands:

```python
movable_total = sum(load.values()) - sum(fixed.values())
bound = math.ceil(movable_total / len(nodes)) if nodes else 0
cap = {node: fixed[node] + bound for node in nodes}
```

`fixed` counts, per node, the replicas that must stay: apps with a managed
volume, apps with a replica on every node (daemons among them, since no node
lacks one) and apps the scheduler is in the middle of something with. The
plan then takes one replica at a time off the node furthest over its cap,
preferring the app with most replicas there, and gives it to the node
holding fewest of that app, so a move never piles an app onto one node. The
shell side runs each move, waits for it to finish, and plans again after
each round without the replicas whose move was refused, say a pinned app
whose label only one node has. It stops after 20 minutes whatever happens.
If the moves fail, the tail's checks judge the cluster as they did before,
which is the honest outcome: an alert that fires then is a finding.

Two things can go wrong after a move is asked for, and the harness handles
neither by itself. A move can end `recovery-required`: the replica was handed
to its target and something broke after that, so only an admin's `relish move
resolve` should decide what happens to it. The harness logs the move, leaves
it alone and goes on with the others, and the record's line names it as left
for a person. And the cluster may not settle within ten minutes of the moves.
That's a new check, so it starts on probation, as the soak's other new checks
did: the harness records it the way it records any finding on probation (a
failure of class `probation`, which `sustained_check.py` lists and doesn't
fail the run on), says so in the record's line, and starts the tail anyway.
A cluster that's still settling when the tail starts is what the tail's own
checks are there to judge.

That leaves the product question open. A cluster that never rebalances
after a node returns meets this on small nodes too, outside any soak.
Whether Reliaburger should rebalance by itself, under a budget, is a design
question for a later release; the soak shouldn't wait for it.

### A task that failed before it ran

Candidate 3's fast soak failed one fresh-runc task of ordinary work, out of
hundreds, on its *first* attempt. The run allowed three, and it retried none.
Node 2 was powered off at the time and node 3 was logging pull-through cache
fallbacks: `registry leader refused proposal: 503 Service Unavailable`. And
that was all we had. Bun didn't log a failed attempt's reason, the harness
didn't fetch it, and the run's details expired after an hour (#889).

The code told us more than the logs. In `TaskAttempts::run`, every outcome
except one went back round the retry loop. That one was `SpawnFailed`, whose
doc comment said "The process couldn't be started. Retrying can't fix that."
That's true of a binary that doesn't exist. But the fresh-runc path turned
*every* error before the command was authorised to start into `SpawnFailed`:
the namespace policy lease, `runtime.create` (which pulls the image), egress
enforcement, address publication and capture reset. An image pull that hit a
registry mid-election cost the task all of its attempts. It's the same mistake
the reusable pool had made with a slow `runc state` call, earlier in this
chapter, one layer up.

The maintainer's rule was short. An attempt whose launch fails on an image pull
or a registry error is transient, and retries against `max_attempts` like any
other failed attempt. A spec that is invalid or unsupported is permanent, and
fails at once. Either way Bun logs the error, and the task keeps it.

So `SpawnFailed` is gone, and the one outcome became two:

```rust
pub enum AttemptOutcome {
    // ...
    /// The attempt was refused before its command ran, because the job's
    /// spec is invalid or unsupported here.
    Refused { reason: String },
    /// The runtime, the host or a registry failed before the command ran.
    LaunchFailed { reason: String },
    // ...
}
```

`is_retryable` lists `LaunchFailed` beside exits, signals, timeouts and unknown
outcomes, and leaves `Refused` out. Because it's a new enum variant, every
`match` on `AttemptOutcome` stopped compiling until it said what to do with it.
The retry-cause counter was one of them, which is how `RetryCauses` grew its
`launch` field. In C, a `switch` with a forgotten `case` compiles happily, and
here the gap would have been quiet: the chunk summary files any retry it can't
explain under "not recorded across a restart", so a registry outage would have
looked like a node restart.

The harder question is which errors are which. We didn't want to match on
error strings, so the classification lives on the types. `GrillError`, the
runtime's error, answers one question:

```rust
pub fn refuses_spec(&self) -> bool {
    matches!(
        self,
        Self::ImagePull(
            image::ImageError::InvalidReference(_) | image::ImageError::InvalidConfig { .. }
        )
    )
}
```

The `|` inside a pattern means "either of these", and `{ .. }` matches a struct
variant whatever its fields hold. An image reference that doesn't parse, or an
image whose digest-verified config isn't valid, will fail the same way every
time. Everything else (a manifest or layer pull, a digest mismatch, a full
disk while unpacking, a runc call, network setup) is the runtime or the host,
and a later attempt may get past it.

0.2.1 gave the runtime refusals of its own, found before anything is pulled
or started: a binary that's missing or not executable (#881, #905), a spec
with nothing to run, and an image on a node started with `--runtime process`,
which runs only host processes (#914). They come back as
`GrillError::LaunchRefused`, carrying a `LaunchProblem` that says which. Each
is the spec's fault as surely as a bad image reference, so `refuses_spec`
gained a third arm, `Self::LaunchRefused { .. }`. Without it, a job whose
image can't run on a process-only node would have been launched
`max_attempts` times, refused for the same reason each time.

That arm showed up a test that had only ever run on Linux (#934). The
wall-clock acceptance test for job retries ran `exec = "/bin/false"` and
expected at least one retry. On macOS it failed every time: the job failed in
a third of a second with `restart_count` 0. The cause wasn't the retry path.
macOS keeps `false` in `/usr/bin` and has no `/bin/false`, so `create`'s
binary check refused the launch as `binary not found`, exactly as it should.
Linux has both paths, so CI, which runs that test only on Linux, never saw it.
The test now runs `/bin/sh -c "exit 1"`, a command at the same path on every
Unix host. A portable suite test pins the behaviour too, so portable macOS
checks it on every train: a process job whose command starts and exits
non-zero is a failed attempt, retried up to `max_attempts`, and its retries
show as the run's `restart_count`.

What about errors that could be either? A runc failure might be a bug in the
spec or a busy host. A full disk might clear in a minute. We picked "retry"
as the default, for two reasons. Every one of these errors happens before the
command is authorised to start, so a retry can't run the user's command twice.
And the retry is bounded: the existing backoff, cancellation and
`max_attempts` all apply, so a fault that persists costs at most two more
launches of a three-attempt task. Failing a task for good on a transient fault
loses the work. Retrying a doomed one costs a few hundred milliseconds.

The fresh path's launch block had one error type, `GrillError`, and one refusal
that isn't a runtime error at all: a job whose namespace credentials were
revoked while it waited. A small private enum gives it a home:

```rust
#[derive(Debug, thiserror::Error)]
enum LaunchError {
    #[error(transparent)]
    Runtime(#[from] crate::grill::GrillError),
    #[error("{0}")]
    Refused(&'static str),
}
```

`#[from]` makes `thiserror` write a `From<GrillError>` impl, so the `?` on
`self.runtime.create(&id, &oci).await?` still works inside the block: `?`
calls `From::from` on the error before returning it. `#[error(transparent)]`
passes `Display` straight through to the wrapped error. One method,
`LaunchError::outcome(authorised)`, then picks `Unknown` once the command was
authorised (it may have run), `Refused` for a refusal or a spec the runtime
won't accept, and `LaunchFailed` for the rest.

The runc test that proves the revocation refusal,
`runc_reusable_admission_preserves_warm_capacity_and_rechecks_queued_secrets`,
needs one command running before it queues a second behind it. It used to
give the first command 10 s to show as active, and on a loaded CI runner
starting the container took longer (#2679). Freezing the executor's cgroup
for 12 s, by writing `1` to its `cgroup.freeze`, fails it the same way every
time. A longer budget would only move the line. The wait now ends on one of
two events: the command shows as active, or its attempt ends, which it must
by the attempt's own 30 s deadline. An attempt that ended can't become
active, so the test then fails with that attempt's outcome, which says why.
`JoinHandle::is_finished` asks a spawned task whether it has finished
without waiting for it, so the loop can check it between polls.

The reusable pools already had `ExecutorError::is_transient` for their own
cold-start retry. Two changes made it agree. A runtime error now asks
`refuses_spec` instead of counting as transient wholesale, and a pull failure
keeps its type instead of being flattened into a `Protocol` string. And a
handful of errors that were filed as `Configuration`, "the job's fault", plainly
weren't: "the slot's previous executor has not retired" is a slot racing its
own retirement. They moved to a new `Unavailable` variant, which retries. When
the helper can't `exec` the command it reports an `errno`, and
`helper_spawn_outcome` refuses the task for the ones that mean the executable
is missing or unusable (`ENOENT`, `EACCES`, `ENOEXEC` and friends) and retries
the ones that mean the host is short of something (`EAGAIN`, `ENOMEM`,
`EMFILE`).

Then the cause. Every launch failure and refusal is now the attempt's output,
so `relish batch logs` on a failed task says why, even when the command never
ran. And Bun logs it:

```
batch 26 task 20 attempt 1/3: launch failed, will retry: image pull failed: ...
```

An unknown outcome went unlogged until #3025. A tester's once-a-minute job ended
every run "unknown", and Bun's log was silent. The reason was in the attempt's
output, but a job without `replay_unknown` stops at an unknown outcome and its
task record keeps no output, so the reason was dropped. The choice of line is
now a pure function, `attempt_log_line`, which takes the outcome, the attempt
number, `max_attempts` and `replay_unknown` and returns the reason and verdict,
or `None` for a command that ran. A pure function needs no runtime to test, so
the tests just call it:

```
batch 7 task 0 attempt 1/4: outcome unknown, held for an operator (replay_unknown is off): ...
```

That line is on the node, though, and the operator asks the leader. A node
holding an unknown outcome refuses its chunks at every sync until someone
replays them, and the refusal is what the leader logs and what `relish batch
status` prints under the node's name. It said `unknown execution outcome;
acknowledged replay required`, which is what, not why. So the pool's
counters now keep the first held attempt's reason beside the `unknown` flag,
and the refusal carries it:

```
node-1: can't run it: unknown execution outcome (runc state unavailable: permission denied); acknowledged replay required
```

The flag stays an `AtomicBool`, because the executor's hot paths load it
without waiting; the reason sits behind a `tokio::sync::Mutex<Option<String>>`
that's touched only when an attempt is held and at each sync. The node
repeats the refusal at every sync, so the reason is cut to 512 bytes, at a
character boundary: slicing a `str` in the middle of a UTF-8 sequence
panics in Rust, so the loop walks `end` back with `is_char_boundary` first. A
new grant from the leader clears both.

A million-task array whose image can't be pulled would write three million of
those lines, so each array's pool logs at most twenty a minute and then
counts. The next line it logs says how many it left out. The limiter's state
sits behind a `std::sync::Mutex`, not tokio's: the critical section is a few
integer updates in a synchronous call, and it's never held across an `.await`,
which is the one thing that makes a blocking mutex dangerous in async code.

The tests are unit tests for each layer: `refuses_spec` against every image
error and a few runtime errors; the fresh path with a mock runtime whose
`create` fails as a 503 pull (a launch failure, reason as output) and as an
unparseable reference (a refusal); and the task pool, where a `FakeRunner`
that always fails to launch is tried exactly `max_attempts` times, with every
retry counted as `launch`, while a refusal runs once. Cancelling during the
retry's backoff starts no further attempt, and a singleton without
`replay_unknown` retries a launch failure at once, because unlike an unknown
outcome there's nothing for an operator to decide. The portable suite runs the
same through the API, Raft and the leader's chunk check:
`a_launch_failure_is_retried_with_its_cause_and_a_refusal_fails_once`.

### Who the OOM killer takes

Six hours into run 1 of 0.2.0's jobs final, node 1 ran out of memory and the
kernel killed Bun. Three times. Bun wasn't the culprit: it sat at 150 to 380
MiB. Lima's guest agent held a gigabyte and was leaking a socket for every
forwarded connection
([record](../qualification/2026-10-16-v0.2.0-release-closure.md)). So why did
the kernel pick Bun?

When memory runs out across the whole machine, the kernel's OOM killer scores
every process and kills the highest. The score is roughly the process's share
of memory in thousandths, plus its `oom_score_adj`, a number from -1000 to
1000 in `/proc/<pid>/oom_score_adj`. The guest agent runs at -500. Bun ran at
0 in 0.2.0, which made a 300 MiB Bun a better target than a 1 GiB guest agent.

0.2.1's units already set `OOMScoreAdjust=-900` (#700). That's half the fix,
and on its own it backfires quietly: a child inherits its parent's score, and
everything on the node is Bun's child. runc, the process owner, the reusable
executor's helper and every task it forks would all run at -900, as protected
as Bun itself. Under pressure the kernel would go for sshd or journald first.

So the other half is a positive score for workloads
([#984](https://github.com/reliaburger/reliaburger/issues/984)). The OCI
runtime spec already has the field, `process.oomScoreAdj`, and runc applies it
before the container's first instruction. `OciProcess` gains it:

```rust
#[serde(
    rename = "oomScoreAdj",
    default,
    skip_serializing_if = "Option::is_none"
)]
pub oom_score_adj: Option<i32>,
```

`rename` gives the JSON key the spec's camel case; `default` lets an older
record without the key still load as `None`; `skip_serializing_if` leaves the
key out when there's nothing to say, so Bun's internal runtime commands keep
the score they inherit. Every generator that builds a workload's spec (apps,
init containers and jobs, which also covers each executor's helper and the
fresh-container tasks) sets it to one constant, `WORKLOAD_OOM_SCORE_ADJ`, at
+500. That's above anything the node itself runs, so the smallest workload
goes before the guest agent, the daemons and Bun. A task is the cheapest thing
on a node to lose: it retries.

Host workloads have no runc to apply the field, so the process owner's
execution gate does it, right after joining the workload's cgroup and before
it `exec`s the user's command:

```rust
fn raise_oom_score(spec: &super::oci::OciSpec) -> io::Result<()> {
    let Some(wanted) = spec.process.oom_score_adj else {
        return Ok(());
    };
    if !cfg!(target_os = "linux") {
        return Ok(());
    }
    let path = Path::new("/proc/self/oom_score_adj");
    let current: i32 = std::fs::read_to_string(path)?
        .trim()
        .parse()
        .map_err(|error| io::Error::other(format!("unreadable oom_score_adj: {error}")))?;
    if wanted <= current {
        return Ok(());
    }
    std::fs::write(path, wanted.to_string())
        .map_err(|error| io::Error::other(format!("cannot raise oom_score_adj: {error}")))
}
```

`cfg!(target_os = "linux")` is the expression form of `#[cfg]`: the code
still compiles on macOS, where there's no `/proc`, but the branch is a
constant there and the function returns early. `.parse()` picks its target
type from the annotation on `current`, here `i32`. The gate only raises the
score. Lowering it needs `CAP_SYS_RESOURCE`, and a spec asking for a lower
score is asking to be protected, which no workload should get. If the write
fails, the gate refuses to run the command, the same as a cgroup it can't
join.

The dev cluster launches Bun with `nohup`, not a unit, so its shell writes -900
to its own `oom_score_adj` first and Bun inherits it. The job benchmark passes
`--property=OOMScoreAdjust=-900` to `systemd-run`.

That launch line hid a hang. It read `echo -900 > ... && nohup
bun ... > /var/log/bun.log 2>&1 &`, and the `&` at the end doesn't background
Bun. It backgrounds the whole `&&` list, as a subshell. That subshell kept the
`limactl shell` session's stdout open while it waited for Bun to exit, and
`limactl` waits for end-of-file on its output, so `relish dev create` sat at
"starting bun agents" for as long as Bun ran
([#2975](https://github.com/reliaburger/reliaburger/issues/2975)). Bun's own
redirect was fine. The process holding the pipe was the shell around it.

The launch now writes the score as its own statement, `echo -900 > ... ||
exit 1;`, and backgrounds only Bun, with stdin from `/dev/null` and stdout and
stderr in the log. A failed write now fails the launch, where before it failed
quietly in the background. `start_agent` also gives each launch a 60-second
deadline. On the Rust side that's `tokio::time::timeout` around the child's
`output()` future. When the timeout fires it drops that future, and
`kill_on_drop(true)` on the `Command` makes dropping it kill `limactl` too.
Without that, a hung `limactl` would outlive the `relish` that gave up on it.

The test needs no Lima. `fake_lima` writes a `limactl` script that turns
`limactl shell NODE sudo bash -c LAUNCH` into a local `bash -c LAUNCH`, and a
`bun` script that sleeps. `starting_an_agent_returns_while_bun_keeps_running`
runs the real launch line through `start_agent_with`. With the old line it
timed out after 10 seconds; with the new one it returns at once.

The tests come in three layers. `workloads_are_the_oom_killers_first_choice_before_bun`
checks every spec generator carries the score, and
`oom_score_is_written_as_the_oci_process_field` checks the JSON key runc reads.
On Linux the portable suite runs a real owner: a workload that asks for a
higher score than the test's reads it back from `/proc/self/oom_score_adj`,
one without a score reads its parent's, and one that asks for -1000 doesn't
get it. The first version asked for +500 and failed in CI, because GitHub's
runner already starts every job process at 500. Nothing was raised, so the
test couldn't tell a working gate from a missing one, and its guard caught
that. Now it asks for halfway between its own score and the maximum. The unit
test in `provision.rs` from #700 still pins the unit's -900.

### A cron that stopped without a word

Ninety minutes into 0.3.6's 8-hour jobs final, the soak's runc cron stopped
firing. The leader was healthy. The process and shared-runc crons on the same
node fired every minute. Yet the runc one, `* * * * *` with the default
`overlap = "forbid"`, had a run stuck `pending` for eight minutes, so the
leader recorded every later minute and started nothing. A second run stuck the
same way, the runc memory-limit fixture, had been OOM-killed by the kernel and
never reported `failed`. Both came loose only when the soak restarted that
Bun ([#2879](https://github.com/reliaburger/reliaburger/issues/2879)). It
happened twice in one night.

Two things were wrong, and the second hid the first.

The first was in how a single-task run forwards its logs. A fresh-container
singleton spawns a forwarder that follows the container's capture files into
the log store, and the attempt waited for it before reporting. The runc
follower stops when the launcher's state says it isn't running. It reads that
state through a *claim*, a shared handle on the container's runtime
generation, and when the generation retires, the cleanup consumes that claim.
Every later read through the follower's copy fails with "runtime command claim
is unavailable". A failed read isn't proof the workload stopped, so the
follower read on, for up to ten minutes, before giving up. The exit poll
retires a finished container within milliseconds and the follower checks
every 200, so the follower could lose that race on any run. The node's
journal held the evidence: app followers giving up with exactly that error,
ten minutes after their containers went. The OOM-killed run was stuck for
590 seconds when the restart freed it.

The fix has two halves. The follower now checks the intent journal when its
claim stops answering, and a retired, replaced or forgotten generation is
proof its source stopped. `IntentJournal::generation_ended` reads the record
without taking the claim. And the attempt no longer trusts any follower to
end. It gives the forwarder a bounded drain, then stops it:

```rust
if let Some(mut forwarder) = log_forwarder
    && tokio::time::timeout(self.log_drain, &mut forwarder)
        .await
        .is_err()
{
    forwarder.abort();
    crate::diag!(/* ... */);
}
```

A `JoinHandle` is itself a future, and `timeout` takes any future by value.
Passing `&mut forwarder` lends it instead: `&mut F` is a future whenever `F`
is one that can't move (`Unpin`), which a `JoinHandle` is. So when the five
seconds run out we still own the handle, and `abort` cancels the task. In Go
you'd reach for a `context` and hope the goroutine checks it; here the
runtime drops the task's future at its next `.await`, wherever it's stuck. The
attempt already has its exit status and output by then, so the run reports
`failed` with exit 137 on time. At most the last poll's worth of lines misses
the log store, and the run's captured output still has them.

The second problem was that nothing said any of this was happening. A `forbid`
skip returned "recorded" from the state machine and left no trace, while a
capacity skip was logged and raised a `job-skipped` event. Now the skip
reason names the run that held the occurrence back:

```rust
pub enum SkipReason {
    Capacity,
    Overlap { run: u64 },
    UnknownOutcome { run: u64 },
}
```

`Overlap { run: u64 }` is a *struct variant*: an enum case that carries named
fields, like a tagged union in C with the tag checked for you. Serde writes it
as `{"overlap":{"run":33}}`, and `Capacity` stays the plain string
`"capacity"`. The `Fire` transaction finds the blocking run with `find_map`,
which walks the runs and stops at the first closure that returns `Some`:

```rust
let blocked = self
    .runs
    .iter()
    .filter(|(_, run)| run.namespace == *namespace && run.name == *name)
    .find_map(|(id, run)| {
        if !run.replay_unknown && !run.unknown_owners.is_empty() {
            Some(SkipReason::UnknownOutcome { run: *id })
        } else if cron.overlap == OverlapPolicy::Forbid && active.contains(id) {
            Some(SkipReason::Overlap { run: *id })
        } else {
            None
        }
    });
```

The leader's `report_skipped` already turned capacity skips into a log line and
an event, so it now does the same for these, and `relish jobs` shows `skipped:
run 33 still active` beside the schedule. A new variant changes the replicated
state, which an older node can't read; 0.3.6 had already bumped the state
version, so no second bump was needed.

The tests follow the two halves.
`a_singleton_reports_within_its_drain_when_its_log_follower_never_ends` and
its sibling for a log sink that never accepts give the mock runtime a follower
that never ends, OOM-kill the task, and expect exit 137 well inside the task's
15-second timeout. Before the fix, both hang. `a_generation_has_ended_once_retired_replaced_or_forgotten`
pins the journal check, `a_forbidden_overlap_is_durably_skipped` now asserts
the skip names run 1, and
`a_forbidden_overlap_skip_is_logged_and_raises_an_event_naming_the_run` checks
the log line and the event. On Linux, `make test-linux` runs the real thing ten
times: a fresh-runc singleton with a 32 MiB limit, killed by the kernel, beside
a fresh-runc array.

## One budget, two schedulers

Here's a cluster that looks healthy and isn't. Three nodes, 8000 millicores
each. Someone submits a task array, and the leader grants its chunks to the
first node, whose executor fills its CPU with eight one-core attempts. A minute
later you deploy an app with three one-core replicas. The leader spreads them
one per node, the first node's agent tries to start its replica, and the
execution budget says no. Every few seconds the node's reconciler retries,
the budget says no again, and the leader, seeing a ready node with an app
placed on it, keeps the placement exactly where it is. One replica stays down
for as long as the array runs, beside two nodes with seven spare cores each.

Nothing in that story is a crash. Each piece did what it was built to do.
The node had *one* ledger, the `ExecutionBudget` from earlier in this chapter,
shared by app replicas, task attempts and reusable executors. The cluster had
*two* schedulers: the leader's app scheduler and the task-array grant loop.
And only one of them could see the ledger. A node's `StateReport` summed the
CPU and memory requests of its app instances, nothing else, so to the app
scheduler a node full of job attempts looked empty.

### Reporting what jobs hold, and only that

The obvious fix is to report the whole budget: "this node has 8000 millicores
used". That would count apps twice. The leader already reconciles app
placements against reports one instance at a time (`reserve_commitments` adds
only the part of each committed placement that a report hasn't accounted for),
and that per-instance view is what lets it resize a replica in place or tell a
placement that's started from one that hasn't. So the report keeps app
requests where they were and grows a second, separate figure:

```rust
/// Capacity held by job work in a node's execution budget: task attempts
/// and reusable executors, never app replicas.
pub struct JobReservations {
    pub cpu_millicores: u64,
    pub memory_bytes: u64,
}
```

The budget has to know which of its leases are which. Each `ResourceLease`
now carries a tag:

```rust
enum LeaseOwner {
    Application,
    Job,
}
```

That's a *fieldless enum*: the Rust version of a C enum, two named values and
no data, which we can compare with `==` because it derives `PartialEq`.
`try_acquire` and `adopt`, the paths the supervisor uses for app replicas,
create `Application` leases; `acquire` and `try_acquire_executor`, the task
executor's and the executor pool's paths, create `Job` leases and add to a
separate `job_used` total. The lease's `Drop` (the destructor Rust runs when a
value goes out of scope) subtracts from `job_used` only for a `Job` lease. A
quarantined attempt, whose retirement nobody has proved, never runs that
subtraction, so its capacity stays counted on both totals, which is the point
of quarantine.

On the leader, `build_cluster_cache` adds the two figures before planning:

```rust
allocated: Resources {
    cpu_millicores: u64::from(usage.cpu_used_millicores)
        .saturating_add(report.job_reservations.cpu_millicores),
    memory_bytes: (u64::from(usage.memory_used_mb) * 1024 * 1024)
        .saturating_add(report.job_reservations.memory_bytes),
    gpus: 0,
},
```

`saturating_add` stops at `u64::MAX` instead of wrapping round to zero, which
in a capacity sum would turn "impossibly full" into "empty".

### When the race goes the wrong way

Reports are seconds old by the time the leader reads them, and attempts start
whenever the grant loop says so. A replica can still be placed on a node that
had room at planning time and doesn't by the time its agent tries. Holding
that placement is the bug from the opening paragraph, just rarer.

`try_acquire` doesn't queue (an app replica waiting behind task attempts would
just be the same outage, slower), so the agent turns the refusal into
evidence. When an admission fails with `BunError::Capacity`, it records the
app's name and namespace, and a successful admission of the same app clears
the entry. The next
`StateReport` carries a `CapacityRefusal`, `build_cluster_cache` copies it into
the scheduler's cache, and the rule that decides whether a committed placement
stays put learns one more reason to say no:

```rust
if keeps_volume_home(placement, spec, self.retired) {
    return true;
}
if cache.capacity_refused(&placement.node_id, app_id, placement.ordinal) {
    return false;
}
```

(The `ordinal` argument came later, in 0.2.1. We'll get to why at the end of
this section.)

The order matters. An app with a managed volume still waits for the node that
holds its data, refusal or not: moving it would start it on an empty volume,
and that's the #423 bug we already paid for once. Everything else moves, and
because the node now reports what its jobs hold, the scheduler doesn't put the
replica straight back. Running attempts are never stopped to make room. A job
is somebody's work in progress; an app replica can start somewhere else.

We tested this the way the bug report described it. One test hands an
in-process leader scheduler two reports, one node full of job reservations and
one idle, and checks where the app lands. Another starts a real three-node
cluster whose executors share their agents' budgets, fills one node with an
array, and deploys a three-replica app. Both tests fail without the fix,
which we checked by switching the addition off and watching the replica land
on the full node, and pass with it.

That covered half the problem, and the 0.2.0 candidate 7 jobs soak found the
other half (#967). A `frontend` replica stayed missing for twenty minutes on a
node whose budget the job campaign had filled, and the leader said nothing
about it. Only the fresh-deploy path recorded a refusal. This replica was
being added beside two that already ran, through `AddAppReplicas`, and a
rolling or blue-green replacement reserves its new instance through
`ReserveRollingInstance`. Both returned `BunError::Capacity` without a word to
the report, so the leader's `keeps` saw a node with an unchanged request and
called the app converged. Now all three operations hand their result to one
helper, `note_admission`, which records a capacity refusal, clears the record
on success and leaves it alone on any other error. A future path that leases
app replicas needs one line, not a copy of the `match`.

The timestamp went too. A refusal used to drop out of the reports after a
minute, but the node's deploy retries back off to five minutes, so for four
minutes in every five the leader saw no refusal and kept the placement. We
could have raised the limit to the longest backoff plus a margin, but any
fixed limit is a guess about another module's constant. Instead
`capacity_refusals` became a `HashSet<(String, String)>` (a map to the refused
ordinals since #971, below), and an entry lasts
until something actually changes: an admission of that app succeeds here, or
the app is stopped or retired here, which is what happens when the leader
moves it away. Clearing it on retirement matters. A refusal left behind after
the move would make the leader move the app off this node again the next time
it placed it here, even with plenty of room.

The candidate 7 error message also read `gpus=4294967295`. That's
`u32::MAX`, which the node's budget holds as its GPU capacity because GPUs are
admitted by a separate check. It looked like a corrupt counter, so the message
now leaves GPUs out unless the app asks for some.

Fixing #967 turned up two side effects of the fix itself (#971). Neither lost
a replica: when no other node had room, the leader left the committed
placements where they were. But both did more work than the refusal asked for.

The first was in `keeps`. A refusal named an app, not a replica, so the leader
moved every placement of that app off the node, including the two `frontend`
replicas that were running happily there. One refused scale-up restarted the
healthy replicas beside it. Now the refusal carries the replicas the node
couldn't start, as `CapacityRefusal::ordinals` in the state report, and the
cache keeps a set of them per node and app:

```rust
pub fn record_capacity_refusal(&mut self, node_id: &NodeId, app_id: &AppId, ordinals: &[u32]) {
    self.capacity_refusals
        .entry((node_id.clone(), app_id.clone()))
        .or_default()
        .extend(ordinals.iter().copied());
}
```

`entry` looks a key up once and hands back a slot you can fill or change,
`or_default` puts an empty `BTreeSet` in the slot if the key wasn't there, and
`extend` adds every ordinal. `copied` turns the iterator's `&u32` references
into plain `u32` values, which is what the set holds; it only works for types
that are `Copy`, like integers. In Go you'd write the same thing as a map
lookup, a nil check and a loop.

Which ordinals does a node name? It depends on how far the admission got. A
scale-up names only the replicas it tried to add: the leader moves those, and
the running ones stay. A fresh deploy names its whole share, because nothing
of it runs. A rolling or blue-green replacement names its whole share too, even
though the old replicas still run: a rollout that can't start one replacement
rolls back, so none of the new spec's replicas can run on that node. Those
move, as they did before.

The second side effect was on the node. A deploy stores the new spec before it
starts anything, and the add-replicas path decides whether it applies by
comparing the stored spec with the wanted one. After a refused scale-up from
two replicas to three, the stored spec already said three, so the retry saw
no change in the count and rolled the app instead. A rolling deploy needs room
for each new replica beside the old one, so the retry asked for more capacity
than the scale-up that had just been refused. Now `add_replicas_in_place`
stores the previous spec again when the admission fails. Nothing started, so
the previous spec is still what the node runs, and the retry adds the same
replica in place.

That opened one more door. Once the leader moves the refused replica away, the
node's share is two replicas again, the very spec it now records, and an
identical spec has always meant "roll it". So `replicas_to_add_in_place` makes
one exception: the spec this node already runs, sent again while its refusal
stands, adds zero replicas and rolls nothing:

```rust
let (running, added) = match (replicas_added(previous, spec), spec.replicas) {
    (Some(grown), _) => grown,
    (None, Replicas::Fixed(count))
        if previous == spec && self.capacity_refusals.contains_key(&key) =>
    {
        (count, 0)
    }
    (None, _) => return None,
};
```

Matching on a tuple lets one `match` look at two values at once, and the `if`
after the second pattern is a match guard: that arm only matches when the
condition holds too. The zero-replica admission succeeds, which clears the
refusal, so it can't push a replica off this node the next time the leader
puts one here. Any other identical redeploy still rolls, as before. (In
0.2.2 this check became `share_change_in_place`, which also takes a replica
moving off or onto the node without rolling, and the exception lives on as
"an unchanged share while a refusal stands": Chapter 7 has the new version.)

The issue also said the leader logged `cannot place` on every pass while a
refusal stood with nowhere to go. That was the 0.2.0 scheduler. In 0.2.1 the
leader already records why an app is short in council state and logs only
when that changes (#702), and a test now checks that a standing refusal is
news once.

### Apps first

The 0.3.0 rehearsal found the case all of that still missed (#1967). Its jobs
soak runs a batch campaign beside a handful of apps and breaks things on a
schedule. After the quorum-loss step, every node's budget was full: the
campaign's executors held 1,424 to 1,432 MiB of the 1,438 MiB each node had to
give. For the whole ten-minute settle window, `redis` ran zero of its one
replica and `frontend` two of its three. The leader logged "no node that can
run it has room", and the node that did get `frontend`'s third replica said
`node capacity cannot admit cpu=100m mem=32Mi; available ... mem=14Mi`. It
cleared only when the next fault killed a Bun, and its executors with it.

Each piece was doing what we'd built it to do, again. Look at who could ask
the budget for room. A task attempt or an executor that doesn't fit calls
`acquire`, which joins a FIFO queue and waits. An idle executor (a warm
container kept for the next command, which retires after a second unused)
gives its room back early when `has_waiters` says someone is queued. An app
replica calls `try_acquire`, which answers at once and never queues, for the
reason we gave above: an app waiting behind attempts is the same outage,
slower. So an app could never be a waiter. And during a campaign the
executors never sit idle for a second: one command ends and the next is
already waiting for that executor. Whenever room did come free, the next
queued attempt took it.

The leader made it worse in two ways. Since #681 it counts what job work holds
as allocated, which is right while some other node has free room, and leaves
an app unplaced when none does. That's `redis`. And when a node refused a
replica, its placement reconciler backed off like any failed deploy: 5 s,
10 s, 20 s, and on up to five minutes. The soak saw 160 s between tries.

What do the others do? Kubernetes, Nomad and Slurm all pre-empt: they evict or
kill lower-priority work to make room, and Kubernetes notes that the freed
room can still go to someone else in the gap. Our FIFO was exactly that gap.
We wrote the options up in a plan before touching any code
(`docs/plans/archive/2026-11-16-plan-app-memory-priority.md`), and the maintainer
settled three questions in it: apps come first on every cluster, with no
setting; a node waits a minute for its jobs to make room; and the leader picks
the node with the most room after apps. The fix has three parts, and none of
them stops a running task.

**A refusal leaves a claim.** When `try_acquire_app` refuses an app, the
supervisor asks the budget what kind of refusal it is:

```rust
pub enum CapacityRefusalKind {
    Yielding,
    Full,
}

#[derive(Debug, Clone, Copy)]
struct Claim {
    resources: Resources,
    deadline: Instant,
}
```

`claim_for_app` takes the app's whole share on the node (every replica is
admitted at once, so a claim for one would just be refused again), and checks
it against the capacity left after other apps' leases and other apps' claims.
If it fits there, job work leaving would make room, so the app gets a `Claim`
and the refusal is `Yielding`. If it doesn't, nothing job work does will help,
and the refusal is `Full`. The budget keeps claims in a `HashMap<AppId, Claim>`
and the kind travels in `BunError::Capacity` to the agent and the reconciler.

While a claim is live, two rules change. `has_waiters` says yes when the free
room doesn't cover the claims, so idle executors retire, a busy one retires
when its command ends instead of going back to the warm pool, and the pool
hands out no warm executors. And job admission, both `acquire` and the
executor's immediate path, measures against what's free *after* the claims:

```rust
fn available_to(&mut self, now: Instant, except: Option<&AppId>) -> Resources {
    let claimed = self.claimed(now, except);
    self.capacity
        .saturating_sub(&self.used)
        .saturating_sub(&claimed)
}
```

`except` is how an app gets its own claim: `try_acquire_app` passes the app,
so it sees the room it claimed, while job work (and every other app) passes
`None` or itself and sees that room as taken. When an attempt finishes now,
the next queued one doesn't take its place if the app needs that room. The
node's offers to the grant loop use the same figure, so the leader stops
granting chunks into it too. And `has_waiters` compares the claims with the
free room, not with zero: once enough is free, the remaining executors stay
warm.

A yielding refusal isn't reported to the leader. That's the important one:
since #967, a reported refusal makes the leader move the replica, and here it
would move it away from room being freed for it. So `note_admission` records
only `Full` refusals, and an admission drops the claim. So does the app
leaving the node, through `withdraw_app_claim`.

**Claims run out.** A claim lasts `CLAIM_PATIENCE`, 60 s from the *first*
refusal; a second refusal updates the share but keeps the deadline. A quarantined
attempt stuck in the kernel never gives its room back, and an app the leader
has moved elsewhere never retries here, so something has to end the wait.
`claimed` drops lapsed claims as it sums the rest with `fold`, and puts their
apps on a five-minute `CLAIM_COOLDOWN`: their next refusal on this node is
`Full`, reported, and the leader moves them on. Without the cooldown, an app
whose room never comes back would hold a rolling minute's claim for ever.

Our first version had exactly that hole, and review caught it. Leaving the
node called the same `release_app_claim` as admission, which forgot the
cooldown along with the claim. But a full refusal *makes* the app leave: the
leader moves it, and the node retires it. So the cooldown was gone seconds
after it started, and the yield pass could put the replica straight back with
a fresh 60 s claim. Now there are two calls. `release_app_claim`, on
admission, forgets both; `withdraw_app_claim`, on leaving, drops only the
claim, and turns a lapsed claim into its cooldown first, in case nothing has
read the ledger since it ran out. The test,
`leaving_the_node_keeps_a_lapsed_claims_cooldown`, lets a claim lapse,
withdraws the app, and checks that it gets `Full` until the cooldown has
passed.

A lapsing claim isn't a release, though, so nothing notifies the attempts
waiting behind it. The wait in `acquire` gets a third branch that sleeps until
the next claim lapses:

```rust
let lapsed = async {
    match lapse {
        Some(until) => tokio::time::sleep_until(until).await,
        None => std::future::pending::<()>().await,
    }
};
tokio::select! { biased; () = cancel.cancelled() => return None, () = changed => {}, () = lapsed => {} }
```

`std::future::pending` is a future that never finishes, the async version of
"wait for ever", and `::<()>` (the turbofish again) says what it would have
returned, since nothing else tells the compiler. With no claim, that branch
can never win, and `select!` behaves exactly as before. The deadline is a
`tokio::time::Instant` rather than a `std::time::Instant`, because tokio's
clock is the one a test can pause.

**The leader gets a yield pass.** In `plan_pass`, after the scheduler places
what it can, a replica left over for `NoRoom` gets a second try with job
reservations counted as free:

```rust
let credited = scheduler.cluster.credit_job_reservations();
if !credited.is_empty() {
    let refusing = scheduler.cluster.sit_out_refusing_nodes(app_id);
    let mut rest = effective_spec.clone();
    rest.replicas = Replicas::Fixed(short.missing);
    let more = scheduler.place_app(app_id, &rest);
    scheduler.cluster.restore_readiness(refusing);
    // ... merge `more` into this app's placements
}
scheduler.cluster.restore_job_reservations(credited);
```

The cache keeps each node's job reservations beside its `allocated` total.
`credit_job_reservations` takes them off and returns exactly what it took, and
`restore_job_reservations` puts that back, so the next app in the same pass
sees each node as full as it really is, plus this app. With job work counted
as free, the usual scoring picks the node with the most room after apps,
which is the maintainer's second answer. A node that refused this app outright
sits the pass out: its claim lapsed or apps hold its room, so it has nothing
to give. Free room still wins: with an idle node in the cluster, the first
pass places the replica there and the second never runs, which is the #681
behaviour unchanged. The decision records its own rule,
`placement.jobs_yield_to_apps`, so `relish agent explain` can say why a
replica landed on a busy node.

**The retry comes sooner.** A refused deploy's `Error` event carries a status,
in the field #2157 added so a stream's failure can say what kind it is: 503
for a yielding refusal, 507 for a full one. The reconciler's `deploy_outcome`
turns them into `DeployWaitError::CapacityRefused` with the kind, and
`DeployBackoff::record_capacity_refusal` retries a yielding one every 5 s
(the claim's patience bounds how long) and backs a full one off to at most
30 s. Every other failure still backs off to five minutes: a broken image
doesn't get better by being redeployed more often.

What didn't we do? We didn't make apps queue in the budget. App admission runs
on the agent's loop, which must never wait, and the reconciler awaits each
deploy before the next, so one app waiting for memory would hold up every
other app's deploy on that node. We didn't stop running attempts either.
Pre-emption needs priorities, a grace time and a requeue that doesn't count
against `max_retries`, and it belongs with the priority work. "Yield at the
next boundary" gets the room back within one task's length without throwing
anyone's work away; a task that runs for hours still holds its room for hours,
and then the claim lapses and the leader looks elsewhere. And we didn't make
the leader ignore job reservations: that would put a replica on a node full of
long attempts while another sat idle, which is #681 all over again.

The tests follow the layers, and the plan listed them before the code. In
`execution_budget.rs`,
`a_released_job_lease_goes_to_the_claiming_app_not_the_queued_attempt` is the
soak's failure in miniature: an attempt waits in `acquire`, a job lease drops,
and the attempt stays queued while the app's retry gets the room.
`jobs_yield_only_while_claims_exceed_free_memory` checks that executors stop
retiring once a claim is covered.
`a_claim_lapses_after_its_patience_and_wakes_job_waiters`,
`a_lapsed_claim_puts_its_app_on_cooldown` and
`a_second_refusal_of_the_same_app_replaces_its_claim_and_keeps_the_deadline`
run on tokio's paused clock (`start_paused`), where `tokio::time::advance`
moves time forward a minute without waiting one. They poll the waiting future
by hand rather than `tokio::spawn` it: with the clock paused, time can jump
past a deadline before a spawned task has even run, and the test would be
checking a race instead of the budget. A proptest throws random sequences of app
admissions, refusals, job leases and releases at the budget and checks after
every step that no job admission lands in claimed room and that claims never
exceed what apps leave. On Linux the executor pool's
`a_node_offers_job_work_none_of_the_room_an_app_claims` checks the offers.
On the agent, `a_yielding_refusal_claims_room_and_is_not_reported_to_the_leader`
deploys a two-replica app onto a budget an attempt fills and checks the 503,
the claim for both replicas, an empty refusal report and the claim's release
on admission; the older `capacity_refusal_and_job_reservations_reach_the_state_snapshot`
now has another app hold half the node, so its refusal is a full one and
still reported. On the leader,
`with_every_node_full_of_jobs_an_app_is_placed_where_jobs_yield`,
`a_node_full_of_apps_is_still_no_room` and
`a_node_that_refused_the_app_sits_out_the_yield_pass` cover the yield pass,
and `deploy_outcome_tells_capacity_refusals_apart` and the three backoff tests
cover the reconciler. In the gated cluster suite,
`app_is_placed_while_job_work_fills_every_node` starts three nodes, fills all
of them with a campaign's attempts and places an app. Before the fix it
waited in "no node that can run it has room" until the test gave up. It stops
at placement: the cluster harness runs apps on the process runtime, which
can't enforce resource limits and so refuses an app with requests before it
gets to the budget. The agent test is where admission is proven.

### Rolling replacements come first too

"Apps first" covered every way an app replica lands on a node except one. The
soak coverage plan's third fast pass on 0.3.5 found it (#2699). Its job
campaign filled every node's budget from ten minutes in: 1,404 to 1,436 MiB of
1,438 MiB, nearly all of it executors. From then on, every rolling replacement
that landed on a full node failed straight away:

```text
RolloutFailed on rb-2ccb9c7e1d2e-3: node capacity cannot admit cpu=0m mem=16Mi;
available cpu=445m mem=10Mi; rolled back — old instances preserved
```

A 16 MiB replacement, rolled back, on a node whose room was all job work. The
soak's own rollouts got zero samples and five failures.

Can you see why, from the last section? A fresh placement goes through
`create_app_instances`, which asks `claim_for_app` what kind of refusal it is.
A rolling or blue-green replacement goes through `reserve_rolling_instance`,
which calls `Supervisor::reserve_execution`, and that one we'd left alone on
purpose. Its comment said so: "A rolling replacement that can't start rolls
back, so a refusal here is always a full one: it claims nothing." That was
true of the code around it. The deploy worker turned any refusal into an
abort, so a claim would only have held job work back for a rollout that had
already given up. We wrote the rule down instead of questioning it.

The fix has two halves. `reserve_execution` now does what fresh placement
does:

```rust
let Some(lease) = self.budget.try_acquire_app(app, resources) else {
    let available = self.budget.available();
    return Err(BunError::Capacity {
        requested: resources,
        available,
        kind: self.budget.claim_for_app(app, resources),
    });
};
```

`let ... else` is Rust's guard clause: if the pattern on the left doesn't
match (here, if `try_acquire_app` returned `None`), the `else` block runs, and
it must leave the function, so `lease` is always bound below it. The claim is
`resources`, one replacement's request, not the whole share: a rolling deploy
starts one replacement at a time, and the old replica it replaces is already
counted among the apps. So the claim asks job work for exactly what the next
step needs and nothing more.

The other half is in the deploy worker, which used to give up on the first
`Err`. `reserve_replacement` now asks again while the answer is `Yielding`:

```rust
let BunError::Capacity {
    kind: CapacityRefusalKind::Yielding,
    ..
} = error
else {
    return Err(/* the refusal, and why the wait ended if there was one */);
};
// ...cancellation check, one progress line...
tokio::time::sleep(YIELDING_ROOM_RETRY).await;
```

Every ask is an in-memory check on the agent's loop, so it asks every 500 ms
rather than every 5 s as the placement reconciler does: the rollout is
already waiting with someone watching it, and the claim keeps queued attempts
out of the room in the meantime. What bounds the loop? The claim itself. It lapses `CLAIM_PATIENCE` after the first refusal,
the next refusal is `Full` (the app is on cooldown), and the worker gives up
with that refusal plus "job work on this node did not give back the room
within 60s". The rollout then rolls back as it always did. A refusal that job
work leaving couldn't fix, because other apps hold the room, is `Full` on the
first ask and rolls back at once, also as before.

One case needed thought: a deploy cancelled mid-wait. Its claim would sit
there until it lapsed, and a lapsed claim puts the app on a five-minute
cooldown, so the operator's next rollout, the one they cancelled to make,
would be refused in full. So the worker holds the node's `ExecutionBudget`
too, an `Arc` clone like the one the executors share, and calls
`withdraw_app_claim` when it sees the cancellation. A claim withdrawn before
it lapses leaves no cooldown.

The leader's patience grew to match. `deploy_terminal_timeout` already gave
each replica a health wait, a drain and its stop hooks, twice over for a
rollback; it now adds `CLAIM_PATIENCE` to each, so a slow-yielding node isn't
taken for a stalled deploy.

Nothing about job work changes. The claim makes idle executors retire and busy
ones retire after their command, exactly as for a fresh placement, and no
running attempt is stopped. That's the answer to "does a task get lost or run
twice?": nothing is pre-empted, so nothing is requeued, and `max_retries`
never hears about it. `job_work_yielding_to_a_rolling_replacement_admits_every_attempt_once`
checks the queue side. A running attempt holds the room and a second attempt
waits behind it. The rollout claims the room; the running attempt ends; the
replacement, not the queued attempt, gets the room (if the attempt had taken
it, the replacement would wait out its claim and the test would fail on the
rollback). The queued attempt is then admitted exactly once, when the old
replica retires.

The other tests follow the issue. `a_rolling_replacement_on_a_node_full_of_job_work_waits_for_it_to_yield`
is the soak's failure in miniature: a replica of `web` and a running attempt
fill a node, and a roll to `web:v2` must finish, after claiming exactly 500m
and 64 MiB. Before the fix it rolled back at once. `a_rolling_replacement_with_no_job_work_to_yield_rolls_back_at_once`
puts another app where the attempt was and checks the old behaviour holds:
a full refusal, an immediate rollback, no wait and no claim. Two tests drive
the worker by hand, answering its ops themselves:
`a_replacement_job_work_never_makes_room_for_gives_up_with_the_reason` runs on
the paused clock and answers yielding, yielding, full, and
`a_cancelled_rollout_stops_waiting_for_job_work_and_drops_its_claim` checks
the claim goes and leaves no cooldown behind.

The issue had one loose end. The same soak refused a brand-new app,
`soak-secret-thief-ns`, with "RolloutFailed ... node capacity cannot admit
cpu=0m mem=4Mi". A first deploy is a fresh placement, and fresh placement
claims, so had a path slipped past `claim_for_app`? Tracing it said no. The
soak applied that app once, and it's meant to fail: it asks for a secret from
another namespace, so its start can't decrypt it. The failed start left the
replica owned by the node, and the placement reconciler's retry found it
there. A deploy that finds owned replicas rolls over them, so the retry went
down the rolling path, the one that refused in full. Every way a replica gets
room (fresh, added beside running ones, rolled or swapped blue-green) now
reaches `claim_for_app`. `a_retried_first_deploy_on_a_node_full_of_job_work_waits_for_it_to_yield`
pins down that route: a first start fails, job work takes all the room, and
the retry has to wait for it and finish rather than roll back.

The lesson is about comments that state rules. "Always a full one" was a
fact about the caller, written as if it were a fact about the world. When the
caller's rule changed in #1967, the comment didn't, and it took a soak to
notice.

### Retiring the batch engine from Chapter 12

[Chapter 12](12-squeezing-every-drop.md) wired a batch engine: a leader-side `BatchTracker`,
node-to-node `/v1/batch/run` dispatch, completion callbacks, a pull watcher as
a backstop, and `batch_state` in Raft with its `BatchRegister` reservations.
Then task arrays arrived, every job became a task array, and `relish batch`
moved to the common lifecycle. The old engine didn't go away. Leased test
applies still used it, so the tracker, the routes, the watcher and the agent's
own job ledger stayed live beside the "one job lifecycle" this release is
about.

Two ways to run a job are one too many. They don't just cost code: each one
has its own capacity view, its own failure modes and its own audit findings.
So 0.2.0 deletes the old one. The tracker, the two routes, the watcher,
`batch_state`, `BatchRegister` and the allocator are gone. The one thing worth
keeping was the id counter, because arrays, runs and manifests share one id
space so that `relish batch-status 12` names exactly one thing. That counter
is now a type of its own, `BatchIds`, and lives in `DesiredState` on its own.

The agent stopped running jobs altogether. Its job ledger, cron schedules,
batch executions and prerequisite runner existed for the node-local path; with
every job on the common lifecycle, a deploy that names a job is refused before
it touches a runtime. That removed about seventeen thousand lines, most of
them tests for states that can no longer happen, which is the cheapest kind of
bug fix there is.

The prerequisite claims went with them. A leased apply with jobs used to write
a claim to Raft, holding its manifest and the leadership term that admitted it,
until the jobs settled. A claim from an earlier term could never be released,
there could be at most 64, and each one reserved its jobs' resources on every
candidate node. A few leader changes during leased applies and capacity
quietly leaked away. We could have added `relish council release-claim` for an
operator to clear them. Instead leased applies now go through `JobApplyCommit`,
the same deployment record every other apply uses, which already survives
leader changes, so the claims, their state field and their four Raft request
types simply don't exist any more.

### Test leases for jobs

That left the leases themselves. `relish test`'s job cases hold a *job lease*,
and until now it lived only on the node that issued it, because that was the
node that would run the jobs. On the common lifecycle the leader admits the
jobs, so the leader has to be able to check the lease. With a council, a job
lease is now a Raft record like an application lease.

The ordering is what keeps cleanup honest. A leased job apply first writes
`TestLeaseJobs`, which attaches the jobs to the lease, and only then writes the
deployment. The state machine refuses a job in a test lease namespace unless an
active job lease owns it, so there's no way to create work a lease's cleanup
can't find. Cleanup cancels any unsettled deployment that owns a leased job and
forgets its definition, then waits until the leader has settled the cancelled
deployment before it removes the lease record. Standalone nodes keep the lease
in their own store and do the same through the node's task arrays.

An application lease, meanwhile, refuses jobs outright, and that caught out
the test runner itself. It chose the lease kind by group, so the two job cases
in the `process-workloads` group asked for an application lease and failed at
apply before a job ever ran (#742). Each catalogue case now declares its
`lease` (Chapter 15), and a qualification test runs the `process-workloads`
group against a real secure node, checking that both job cases pass and
confirm their cleanup. The refusal stays: a case that applies a job under the
wrong lease fails loudly rather than slipping through.

### The laptop that went to sleep

Once, on 2 November, the job catalogue's cron case timed out waiting for its
first firing, and the job's row had vanished from the listing altogether
(#1527). The apply had committed the definition, nothing in the case stops or
forgets a job, and three investigations read every path that drops a cron
definition without finding one that could have fired. Well over a hundred
stressed runs, at load up to twice the core count, never reproduced it.

The answer was in the Mac's power log, not the code. `pmset -g log` showed the
laptop going into idle sleep at 14:43:25, eleven seconds after the case
started, and waking at 14:52:03. Two clocks then disagreed. The case's 90 s
deadline is a `std::time::Instant`, and on macOS an `Instant` doesn't move
while the machine sleeps, so on waking the case still had most of its budget.
The lease's expiry is wall-clock time on the server, which did move: the lease
had run out minutes earlier. The leader's TTL reaper did exactly what it's for
and cleaned the lease up, forgetting its job's definition. The case kept
polling a listing with nothing in it until its deadline caught up.

You can't put a laptop to sleep from a test, but you can do to the lease what
the sleep did. Renewing the cron case's lease with a 1 s TTL, as its owner,
while the case waits reproduces the 2 November message word for word: `last
saw 0 row(s): []; last query error: None`.

Nothing in the product was wrong. A lease whose owner falls silent past its
expiry has to be reclaimed, and the server can't tell a sleeping laptop from a
crashed runner. What was wrong was that the failure blamed the product. So the
fix is two things. The test fixture that starts Bun now runs
`caffeinate -i -w <pid>` on macOS, which stops idle sleep for as long as that
Bun runs (a closed lid still sleeps). And the runner names the condition when
it happens anyway. It notes the wall-clock time alongside the `Instant` when a
case starts:

```rust
let start = Instant::now();
let wall_start = std::time::SystemTime::now();
```

`SystemTime` is the wall clock, and `elapsed()` on it returns a `Result`,
because the wall clock can be stepped backwards and then there's no sensible
answer. When a case doesn't pass and the wall clock ran more than 10 s ahead
of the monotonic one, `host_suspension_note` adds that to the reason: the host
slept or its clock was stepped, so the lease may have expired mid-case. The
job waits also say more when a job has no row at all: whether its definition
exists and has a `cron`, what its deployment's state is, and whether the
case's lease is active, being cleaned up, or gone. The leader's reaper used
to reclaim a lease without a word, so Bun's log had nothing to show either;
now it logs a line when it takes an expired lease. The next reader gets the
cause in the failure message, not three rounds of reading.

### Lessons

**Two schedulers sharing a ledger must share a view of it.** The budget was
correct, the scheduler was correct, and the cluster still left a replica
down. Whenever two decision-makers spend the same resource, ask what each of
them can see.

**Report the part the reader can't reconcile, not the total.** Summing
everything would have looked simpler and counted every app twice.

**When the new path lands, delete the old one.** The old batch engine survived
because one caller still used it, and it kept collecting findings for the
whole time it was alive. Moving that last caller was most of the work; the
deletion itself was the easy part.

**Know which clock each side keeps.** A deadline on one clock and an expiry
on another agree only while both run at the same rate. A sleeping laptop
stops one and not the other, and the flake that comes out of it looks like
the product losing work.

## Telling visitors what they can actually run

All of this lives on the development branch, while the one-line installer
still fetches 0.1.6. For a while the README listed `relish jobs` and
`relish run --batch` next to the install line, and the tour's last bullet sent
people to `relish bench --scenario jobs-shared-containers`. Follow it on a
fresh install and you got an unknown-subcommand error. The existing website
test couldn't see the problem: it parsed every advertised command with the CLI
built from the same checkout, which of course had them all.

So the check needs the *released* command line, not ours. We don't want
CI to download and run a binary, so `scripts/release/released_cli.py` does
that once per promotion: it walks the published `relish`'s own `-h` pages
and writes every command, positional and option (with its aliases and the
values clap lists) to `scripts/release/released-cli.tsv`. A tab-separated row
per fact keeps the diff readable when the next release adds a command.

`src/relish/released_cli.rs` reads it back and models just enough of clap to
judge a line. Parsing each row is a `match` on a slice:

```rust
let fields: Vec<&str> = line.split('\t').collect();
match fields.as_slice() {
    ["version", value] => version = Some(value.to_string()),
    ["command", path] => {
        commands.insert(path.to_string());
    }
    ["option", path, aliases, value, choices] => { /* … */ }
    _ => return Err(ReleasedCliError::Malformed { /* … */ }),
}
```

A *slice pattern* matches on length and contents at once: `["command", path]`
only fits a two-element slice whose first element is `"command"`, and binds
the second to `path`. In C you'd check `argc`, then `strcmp`, then index;
here the compiler won't let you read `path` from a row too short to have one.

`ReleasedCli::check` then walks a line's words the way clap would: descend
into a subcommand while one matches, look each `--flag` up on that command or
the root (clap repeats global options on every page, so the snapshot keeps
them once), check a value against the listed choices, and count positionals.
That last part catches the sneakiest case. 0.1.6's `batch` takes a manifest
path, so `relish batch submit jobs.toml` reads to it as the path `submit`
followed by a stray argument. That's a rejection, not a pass.

clap also lets short flags share one dash, so `relish exec -it web -- sh` is
`-i -t`. The checker missed that until 0.3.6's promotion, when the snapshot
first had an `exec` with `-i` and `-t` and still rejected `-it` as one
unknown option. A word like `-it` that isn't an option itself is now read
letter by letter: each letter must be an option, and only the last may take
a value, which is then the next word, as clap does.

Two tests use it. `every_advertised_command_exists_in_the_installed_release`
lets the tour use only released commands; everything else on the homepage,
in the README and in the tour chapter must carry "0.2.0, not in 0.1.6" in the
same paragraph or section. The README's generated command list adds that
label by itself, because `command_reference::render` now takes the snapshot.
And `the_tour_recording_matches_the_installer_version` reads the version that
`scripts/demo/tour.sh` writes into the recording's title, so the next
promotion can't skip the re-record the way 0.1.5 and 0.1.6 did. It caught
something on its first run, too: the new 0.3.0 card on the homepage said
`relish netboot`, a command no release has yet.

The payoff came at the promotion. Flipping `install.sh` to `v0.2.0` turned
every "0.2.0, not in 0.1.6" into an error, because a label naming the release
before the installed one is stale, and it failed the recording check until the
tour was re-recorded against the published 0.2.0. So the change that announced
the release also had to put jobs back into the tour: `relish batch submit
burger/jobs.toml`, `relish batch watch` and `relish jobs`, beside the burger
app. The step had sat behind a `--jobs` flag in `scripts/demo/tour.sh` while
the installer fetched a release without `batch`; now that the published
release has it, the flag is gone and every recording runs the step.

## What 0.2.0 doesn't do yet

An audit of the job path before the release
([#674](https://github.com/reliaburger/reliaburger/issues/674)) found gaps
that matter at a million tasks and barely show at a thousand. We closed them in
0.2.0 and folded each fix into its section above. The last one was disk:
every accepted task used to leave ledger entries, output and executor metadata
behind with nothing reclaiming them, which is what "Where the bytes went"
fixed.

What was left wasn't code. The 12-hour job qualification on three nodes
([#668](https://github.com/reliaburger/reliaburger/issues/668)) ran against
the eighth release candidate and accepted 4,600 jobs a second, four times the
hundred-million-a-day rate, through every fault
([record](../qualification/2026-10-17-v0.2.0-job-qualification.md)). It took two runs: the first found a socket leak in
the VM manager's port forwarder that let the kernel kill Bun, and the second's
failures were all the harness's own
([release log](../release-log.md#020-a-million-jobs)).

## Lessons

**Store the shape, not the instances.** A million tasks fit in a few hundred
bytes of request and one range pair of progress because nothing ever writes
down a task individually unless it did something unusual. Ranges, chunks and
one Raft entry per tick all follow from the same refusal: the
control plane's cost should grow with decisions, not with work.


**Reuse needs proof, not hope.** Every reuse bug in this chapter had the same
shape: a slot looked empty, so we reused it. An exit code isn't proof the
command's children are gone. An empty cgroup isn't proof the kernel has
forgotten it was killed. A missing directory record isn't proof nothing was
published. Positive retirement, acting only on a receipt or an observed empty
state, is slower to write and much faster to debug.

**Mocks can't see the kernel.** The `kill_seq` bug, the swap that let a
memory-limited command survive, the racing image mountpoint and the oversized
pipe all needed a real Linux node. Mocks were still the right tool for the
state machines around them. They just can't fail the way a kernel does.

**Reads shouldn't wait behind writes.** Twice, an inventory snapshot queued
behind a mutation's lock and starved a control loop. A lock that deliberately
outlives an abandoned caller is the right fence for changing authority, and the
wrong one for looking.

**Distinguish "pending" from "broken".** A recovery test failed because it
read a logical run as active while its retry was still waiting for a runtime
binding, then treated the `pending` instance with no PID as a running process
missing one. The waiter now waits through non-running states but still fails
at once if a known running process has no PID. We kept the cases separate, so
fixing the test couldn't hide the real missing-PID bug it was written to catch.

**"Couldn't start" isn't one thing.** A missing binary and a registry in the
middle of an election both stop a command before it runs, and for a while we
gave them the same name and the same fate. Ask whether the command could have
run, then whether a second try could go differently. When you can't tell, and
the command provably never ran, retry within the budget: that's cheap, and
failing for good isn't.

**Write the gate down before you run it.** Three documents had three
different "million-task gates", so no run could have passed all of them. One
written decision, with the measurements recorded rather than gated, turned an
argument into a schedule.

**Measure the thing you claim.** The most misleading numbers here weren't
wrong. They measured something else: unequal reservations, unequal counts,
receipt chunks bigger than the window, a no-op instead of real work. Writing
down what a number *doesn't* show turned out to be most of the work.

**A server feature no client uses isn't a feature.** The cluster had
idempotent admission for months, and the manual described it. Because `relish`
never sent the header, the protection existed only for people who wrote their
own HTTP clients. Test the contract from the command a person types, not from
the route it eventually reaches.

**Durable identity before durable work.** Replaying a lost admission must
return the original run, and a new leader mustn't revive a cron occurrence the
old one skipped. Both work because the identity (a request ID, a revision and
UTC minute) is committed in the same transaction as the run, before anything
executes. Get the identity right and retries become boring.
