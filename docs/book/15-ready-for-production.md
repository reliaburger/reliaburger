# Ready for Production

We had more than two thousand tests. One of the CI jobs still took ten minutes, a
three-node cluster occasionally contained two nodes, and a failed run left `sleep`
processes behind for GitHub to kill. That's a useful reminder: a test count isn't a quality
metric. It is, at best, an inventory.

This chapter is about making the inventory honest.

## What does a green test mean?

Consider this tempting pattern:

```rust
#[tokio::test]
async fn btrfs_snapshot_round_trips() {
    if std::env::var("RUN_BTRFS_TESTS").is_err() {
        return;
    }

    // The actual test.
}
```

`#[tokio::test]` is an *attribute macro*. An attribute is metadata written above an item;
the `tokio::test` macro transforms this asynchronous function into a normal Rust test with
a Tokio runtime. The function returns successfully when the variable is absent, so Cargo
prints a dot. Nothing involving Btrfs happened. Green, but useless.

Rust gives us two honest ways to express the distinction.

```rust
#[cfg(target_os = "linux")]
#[test]
fn linux_path_uses_mount_namespaces() {
    // ...
}

#[test]
#[ignore = "requires Linux root; run by make test-linux"]
fn btrfs_snapshot_round_trips() {
    assert!(nix::unistd::geteuid().is_root(), "this suite requires root");
    // ...
}
```

`#[cfg(...)]` is conditional compilation. On macOS the compiler doesn't build the first
function at all. This is the right answer when the types, system calls or feature simply do
not exist on that target. It is *compiled out*, not passed and not ignored.

`#[ignore]` keeps the second test in the test binary but excludes it from an ordinary run.
The reason appears in source, and `make test-linux` selects ignored tests explicitly. The
assertion is a preflight. If somebody asks for the privileged suite without providing root,
we fail with an explanation. We don't smile politely and do nothing.

These states need separate numbers:

- executed tests made their assertions;
- ignored tests compiled but belong to another named suite;
- platform-specific tests did not compile on this target;
- benchmarks measured performance and are not correctness tests.

Adding them together produces an impressive number with no stable meaning. So we stopped.

## One test, one promise

Some tests were duplicates of pure scheduler unit tests. Others checked that a GPU struct
field could be read after Rust had already type-checked the field access. An identity
"test" printed a demonstration without asserting production behaviour. Deleting those
tests reduced the headline and improved the suite.

That sounds backwards. It isn't.

A useful test protects a promise that a caller can observe. The new Relish black-box tests
run the compiled binary and inspect its exit status, standard output and standard error.
They prove, amongst other things, that `apply --dry-run` does not need an agent and that a
missing input file fails on stderr. Unit tests of Clap parsing still help, but they can't
prove that `main` maps an error to the right process exit code.

Names must describe that promise. A test called `health_check` used to deploy an app and
assert only that it appeared in status. Now the health tests wait for the relevant state
transition. A log-follow test used to treat a timeout as success. Now the expected line must
arrive before the bounded deadline. The GitOps webhook test had a subtler problem: it sent a
webhook for the initial commit, but the sync loop always processed that commit on startup.
The test passed even if webhooks were broken. The replacement waits for the initial sync,
creates a second commit while the timer is an hour away, sends the webhook, and observes the
new app. Same general shape. Completely different evidence.

## Stop sleeping and observe the event

This is a race disguised as patience:

```rust
start_three_nodes().await;
tokio::time::sleep(Duration::from_secs(3)).await;
assert_eq!(members().await.len(), 3);
```

Three seconds is wasteful on a fast machine and insufficient on a slow one. CI managed to
demonstrate both sides, which was considerate of it.

For mocks we can expose the event directly. Tokio provides several useful synchronisation
types:

- `Notify` wakes a task when an event occurs;
- `Barrier` releases a known number of tasks together;
- `watch` stores the latest value and wakes receivers when it changes;
- `mpsc` carries every message to one consumer;
- a semaphore represents a finite number of permits.

The mock Grill now blocks `create` on a semaphore. A test waits until the mock reports that
creation started, sends another command, proves the command loop still responds, and then
releases creation. No three-second guess. The proxy uses notifications to hold an HTTP
request open while it inspects drain state. TCP reporting waits for a watch value to change.
Council replication tests repeatedly inspect the replicated state with a 20 ms bounded
predicate rather than sleeping for half a second.

Why retain any timeouts? Because a missing event must eventually fail instead of hanging the
runner forever. A timeout is a safety boundary around an observation. A sleep is the
observation. That's the difference.

For pure clock-driven code, Tokio can do even better:

```rust
#[tokio::test(start_paused = true)]
async fn retry_happens_after_backoff() {
    let task = tokio::spawn(run_retry_loop());
    tokio::time::advance(Duration::from_secs(30)).await;
    assert_eq!(attempts(), 2);
    task.abort();
}
```

The paused clock advances logical time without waiting for the wall clock. This works only
when every relevant operation uses Tokio time. Process exits, TCP stacks and Raft elections
involve the real world, so their acceptance tests keep real deadlines in `make test-slow` or
the cluster suite. We haven't weakened those assertions merely to make the quick suite look
quick.

### Waiting out a timeout is still sleeping

A sleep hides in plenty of tests that never call `sleep`. When we sorted the portable suite
by duration, nineteen tests took an exact multiple of five seconds: 231 seconds between them,
spent proving that a stalled peer, an ignored SIGTERM or a silent socket hits its deadline.
The assertion was right. The wait was the production deadline, served in full, every run.

We used three tools, and choosing between them is the interesting part.

**Pause the clock, when every deadline in play is a Tokio timer.** A registry route that must
answer 408 to a body that never arrives, a cluster status request to a member that accepts
the connection and says nothing, a compatibility probe of a binary that sleeps forever: in
each, the only thing that can end the wait is a `tokio::time::timeout`. Calling
`tokio::time::pause()` just before the request makes Tokio jump straight to the next timer
whenever the runtime has nothing else to do. The outer guard in the test is a later timer, so
a missing deadline still fails instead of passing. We call `pause()` mid-test rather than
using `start_paused`, after the fixtures are up, and only where nothing in flight needs real
time to make progress. Paused time treats "waiting on a socket" as idle, so a test whose
server must genuinely answer first can't use it: the clock would expire the request before
the reply arrived, and the test would pass for the wrong reason.

**Inject the deadline, when real time is involved.** The agent's ten-second stop grace, the
placement reconciler's I/O deadline, the registry forwarder's proposal deadline, the Apple CLI
inspection bound and the renewal worker's retry pause are all now fields with the production
value as their default. Tests whose peer stalls *permanently* set a short one:

```rust
pub fn set_stop_grace(&mut self, grace: std::time::Duration) {
    self.stop_grace = grace;
}
```

It's a setter, not a global and not an environment variable, so one test's short grace can't
leak into another running in the same process. The rule we held to: shorten a deadline only
when the thing it bounds never happens in the test. A runtime that ignores SIGTERM for the
whole test proves escalation just as well after 200 milliseconds as after ten seconds. The
`relish wtf --watch` refresh became a real `--interval` flag rather than a test-only knob,
since an operator watching an incident wants a faster refresh too.

**Observe the end of the work, when proving that something didn't happen.** The hardest four
checked that a cancelled process-owner mutation can't touch the generation that replaced it.
Dropping the caller's future doesn't cancel a `spawn_blocking` closure that's already queued,
which is the whole point of the test, so the old version watched the owner record for twenty
seconds. A shorter window would have let a slow regression pass silently. Instead, the process
control layer now counts its blocking operations, and the count lives inside the closure:

```rust
struct InFlight(Arc<AtomicUsize>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

let in_flight = InFlight::enter(&self.in_flight);
tokio::task::spawn_blocking(move || {
    let _in_flight = in_flight;
    operation(this, id)
})
```

`Arc<AtomicUsize>` is a reference-counted pointer to an integer that several threads can
update without a lock; `fetch_add` and `fetch_sub` are atomic increments and decrements.
`impl Drop` is Rust's destructor hook, the same idea as a C++ destructor or Go's `defer`
attached to a value instead of a function. The `move` closure takes ownership of the guard,
so it's dropped when the closure finishes, not when the caller stops waiting. The leading
underscore in `_in_flight` keeps the binding alive to the end of the closure; a bare `_`
would drop it immediately. When the count reaches zero, nothing queued can still change the
record, so the test checks it at once. We confirmed it still bites by reintroducing the old
bug: the start, stop and kill variants each failed within half a second.

Not everything in the slow list was a timeout. Most of the API authorisation tests spent
their time in Argon2id, which is slow by design and much slower again without optimisation. Cargo lets one
crate be optimised inside an otherwise debug build, and we already did that for SHA-256, so
`argon2` and `blake2` joined it. The slowest of those tests fell from nearly nine seconds to
a third of a second. (In 0.2.1 tokens moved to SHA-256 and the `argon2` crate left the
build altogether, override and all: see Chapter 4.) One test unpacked 65,537 empty files to prove the entry cap; the cap
counts entries, not files, so the same directory repeated 65,537 times proves the same limit
without half a minute of file creation.

A few stayed slow on purpose. Two job tests wait four seconds to prove no spurious retry
follows a success, and the retry backoff they cross runs on `std::time::Instant`, which no
paused clock can move. The rollout ownership tests are bounded by the two-second force-kill
confirmation, which has its own configuration work ahead of it.

## A harness owns what it starts

Spawning a task transfers ownership of its captured values into that task. Tokio returns a
`JoinHandle`, which represents ownership of the running computation. Dropping the handle
detaches the task; it does not stop it. The same idea applies to `std::process::Child`.

Our old harnesses often kept a cancellation token but discarded the join handle:

```rust
tokio::spawn(async move { agent.run().await });
```

If an assertion panicked, background work and ProcessGrill children could outlive the test.
The primary harness now stores the handles. Its `Drop` implementation cancels the tasks,
waits for a bounded grace period so the agent can stop its children, then aborts only if
shutdown did not complete. Reporting tests join listeners, aggregators and workers on both
success and failure paths. Ports come from binding `127.0.0.1:0`, which asks the operating
system for an unused port, and every filesystem fixture lives in a temporary directory.

Production code had the same blind spot, one level down. GitOps ran `git` with
`Command::output()` inside `spawn_blocking`, so a stuck remote held the only sync loop, and
shutdown waited with it (B19, Chapter 7). A timeout around the task would have freed the loop
and left `git` running. The fix gives each child an owner that can end it: its own session and
process group, a deadline, the shutdown token, and a group kill and reap however it finishes.
The tests prove the ending, not the waiting. A fetch pointed at an upload-pack that never
answers must fail inside its budget, the sleeping descendant it left must be gone, and the
next fetch must work. Cancelling shutdown during that fetch must finish the loop's
`JoinHandle` within five seconds.

This matters more with nextest. Cargo's built-in runner executes the tests in one test binary
in a process. Nextest runs each test in its own process and schedules tests from different
binaries concurrently. Isolation exposes assumptions about global ports, shared paths and
orphan processes very quickly. Good. Those assumptions were bugs waiting for a second
worktree.

The nextest configuration defines small serial resource groups for host networking,
clusters, upgrades and child-process-heavy tests. It also records JUnit output, reports slow
tests and terminates a hung test after a bounded interval. Retries are zero. Automatically
rerunning a flaky distributed test makes the dashboard greener while preserving the race.
We're trying to remove the race.

Per-test processes also let us cut the build down. Cargo compiles every file directly under
`tests/` as its own crate, and each one links the entire `reliaburger` library, so 77 test
binaries meant 77 links and about 9 GB of debug executables. The small, ungated files now
live as modules of one `tests/suite/` binary, and only the suites a Makefile target or a
nextest group picks out by `binary(...)` keep a binary of their own.

## Alive isn't ready

An HTTP listener can answer while the agent command loop is dead. It can also answer while
DNS, Raft or the registry has fallen over. Returning `{"status":"ok"}` in those cases tells
the truth about the process and lies about the node. Those are two different questions, so
we now give them two different endpoints.

`GET /v1/health` remains the public liveness probe. If it answers, a process manager knows
the binary is alive and accepting HTTP. Authenticated callers use `/v1/readiness` for the
stronger claim. It returns 200 only when every critical subsystem is `Ready`, and 503 with
the evidence when any of them is still `Starting`, has become `Degraded`, or has `Stopped`.
Each record includes when its state changed and the latest error and error time. No more
searching the logs to discover that a green node lost half its control plane.
The combined capability report names the node and gives the snapshot a 15-second expiry;
after that, a diagnostic must call the state unknown rather than replaying an old green.

The four states are a Rust `enum`:

```rust
pub enum SubsystemState {
    Starting,
    Ready,
    Degraded,
    Stopped,
}
```

An enum is better than four booleans because only one variant can exist at a time, and a
`match` must consider every variant. The tracker sits behind an `Arc<RwLock<_>>`. `Arc`
gives the API, agent and task wrappers shared ownership; Tokio's asynchronous `RwLock`
allows concurrent readers while serialising a transition. We copy a snapshot out before
returning it, so a slow HTTP client never holds the lock.

Readiness also travels to the leader in its own reporting message. Why another message?
It carries its own expiry, so a fresh state report can't keep a dead subsystem looking alive.
The leader treats a missing or expired readiness report as unready. No optimistic guessing.

There is one more trap here: “supervise” doesn't automatically mean “restart”. A gossip
task owns a UDP socket. A report worker owns the receiving end of a channel. Starting a
second copy may fail to bind, steal messages or leave two authorities alive. Those owners
never auto-restart. Bun records their death and fences scheduling.

One of them is too important to merely record. The agent loop is what probes, restarts,
retires and deploys every workload on the node. When it panicked, `spawn_owned` caught it
and marked `agent` degraded, and Bun carried on: the API answered from its last snapshot,
nothing supervised the apps any more, and `systemctl status bun` said active, so nothing
restarted it either (#2379). A fresh Bun, though, adopts the running workloads in seconds.
So the loop is spawned with `spawn_fatal_owned`, which records the degradation the same way,
then writes the reason into an `OwnerFailure` and cancels the shutdown token. `main` winds
down as for a signal and returns that reason as an error, so Bun exits non-zero and the
service manager starts it again, the way the council's Raft core watchdog already did.
`OwnerFailure` is an `Arc<std::sync::OnceLock<String>>`: a cell that can be written once and
read by anyone, so the first owner to fail names the cause and a second can't overwrite it.

The security-state refresher is different. Its factory owns only cloneable handles and can
recreate its timer from scratch, so Bun may reconstruct it. Even then the policy names a
maximum retry count, a delay, a recovery window and a shutdown deadline. The factory takes
a child cancellation token for each attempt. Rust's ownership rules help us state the real
question: can this closure build a completely new owner without borrowing the dead one? If
the answer isn't obviously yes, we don't restart it.

Spawning a task doesn't mean it has bound its socket or loaded its state, yet the first supervisor marked every owner `Ready` the moment it spawned it. Now each owner receives a signal and fires it itself, once its resources are in hand:

```rust
pub struct ReadySignal(tokio::sync::oneshot::Sender<()>);

impl ReadySignal {
    /// Publish resource readiness. A retired owner's acknowledgement is ignored.
    pub fn ready(self) {
        let _ = self.0.send(());
    }
}
```

`ReadySignal` is a *tuple struct*: a struct whose single field has no name and is reached as `self.0`. It wraps the sending half of a `oneshot` channel. `ready` takes `self` by value rather than `&self`, so calling it consumes the signal and the compiler won't let an owner report ready twice. A restarted owner gets a brand-new channel, so a slow signal from the attempt that just died can't mark its replacement ready. `let _ =` deliberately discards the send result: if the supervisor has already moved on, nobody is listening, and that's fine.

Wiring this up produced a proper async deadlock, without any thread holding a lock forever. The supervisor drives the owner's future itself, in a `tokio::select!` alongside the ready signal. When the signal won, the supervisor ran that branch's body, which awaited a write to the readiness tracker. Meanwhile the owner was itself queued for the same tracker, first in line, and a future only makes progress while someone polls it. The supervisor *was* that someone, and it was busy awaiting inside a branch body, which doesn't keep polling the other branches. Nobody moved. The fix makes publishing readiness another future inside the `select!`, so the owner keeps getting polled while the supervisor waits. It's worth remembering: in `select!`, code in a branch body runs alone.

The scheduler consumes the same evidence under an independent receive-time lease. A fresh
metrics report can't keep stale readiness alive, and a leader change starts with no inherited
lease. Until the node proves every critical owner again, it receives no new work. Briefly
under-scheduling is inconvenient. Scheduling onto a node whose control plane is half dead is
worse.

Readiness isn't the whole capability story. Pickle can have a healthy TCP listener and still
be useless to peers, or have enough members for two copies while one layer has only one. Its
capability record therefore reports both inputs and outcomes: the actual `SocketAddr`, TLS
and P2P state, target copy count, active members and under-replicated layers. The listener is
an `Option<SocketAddr>` because an unbound registry has no honest address; `None` says that
directly instead of smuggling absence through `0.0.0.0:0`.

In cluster mode the default loopback setting derives the gossip-advertised IP. An explicit
bind must be that IP or a wildcard. Otherwise Bun refuses to start. This is a useful pattern
for configuration defaults: a safe standalone default can become a derived cluster value,
but it must never survive into a mode where its guarantee is false.

Identity evidence needs the same discipline. `[cluster].name` is the SPIFFE
trust domain for app, job and build-signer certificates. Generated configs now
persist it and Bun rejects malformed domains at startup. The acceptance test
uses a non-default name, signs a real workload CSR with that cluster's Workload
CA, validates the chain and checks the URI SAN. A string-format assertion alone
would have missed the original wiring bug.

## Correctness is not a benchmark

One test transferred 100 MB over the P2P path and asserted that it finished in under five
seconds. On what CPU? With what filesystem load? Was the debug build warm? The test answered
none of those questions, but it could block a patch because somebody else's runner was
busy.

The correctness replacement uses several small, deterministic layers and asserts that every
layer arrives through parallel fetches. Criterion owns the performance question. Criterion
runs a function repeatedly, warms it up, samples its distribution and stores results under
`target/criterion`. The fast and large gossip benchmarks now share one seeded simulation.
Setup and convergence are timed separately, and failure to converge is an error rather than
a magic duration.

The 10,000-member check asks a different question. Can one real Mustard node hold the full
membership table, ingest it through fixed-size protocol messages, choose a peer and
disseminate every update in bounded batches? Running 10,000 complete nodes in one process
creates 100 million membership records. That's a single-machine stress test masquerading as
a distributed-systems result (and it didn't finish inside 90 minutes). Full convergence
remains covered through 1,000 real in-memory nodes; the 10k tier checks the per-node scale
invariant honestly.

We upload the data in CI but don't enforce a percentage regression yet. Hosted runners are
noisy. Once the measurements settle on comparable hardware, a threshold will mean
something. Until then it would be another confident number with weak evidence. We've had
enough of those.

## Numbers a user would feel

So a unit test has no business asserting a duration. The soak is different. It runs for
hours on one known rig, with the same three VMs, the same workloads and the same fault
schedule every time. That's exactly where a latency means something, and for a long time we
didn't look at one. The soak failed on an agent-loop turn over a second, on 30 seconds
without a leader, on a job rate below target. All internal. Nobody using Reliaburger has
ever felt a loop turn. They feel `relish status` taking three seconds, or an app that takes
a minute to come back after a deploy.

Kubernetes answers this with published service-level objectives (API call p99 at most a
second, pod start-up p99 at most five) and measures every release against them with
ClusterLoader2. We didn't want the tooling, but the idea fits the soak we already had
([#1400](https://github.com/reliaburger/reliaburger/issues/1400)). Every soak tier now
measures five latencies, outside fault windows only, and every record gets a table of their
p99s.

Which of them should fail a release? The honest answer was "only the ones we've measured".
One had history: the job campaign has kept a histogram of task start lag since 0.2.0, and
ten records said its p99 was 2 to 8 ms at the calibration load and 32 to 64 ms at the job
qualification's target load. So that one is gated, at 256 ms: four times the worst we'd
seen, and still a quarter of the September plan's one-second target. The other four (API
reads, API writes, an app start and a rolling update) had never been timed. We could have
picked Kubernetes's numbers and gated on them at once. But a threshold nobody has checked
against a real run is a guess, and a guess that fails a release on its first night teaches
everyone to ignore it. Those four start in record-only mode, with provisional thresholds,
until the first 0.2.4 fast and final records show where they actually sit.

"Outside fault windows only" was true of four of the five at first, and review caught the
fifth ([#1438](https://github.com/reliaburger/reliaburger/issues/1438)). The API reads skip
any check that runs inside a fault window, but the job start lag came from the campaign's
histogram, summed over every run that drained, including runs that lived through a leader
kill. A p99 is exactly the statistic a few slow recoveries move, so the one gated SLO could
fail a tier for something the faults were meant to cause, while the record claimed it
measured a quiet cluster. The fix keeps both numbers. Each step of the job campaign knows
whether a fault window is open, and marks every run active at that moment. When a run
drains, its start lag goes into the M8 buckets either way, and into a second, quiet set only
if it was never marked. The SLO reads the quiet set.

That fix went too far in the fast tiers, and the 0.2.4 candidate found it
([#1485](https://github.com/reliaburger/reliaburger/issues/1485)). A fast tier's faults come
back to back, so out of 15.7 million job tasks only 20 ran in runs that missed every fault
window. The p99 of 20 samples is simply the largest, and 4 of those 20 took between one and
two seconds, so both fast tiers failed on a number that was really one slow task. Now the
gate wants at least 1,000 quiet samples before it judges the p99. A fast tier with fewer
records the value and says it had too few to judge. A final has a quiet tail of more than two
hours with the job campaign at full load, so it can't run short, and if it does, it fails.

Measuring them cost almost nothing, because the harness was already doing the work. Every
light check talks to each node's API, so it now times two of the reads `relish` makes. For
the writes, the app start and the rollout, the harness gives itself an app of its own,
`soak-slo`: an idle BusyBox `httpd` with a health check on every node. Twice a cycle, when
no fault is running, it bumps the app's generation and applies. The `relish apply` call is a
write. Each node's deploy history then gets a new entry, with a start and a completion on
that node's own clock, so the app start never mixes the host's clock with a guest's. And the
time until every node has one is the rolling update. Why a new app rather than rolling one
we had? `soak-identity` was the only multi-instance soak app, and rolling it every half hour
would have changed its certificate serials, which is exactly what the identity-rotation gate
counts. A rollout would have hidden a rotation that had stopped.

That apply sends the apps and nothing else. The soak's workload file carries policies, and
once the features came, a feature could bring a job too: `observe` has a cron job that fails
on purpose. The API refuses policies and jobs in one manifest, so the fourth fast pass's ten
rollouts all failed before they started, and the record had no app start or rolling update
to judge. The other applies already split the policies into their own manifest; this one
now leaves both out. The policies are in force and haven't changed, a job applied again
would run again, and `relish apply` removes nothing a manifest leaves out. A test builds
every apply's manifest with all the real features in and checks that none holds both.

The app start number was wrong for a while, and the harness wasn't to blame. Every record
from 0.2.4 to 0.2.8 shows an app start p99 of 1 ms, because each node wrote its history
entry's start and completion with the same clock read at the end of the deploy
([#1640](https://github.com/reliaburger/reliaburger/issues/1640), and Chapter 7 has the
fix). Those records measured the gap between two consecutive calls to
`SystemTime::now()`, not an app start, so read their app start column as "not measured".
Gating it on those records would have set a threshold on a number that can't move, so app
start waits for records with real starts in them before
[#1405](https://github.com/reliaburger/reliaburger/issues/1405) sets its gate.

The samples go into a bucketed histogram rather than a list, so a 24-hour run keeps a few
kilobytes of state, and each p99 is a bucket's upper bound. We put every threshold on a
bucket bound for the same reason we picked 256 ms: the record's number is then exactly the
one the gate compared. `soak_slo.py trend` lists every record's values side by side, which
is the closest we'll come to a dashboard for now.

Three releases of records later, that listing set the gates
([#1405](https://github.com/reliaburger/reliaburger/issues/1405)). The API read, the API write
and the rolling update are now gated at two buckets above the worst fast or final value: 3 s,
3 s and 100 s. The same listing showed something else, which a dashboard would have shown
at a glance. App start was 1 ms in every record, on machines that take seconds to start a
container. "A start and a completion on that node's own clock" turned out to be one clock
reading taken twice: every deploy-history writer filled both fields with `SystemTime::now()`
as it wrote the entry ([#1640](https://github.com/reliaburger/reliaburger/issues/1640)). A
number that never moves deserves suspicion. App start stayed record only until its
timestamps meant something.

They did from the 0.3.0 rehearsal, the first soaks on builds with the fix
([#1913](https://github.com/reliaburger/reliaburger/issues/1913)). Its seven records hold 186
starts, from 2.6 s to 11.1 s, with medians of about 5 s. Before trusting them we checked a
few against the raw deploy history the harness keeps in its evidence: each start was a few
seconds from `created_at` to `completed_at`, and the three nodes' entries followed one
another through the rollout, as a rolling update should. The job tiers are a second or two
slower than the V02 tiers, because the job campaign is busy on the same CPUs. The worst p99
was the 15 s bucket, in the jobs tiers, so by the same two-bucket rule App start is gated
at 30 s. That's six times Kubernetes's 5 s, but it isn't the same measurement: theirs
leaves out the image pull and stops at "running", while ours waits for the health check,
on three small VMs sharing one laptop. Now all five latencies can fail a release.

### The soak's own blind spot

The power-cut endurance work ([#2067](https://github.com/reliaburger/reliaburger/issues/2067))
borrowed the soak's volume writer, and in doing so found that the soak's data-loss check
couldn't see most losses. The writer appends 1, 2, 3, ... to `/data/seq`, `sync`s, and only
then logs `ACK n`. Every five minutes the soak checks that the file runs 1..N with N at
least the highest `ACK` it has seen. Now suppose a power cut loses lines 901 to 1000. The
writer comes back, drops a torn last line, finds 900 and appends 901, 902, ... at ten a
second. A minute later the file runs unbroken past 1000, and the check passes. It can only
fail for a loss bigger than the writes made between the cut and the next look, and a
settle takes minutes. The Redis counter had the same hole: the client just counts on.

The fix looks at the restart instead of the state long after it, the way the endurance
harness does. Each writer start appends the number it resumed from to `/data/resumes` and
syncs it before its first `ACK`; each Redis client start pushes the counter it found onto
the list `soak:starts` before its first `INCR`. The checker then holds every start to the
highest value acknowledged before it. "Before it" needs care, because the checks run every
30 seconds and a start can land between any two reads. Each check reads the log tails first
and the records second, so any start the records don't show yet came after every `ACK` in
those tails. The harness takes one more look just before each power cut, so the bar is the
last `ACK` before the cut, not the last check's. A cut of the writer's node must also be
followed by a new start, or the check proved nothing. The settle checks don't wait for the
writer, so it gets two minutes after the fault window closes to record one. And the records
are read with `relish exec`, so whatever the command prints is what the checker gets: Redis
replaying its append-only file after a power cut answers `LOADING Redis is loading the
dataset in memory` with exit status 0. A record with any line that isn't a number (or, for
regressions, two) is a warning that judges nothing, never a loss.

The soak has one case the endurance run doesn't. Its Redis client usually runs on another
node from Redis, so a cut of Redis's node loses writes under a client that never restarts.
So the client remembers its last answer, and when an `INCR` answers no more than the one
before, it pushes both numbers onto `soak:regressions`. Redis is back by then, so that push
is durable, and any entry fails the soak. The unit test that matters is the scenario above:
a file whole to 1,500, `ACK 1000` before the cut and a resume point of 900. The old check
passes it and the new one fails it, both in the same test.

The log-order checks judge what `relish logs --tail 20` shows, and the view can
be partial. A query fans out to every live member, and a member that doesn't
answer, or that the API node doesn't count as live, gets a line of its own:
`warning: no logs from node rb-…-2: not in the membership table`. In the 0.3.6
gate's final, node 2 was under I/O pressure, gossip held it suspect for a few
seconds after a fault settled, and node 1's fan-out skipped it
([#2926](https://github.com/reliaburger/reliaburger/issues/2926)). The Redis
client runs on node 2, so the tail was the last twenty lines of its previous run,
35 minutes old and still in node 1's store, ending at 13377 against a baseline of
15179. Thirty seconds later the view was whole again at 15212. Nothing was lost,
and the answer had said so on its first line, which the checker didn't read.
Now it does. A tail that names a node it has no logs from is treated like one
inside a fault window: ending below the baseline is `info`, the baseline stays
where it was, and the next complete view is judged against it. A node that stays
out of the fan-out for more than five minutes (`PARTIAL_LOG_VIEW_GRACE`) fails as
before, and lines going backwards within one run fail whatever the warning says.

The same work found a second bug in the harness. `with_timeout` bounded each `limactl`
and `relish` call with `perl -e 'alarm shift; exec @ARGV'`: arm a timer, then replace perl
with the command, so `SIGALRM` lands on the command itself. A C program dies of it, since
that's the default action. Go's runtime catches every signal and turns `SIGALRM` into
nothing unless the program asked for it, and `limactl` is a Go program, so a
`limactl shell` into a guest that went away hung for good. The new helper forks instead.
The child calls `setpgrp` to lead its own process group, then `exec`s the command; the
parent waits, and when the alarm fires it sends `SIGKILL` to the negative pid, which means
the whole group. That takes the `ssh` that `limactl` started too, which would otherwise
hold the caller's pipe open. A process group that isn't the terminal's foreground group
stops if it reads the terminal, so the child swaps a terminal standard input for
`/dev/null`; a piped one still gets through, which `gsh_in` needs to hand the guest its
script. The test runs a shell that ignores `SIGALRM` and `SIGTERM` and leaves a grandchild
holding standard output, and expects status 124 within the deadline.

The 0.3.6 gate's 8-hour final turned up a third, in how a snapshot is taken
([#2925](https://github.com/reliaburger/reliaburger/issues/2925)). The leak check
compares each node's kernel inventory (runc containers, network namespaces,
leases, veths, cgroups) with the instances the cluster says that node runs, and a
container nobody owns is a leak. But the two reads aren't atomic. `collect` read
the instance list once, then walked the nodes one by one, and node 2's inventory
landed ten seconds later. An autoscale burn placed a new replica on node 2 in
between: the inventory saw its container, the list didn't, and five leak
findings came out of one healthy instance. The race only runs one way. An
instance retired between the reads takes its resources with it, and one placed
between them always trips the check. So `collect` reads the list again after the
inventories, and `leak_findings` takes an owner from either list and the cgroup
allowance from the longer one. A container whose owner is in neither list
still fails, which is the case a leak actually is. We didn't open a fault window
over the burn instead: that would turn a real scale-down leak into `info`.

The 0.4.1 rehearsals found a fourth, in the same function
([#3210](https://github.com/reliaburger/reliaburger/issues/3210)). Containers,
namespaces and leases were matched to instances by name, but veths were only
counted: the baseline's veths, plus one for each instance the node had gained
since. That sum assumes every instance owns one veth. The soak had just gained a
host `script` app, which runs in the host's network and owns none. A power-off
moved it off node 3, the node had one instance fewer, the allowance fell by
one, and the node read "15 present, at most 14 expected" at every settle for the
rest of the run. Every veth on it belonged to a live instance. Counting was a
shortcut we didn't need: Bun names an instance's host-side veth after the
instance (`host_veth_name`), and the soak already had the same hash in Python
for job executors. So a veth is now a leak when its name belongs to no
instance on the node, and the baseline excuses an instance's veth only while
that instance is still there.

A harness bug found halfway through a soak leaves a run that failed for no
fault of the product. Before 1.0 such a run counts as passed, but only once
its snapshots have gone through the fixed checker
([the rule](../releasing.md#staging-a-candidate)). `sustained_check.py
replay-leaks EVIDENCE` does that for the leak checks: it reads the baseline the
run recorded and each kept snapshot, prints every leak failure the run
recorded beside what the checker finds there now, and writes nothing into the
evidence. It exits 1 while a recorded failure is still a failure.

### One feature, one set of files

By December 2026 the soak proved the cluster stayed up, kept its data and renewed its
certificates. It said nothing about most of what the cluster can *do*. Forty-odd rows in
`docs/features.toml` sat at Beta for one reason: nothing in the release gate touched them.
Sidecars, egress allowlists, secret rotation, blue-green deploys, WebSockets. The plan to
fix that (the soak coverage plan, [#2646](https://github.com/reliaburger/reliaburger/issues/2646)) splits the work into a
dozen pull requests for agents working in parallel, and almost every one of them wanted to
edit the same three files: the harness, the checker and the workload manifest. Eight PRs
rewriting one 2,400-line Bash script at once is a week of merge conflicts.

So the first PR changes nothing the gate checks. It gives every feature its own files, all
under `scripts/release`:

- `sustained/features/NAME.toml`: the feature's apps, namespaces and
  policies. The harness appends them, in name order, after `soak-workloads.toml` every time
  it applies the workloads, and the existing split sends `[policy.*]` tables to the policy
  manifest.
- `sustained/features/NAME.sh`: hooks. The harness calls
  `feature_NAME_configure NODE` while it writes each `node.toml`, `feature_NAME_want` and
  `feature_NAME_applied` around the first deploy, `feature_NAME_cycle INDEX` in a slot at
  the end of each cycle, `feature_NAME_collect DIR KIND` at every settle and heavy check,
  and `feature_NAME_finish` once at the end. Each is optional.
- `soak_features/NAME.py`: the checker's side. `findings` judges each
  snapshot, `required` adds items to the execution inventory, and `gates` adds rows to a new
  record section, "Feature coverage (gated)".

There's no list of features anywhere. The directories are the list: a name becomes a
feature by having a file, and `feature_names` sorts and checks the names, since each one
ends up inside a shell function name and a Python module name. We thought about an
environment variable to point the harness at another features directory, for the tests.
We didn't add one: a gate that a stray variable can reconfigure is a gate you have to
audit before you trust its record. The tests copy `scripts/release` into a temporary
directory and drop a test feature in there instead.

The `configure` hook shows a Bash habit worth knowing. Bash variables are dynamically
scoped: a function sees the `local` variables of whoever called it. So the harness keeps
its `node.toml` settings in a `local settings=(...)` array, calls each feature's hook, and
the hook just writes `settings+=('section.key=value')`. No return values, no temporary
files. The setup's wait for running instances works the same way: the counts it used to
hard-code in a Python dictionary are now a `want` array that `feature_NAME_want` appends
`APP=COUNT` to. It's convenient, and it's also why every hook name carries its feature's
name: one flat namespace, shared by everything the harness sources.

The Python side had its own small puzzle. A feature module wants `finding()` and `read()`
from `sustained_check.py`, so it imports `sustained_check`. But the harness runs the checker
as a script, and a script is the module `__main__`. An `import sustained_check` from inside
it would load the file a second time, as a separate module with its own state. One line
near the top fixes it: `sys.modules.setdefault("sustained_check", sys.modules[__name__])`
tells Python that the module it's looking for is already loaded.

Two more decisions came from the maintainer. A brand-new check in its first gate is on
probation: a module that sets `PROBATION = True` records its failures (as warnings, as
`FAIL (probation)` rows and as `MISSING (probation)` inventory items) without failing the
release. The feature just stays at Beta. A check that finds a bug in a Ready feature
doesn't get that grace. And because every feature adds a few containers to VMs of 2 GiB,
the record now shows each node's lowest `MemAvailable` outside fault windows, read from
the heavy checks' memory reports. It's recorded, not gated: a fast pass below 384 MiB
means cutting workloads before the final, not a failed release.

Probation turned out to need a second half. The first fast soak with every feature in it
stopped seven minutes in: the ingress feature's `applied` hook deploys two apps of its own,
a product bug made one rollout fail (#2689), and the layer treated any setup failure as the
end of the soak. One new check, on probation, had thrown away the whole run. So a setup
failure now asks the same question a finding does. If the feature's module sets
`PROBATION = True` (the shell greps for that line, the same one the checker reads), the
harness drops the feature instead of stopping. It records a failure of class `probation`,
takes the name out of the `soak_features` array, so none of its hooks runs again and the
core's applies leave its TOML out, and lists it in the metadata's `dropped_features`. The
checker then skips its findings, owes its inventory items on probation and gives it one
row: "feature dropped at setup", with the reason, as `FAIL (probation)`.

Dropping a feature mid-setup leaves something behind: the apps it already applied. A
half-deployed app is exactly what `relish wtf` and the soak's own checks complain about,
so a dropped feature would fail the run by the back door. Each feature that applies
anything now has a `feature_NAME_teardown` hook, which calls `feature_delete` with the apps
and jobs it owns. Each feature's tests run that hook against a fake `relish` and compare
what it deleted with what its manifests apply, and that comparison found a bug straight
away: the capacity teardown named `soak-autoscale` in the quota namespace, where it isn't.
The configure stage is simpler, since nothing runs yet. The hook's settings for that node
are taken back, which is another use of dynamic scoping: the layer saves the caller's
`settings` array, and if the hook fails it assigns the saved copy back.

Sometimes we know before the run starts that a feature can't pass. The kitchen's sidecar
is the example: on published 0.3.5, a Bun restart on a node that runs a sidecar leaves the
node unable to start anything again
([#2693](https://github.com/reliaburger/reliaburger/issues/2693)), and the soak restarts
Bun on purpose every cycle. Dropping the feature at setup wouldn't help, because its setup
succeeds; the damage comes later and takes the whole node with it. So the harness takes
`--skip-features kitchen` (or `SOAK_SKIP_FEATURES=kitchen` from a driver script). The layer's
`feature_skip` takes each name out of `soak_features` before the hooks are even sourced, so
nothing of the feature runs, and `--plan` says `plan: skipped features kitchen (by
request)`. A name that isn't a feature stops the run before it starts, since a typo that
skips nothing would be worse than no option at all.

Skipping is honest, but it mustn't be quiet. The metadata lists the names in
`skipped_features`, the record's feature section says which features were skipped by
request, and the execution inventory owes each one an item, `feature:NAME`, that never
completes. It shows as `MISSING (skipped)`. A fast tier only records its inventory, so it
passes; a final gates on it, so a final with a skipped feature fails. We thought about a
`--rehearsal` flag that would let a final pass anyway, and decided against it: a final that
skipped a feature hasn't proved what the release claims, and the record should say so.

The staged install got the same treatment in miniature. After the burger step it sources
each `staged/NN-NAME.sh` under `scripts/release` in name order. A step file runs commands with the
tour's own `step` helper, which adds a Tour row, and reports each thing it proves with
`feature_check FEATURE CHECK PASS|FAIL`, which adds a row to a "Feature steps" table and
fails the install on a FAIL.

The first real step file is `staged/20-agent.sh`, and it's the agent's side of the tour.
Everything an AI agent meets gets tried on the candidate's own cluster: a read-only agent
token that reads but can't apply, and a deployer one that can't either; `relish agent`'s
envelope from five commands; `relish mcp` through a client; a bug report drafted against
`gate-leaky`, an app that logs a token and keeps a made-up API key in its environment;
`relish agent setup` in a throwaway `HOME`; a proposal to scale `frontend`, approved, then
undone; a Smoker kill that the timeline has to explain; and one gym scenario with the
scripted baseline. No model runs, and nothing costs money.

The setup check once asked for an entry whose command was exactly `relish`. That was right
until #2557 taught `relish agent setup` to write the absolute path of the binary that ran
it, so that an upgrade which deletes a versioned file doesn't strand the agent's config.
The check didn't hear about it, and refused a correct config in both of 0.4.0's staged
installs (#3021). It now takes the staged `relish` as `--relish` and wants an absolute
path to that same file, by whatever link, which is what setup promises. A bare `relish`
fails, because setup no longer writes one and `PATH` could find any binary by that name.

Two choices there are worth a sentence each. The MCP client is a page of standard-library
Python (`staged_mcp_client.py`), not an SDK: MCP over stdio is JSON-RPC with one message a
line, and a client we wrote ourselves can't paper over a protocol slip the way a forgiving
library might. And the tokens never appear on a command line. The step passes them in
`RELIABURGER_TOKEN`, because the Tour table copies each command line into a record that
ends up in `docs/qualification/`, and a secret in a public repository is the kind of leak
that doesn't come back. The step also puts the cluster back as it found it (tokens
revoked, `frontend` at three, `gate-leaky` gone), so a `--keep` run still hands the soak
the cluster it expects.

The second, `30-ui.sh`, checks the features a person drives by hand: the terminal
UI, the browser dashboard and the manual. A pseudo-terminal from `script` makes them think
a person is typing, and the first run drew nothing at all. With its input piped in, `script`
gives the program a window of 0 rows by 0 columns, and a full-screen program fits nothing
into that. It exits 0, so a check that only read the exit code would have passed. The step
now runs `stty rows 40 cols 160` before the program starts, and passes only if the screen
names the `frontend` app and every node.

The second surprise was exit 141, which is 128 plus SIGPIPE's 13. The keys are typed by a
small loop that pauses between them. When the UI quit on one `q`, the loop's next `q` had
nowhere to go, and the loop died of SIGPIPE. Under `pipefail` that became the pipeline's
status. Bash keeps every stage's status in `PIPESTATUS`, so the step reports the program's
own (`${PIPESTATUS[1]}`) and ignores the typist's.

The test that matters most here is the dullest one: with no feature files, everything is as
it was. The workloads the harness applies are byte for byte the template's, `--plan` prints
the same lines, and the record has no new section. Features may only add.

### The soak kitchen

The first feature to use those files is a kitchen: two small BusyBox apps that between
them use six features the rest of the soak never touched. `soak-kitchen` runs one instance
per node with a sidecar, `helper`, that serves a random nonce on `127.0.0.1:8081`. It
stops with a `pre_stop` hook, `SIGUSR1` and a 10-second grace, and asks for three runtime
knobs: `CAP_IPC_OWNER`, `net.core.somaxconn = 1234` and `/dev/fuse`. It mounts a host
path, `/srv/soak-kitchen`, where the harness leaves a token naming the node. `soak-pantry`
has an init container. Both come out of one `[template.soak-kitchen]`, so templates get
exercised too.

The plan asked for `CAP_NET_RAW`, and the first thing writing it down showed was that it
can't work. Bun creates a container's network namespace before runc starts the container,
so the node's user namespace owns it, and the kernel checks the network capabilities
against the namespace's owner. Bun refuses `NET_RAW` at parse time for exactly that reason.
`CAP_IPC_OWNER` is one the container's own user namespace does honour, and it isn't in the
default set, so seeing its bit in `CapEff` proves the knob was applied.

How do you prove that a stop went the way the app asked? The obvious witness is the
app's log, but the soak's spammer writes 200 lines a second into a log store capped at
8 MiB, so a stop from an hour ago is long gone. The kitchen keeps a journal on its host
path instead. Each start appends `START <nonce> gen=<g>`, the `pre_stop` hook appends
`PRESTOP`, and the `SIGUSR1` trap appends `SIGNAL <nonce> USR1`, waits 2 seconds and
appends `EXIT`. The harness reads the file as root on the node, which depends on neither
the API nor the log store. The checker then knows which instances a roll replaced (the
next start on that node has a newer generation) and demands all three lines from each, in
order, inside the grace. A start at the same generation is a restart, after a power-off
say, and nobody promised it a `pre_stop`.

Nonces do the same job for the sidecar. The app writes its own nonce at start, and the
sidecar picks one too. At every heavy check, the harness reads both in each instance,
and the node report adds Bun's `MainPID`. If Bun's PID changed and both nonces didn't, Bun
restarted under a running instance and adopted its sidecar. If the sidecar's nonce changed
and the app's didn't, the sidecar restarted on its own, which is a failure. `relish apps`
says the same thing through each sidecar's `restart_count`, and the checker reads that as
well. Two witnesses that agree are worth more than one that's never been doubted.

The read goes through each node's own `/v1/exec`, never `relish exec`. The first version
used `relish exec soak-kitchen` sent to each node in turn, and the seventh fast soak
reported 36 wrong host-path reads out of 56: node 2 and node 3 kept "seeing" node 1's
token. That looked like a host-path mount leaking across nodes, but it was the harness.
`relish exec` picked the instance itself, on the lowest-named node that had one (#2682), so
every read was node 1's instance. A node's own `/v1/exec` runs only its local instances,
which is the question the check means to ask, so the kitchen now posts the probe there, as
the secrets feature already did.

`relish exec` now starts from the node it's sent to (Chapter 3), but that doesn't make it
the right tool for this. When the node's own instance isn't running, say during a rollout or
just after a fault, `relish` falls back to another node's instance and says so on stderr,
which the harness throws away. The read succeeds, and a file named for node 2 holds node 1's
answer. So every read that names a node goes through one helper in `qualify-sustained.sh`,
`node_exec NODE APP NAMESPACE SCRIPT`, which posts to that node's `/v1/exec` and fails when the
node has no instance (a `404`) or the command exits non-zero. The heavy check's
`identity-NODE.txt` (the `soak-identity` certificate's serial and expiry) and the rotation
feature's per-node `soak-mtls-a` reads use it. A missing file is honest; a file with the
wrong node's certificate isn't. `test_no_per_node_read_goes_through_relish_exec` keeps it that
way: it fails on any `rel_on "$node" exec` in the harness or its features.

The sidecar also tripped one of the soak's oldest checks. The leak checker compares each
node's runc containers with the cluster's instances, and any container without an instance
is a leak. Bun names a sidecar's container `{instance}__sidecar-{name}`
(`sidecar_instance_id` in `src/grill/oci.rs`), and `relish apps` lists sidecars inside their
instance, not as instances of their own. So the second fast soak reported
`default__soak-kitchen-0__sidecar-helper has no instance` on every node. The fix is a single
helper, `sidecar_owner`, that splits the name at the last `__sidecar-` the way Bun does. A
sidecar container counts as its instance's, if that instance is live on the same node.
An orphan sidecar, whose instance has gone, is still a leak.

The generation was the fiddly part. The soak's own `SOAK_GENERATION` rolls in the
deploy-kill slot, with Bun killed under the deploy on purpose. That's the wrong moment to
judge a stop hook. So the kitchen has a generation of its own, rolled only in its cycle
slot, outside fault windows. But the harness re-applies every feature's TOML at every soak
generation, and a file with `generation = 1` in it would undo the kitchen's roll each time.
The template solves it. `kitchen.toml` declares the template and no `[use.*]`, which
expands to nothing, so the core's applies carry it harmlessly. `kitchen.sh` appends the
`use` with the current generation and applies that itself. The generation lives in the
run's metadata, so a resumed run carries on where it stopped.

The init container got its own app for a reason with an issue number. A single
unanswered state read during an init container's wait fails the whole deploy
([#2293](https://github.com/reliaburger/reliaburger/issues/2293)), and the soak's load
makes unanswered reads likely. If the init lived in `soak-kitchen`, one such failure would
stall the kitchen's roll and take the stop-signal evidence with it. In `soak-pantry` it
fails alone. Like the host-path row, which waits on the symlink race of
[#2644](https://github.com/reliaburger/reliaburger/issues/2644), it stays Beta until its fix
lands, whatever the soak shows.

Everything the kitchen checks is on probation in 0.4.0's gate. Its six rows (Sidecars,
Stop signals and pre-stop, Runtime knobs, Templates, Init containers and Host-path
volumes) land in the record either way, and a FAIL keeps its row at Beta instead of
failing the release.

### Quotas and autoscaling, under load and on schedule

The first features through the new door were namespace quotas and autoscaling (the
`capacity` feature). The plan said: put a quota on a namespace, park an over-quota app in it
for the whole soak, and burn CPU in an autoscaled app with `relish fault cpu`. Both halves
fell over as soon as we read the code.

The over-quota app first. `relish apply` accepts an app that doesn't fit its namespace's
quota; the scheduler just doesn't place it, and `relish wtf` raises a `quota-blocked`
warning. The soak fails on any warning that lasts ten minutes. A permanently blocked app
would have failed every soak, on purpose. So the over-quota app lives for a minute: once a
cycle the harness applies `soak-quota-over` (three replicas into a namespace with room for
two), samples until the council says the quota blocks it, looks once more to be sure the
next scheduling pass didn't place it, then deletes it. Its sibling `soak-quota-fits`, one
replica, runs the whole soak, and every settle and heavy check makes sure it's running and
that nothing in `soak-quota` runs more than two instances. An over-quota instance fails the
check even inside a fault window: a quota that leaks while a leader dies is exactly the bug
we're looking for.

Then the CPU fault. `relish fault cpu web 50%` sounds like "burn half a core in `web`", and
the chaos chapter of the manual says "burn CPU in the cgroup". It doesn't burn anything.
Smoker lowers the cgroup's `cpu.max`, so the app gets *less* CPU. That's a fine fault (a
starved app) and a useless load generator: an autoscaler that sees less usage scales down,
if anything. So the app makes its own load. `soak-autoscale` idles until a file called
`/tmp/burn` appears, then spins for four minutes, and the harness creates the file with
`relish exec soak-autoscale touch /tmp/burn`.

Where it spins matters. The first version ran `timeout 240 sh -c 'while :; do :; done'`,
and in the fourth fast pass it burned the CPU and never scaled. The autoscaler reads
`process_cpu_percent`, which Mayo's collector takes from the instance's main process, not
from its cgroup, and the spin ran in a grandchild while the main shell waited for it. So
the spin now runs in the main shell itself, a counting loop of shell builtins that forks
`date` once a round to know when four minutes are up. That an app whose work runs in child
processes (a shell wrapper, a pre-forking server) never autoscales on CPU is a product gap
with its own issue.

The numbers are chosen so the right answer is exactly one scale-up. The app asks for 50
millicores and is limited to the same, so the spinning replica runs at 100% of its request.
With one replica the average is 100%; with two it's 50%. The target is 60%: one replica is
over it, so the autoscaler wants `ceil(1 × 100 / 60) = 2`. Two replicas are under it, but a
scale-down needs the average below 80% of the target (48%), so two stay two. When the spin
stops, the average drops to nothing and the app goes back to one. A third replica, or a
two-one-two while it spins, is a flap, and the checker counts every rise that follows a
fall. A spin at 5% of one core costs the 2 GiB VMs nothing, which matters when eight
features share them.

The slot waits for all this with the harness's own `wait_until`, which keeps the heavy
checks and the certificate rotations on schedule while the probe sleeps, and writes what it
saw to a timeline file, one JSON object a line. The shell decides nothing: it knows when to
stop waiting, and that's all. The finished timeline moves into the next snapshot, where
`soak_features/capacity.py` judges it once (up within five minutes of the spin starting,
back to one within fifteen of it ending) and counts it for the record's four rows. A
compressed run does an autoscale episode every other cycle, since each one takes about
seven minutes of a ten-minute cycle; the hourly schedule does one every cycle.

One wrinkle for the record: `relish apps` shows an autoscaled app's `desired` as the file's
`replicas`, not the autoscaler's count, so the checker reads `scheduled_replicas` from
`/v1/diagnostics/apps` instead. That's where the council keeps what it actually placed.

### Checking what the soak already does

Three Beta rows needed almost nothing new running: the pull-through cache, the event
stream, and alerts. The soak already pulls BusyBox, Redis and podinfo from upstream, already
injects nine kinds of chaos, and already drives the CPUs hard enough to fire `cpu_throttle`.
Nobody was looking. The `observe` feature looks.

The cache check reads each node's `/v1/images` at every heavy check and wants every pinned
upstream image the soak applied under `cache/<registry>/…`, with the layers of the platform
that node pulls (it asks each guest `uname -m` once). The other platforms may be index
entries only: the cache stores a platform's layers when a node of that architecture first
pulls it. The list of images isn't written down anywhere: the hook greps the workloads
the harness just wrote, so an image another feature adds gets checked too.

The events check runs at the settle after each fault. It finds the harness's own record of
the fault in `events.jsonl` and asks `relish events -o json` what the cluster recorded: a
`fault` event for the right app and fault type after a chaos fault, a `deploy` event for
`soak-identity` after a deploy-kill. For a Bun kill or a power-off it can only ask that
every node answers, because the cluster records no event for either, and a restarted
node's in-memory ring starts empty. That's a gap in the product, not in the check.

Alerts needed a listener. `soak_alert_receiver.py` is a couple of hundred lines of
standard-library Python that runs as a systemd unit on each guest. It verifies
`X-Mayo-Signature-256`, writes one line per delivery and calls `fsync` before it answers,
because the soak cuts power to these machines on purpose and a delivery Bun was told had
arrived mustn't vanish. Each node posts to all three receivers, its own first. Why that
order? Bun posts to its destinations one after another, three attempts each, so a
powered-off receiver at the head of the list would hold every other delivery back by half a
minute. A node's own receiver is up whenever the node is.

The receiver also overrides one method you'd never think to look at. Python's
`HTTPServer.server_bind` binds the socket, then asks `socket.getfqdn` for the name of the
address it bound, and only then does `serve_forever` get a socket that listens. That
lookup is normally instant. After a macOS upgrade, Homebrew's Python 3.13 on the Studio
took 35 seconds over it for 127.0.0.1, while the C library's own `getnameinfo` answered at
once (#3051). Every Python server in the repository listened 35 seconds late, and the
failures turned up far from the cause, as a database stand-in failed over while it was
healthy. Nobody reads the name it looked up. So the receiver, the jobs soak's ledger and
`scripts/release/no_lookup_http.py`, which the other scripts and tests use, bind as
`socketserver.TCPServer` does and name the server after its address. A unit test makes
`getfqdn` raise while each server starts, so a server that still asks fails on every
host, not only on a slow one. A second test scans the scripts for a standard-library
server started directly. Its first version left out `image/lab/`, and the hardware lab's
file server there, which runs on the Mac and serves the next OS version to the Wyses, kept
the lookup until the scan took that directory in too.

Something has to fail on purpose, too. A job, `soak-observe-fail`, runs `false` every 15
minutes, and every failed run in its history must reach a receiver as `job_run_failed`
within 5 minutes. A run that ended within two minutes of a fault window is excused: a new
leader doesn't announce runs that finished before it took over, and the leader-kill slot
makes a new leader every cycle. The job campaign had to learn one rule for it. The drained
cluster must hold no job's resources, so the drain disables `soak-observe-fail` alongside
the campaign's own cron fixtures. And at the very last heavy check, once the drain has
taken the load away, the hook waits up to 5 minutes for every firing alert to send its
resolve.

Matching deliveries took one more idea. Three receivers and three retries mean a single
transition can arrive six times or more. The checker groups deliveries by sender, rule and
labels, sorts them by the timestamp the sender stamped, and collapses repeats of the same
status. What's left is the alert's real history, and its last word has to be `resolved`.

### Secrets the record never sees

The secrets feature was the first to need something the layer doesn't hand it: a
manifest that can't exist until the cluster does. An `ENC[AGE:...]` value is sealed to
*this* cluster's public key, and the cluster's key is born at `relish init`. So
`features/secrets.toml` holds only the namespace (`[namespace.soak-secret]` with
`secret_key = true`), and the `applied` hook writes the two apps itself. `soak-secret` runs
one instance per node in `default`, with `SOAK_SECRET` sealed to the cluster key and
`SOAK_PROVIDED = "PROVIDER[soak:value]"`, which a little shell script on each node answers
from a root-only file. `soak-secret-ns` runs in the opted-in namespace, sealed to its key.

The awkward part is proving a secret arrived without writing it down. The record is a
public document, and the evidence directory gets copied around. So the plaintexts are
random hex the harness keeps in the isolated home, outside the evidence, and nothing
that crosses the API is ever a value. Each read is an exec that hashes the environment of
the instance's first process (`/proc/1/environ`) and prints digests, the node's `boot_id`
and the generation. The checker compares the digests with `secrets/expected.json`.

Those reads go to each node's own `/v1/exec`, not through `relish exec`. That's on
purpose. `relish exec` asks every node which instances it runs and execs on the first one,
by name, that has the app. For an app with an instance everywhere, that's always node 1,
whichever node's endpoint you gave it. Fine for a person; useless for "every instance".

Then the feature makes the values move. Every cycle slot gives all three values new
plaintexts, writes the provider's file on each node, rolls both apps and times how long
the new digests take to reach every instance (300 s at most). Once a tier it rotates the
cluster key and the namespace's key together, finalises too early (refused, and the
refusal has to name the app), re-seals the same plaintexts, rolls, finalises and rolls
again, so the last start happens with only the new keys left. Once a tier it checks the
other direction: a value sealed for one namespace mustn't start in the other, a read-only
token mustn't exec, and a deployer token for `default` mustn't exec in `soak-secret`.
That last check has a control. The same token must be able to exec in `default`, or a
refusal proves nothing.

At the end it reads the apps back through the API as an admin, then searches for every
plaintext it ever made: in every file of the evidence (gzip files decompressed) and in
each node's Bun journal. The scan reports paths, never what it found. The guest gets the
values on standard input and keeps them in a root-only file under `/run`, because a
command-line argument shows up in anyone's `ps`.

All of it is on probation in 0.4.0's gate. A setup that fails leaves a note and failing
rows, not a stopped soak.

### Traffic that has to keep flowing

Ingress traffic was one of the first features to move in: WebSockets, streaming and
blue-green deploys. They share a problem the rest of the soak doesn't have. A writer that
loses a line leaves a hole in a file you can read later. A WebSocket that hangs for ten
seconds leaves nothing at all, unless something was on the other end, watching.

So the feature runs a client. `soak_ingress_probe.py` lives on the Mac, beside the
harness, and goes through the same Lima port forward to node 1's ingress that a user's
browser would. One thread holds a WebSocket to podinfo's `/ws/echo` and sends a counter
every second; each echo has to come back, in order, within ten seconds. Another asks a
tiny blue-green app which version it is, once a second, or five times a second while the
harness is switching it. A third fetches podinfo's `/chunked/5` every two minutes, which
sends its headers, waits five seconds and then sends the body: the headers have to arrive
first, or the ingress is buffering what it claims to stream. It's all standard-library
Python, so the WebSocket handshake and framing are written out by hand, a page of code,
including the rule people forget: a client must mask every frame it sends, with a fresh
four-byte key.

The probe writes an event only when something happens (a close, a reconnect, a version
change, a run of failed requests), never one per request, so eight hours fit in a few
hundred lines. Each event carries the fault window that was open at that moment, which it
reads from the checker's `state.json`. That's how `soak_features/ingress.py` tells a
WebSocket that died because we powered off node 1 from one that died for no reason. A
close during a `soak-ws` roll has to be a Close frame with code 1001 (Going Away), and the
socket has to be back within ten seconds. A close anywhere else, outside a fault, fails
the check. A wrong echo fails it whatever was going on.

A process that outlives the soak is worse than one that never started: it keeps
hammering a cluster that's gone, and the next run's probe finds it there. So the probe
holds the harness's PID and quits within a second of it vanishing, however the harness
died. The harness stops it by PID at the end, and it checks first that the PID still
belongs to the probe, with `ps`, because a PID the kernel has handed to something else is
not ours to kill.

Two decisions came out of reading how deploys actually work. The feature's apps aren't in
a `features/ingress.toml`, though that's what the file layout is for, because the soak
applies those files again at every generation. After a `relish rollback`, the next apply
would quietly roll the app forward again, and inside the deploy-kill window it would roll
both apps while a node was being killed. So these two get their own manifests, applied
only by the feature's cycle slot, outside fault windows. And both blue-green replicas run
on one node. A cluster rolls a new spec out one node at a time, so with replicas on two
nodes, two versions serve for as long as one node's rollout takes. That's by design, but
it would turn "the version switches once and never flips back" into noise. On one node,
the only overlap is the moment between publishing green and draining blue. The record
shows how long that was, and the check fails only if blue answers after the switch is
over.

Every check here is new, so it's on probation in its first gate. If the soak finds, say,
that a WebSocket to an instance on another node ends without its 1001, the record says so,
the feature stays Beta, and we have a bug report with timestamps.

The fourth fast pass found exactly that. Each soak-ws roll that closed a socket to node 1's
own instance sent the 1001; each one to an instance on node 2 ended with a bare EOF. Node 1
drains a remote backend's sockets for up to 30 s, but node 2 stops the container after the
app's own 5 s drain, so the backend goes first. The same pass found the blue-green switches
failing requests for three reasons that had nothing to do with each other: a rollout that
retried after a slow runtime read, a two-second gap at one cut-over, and a five-minute
outage of every cross-node route that no switch was running in. So the row now says how
many failed requests fell during a switch and how many outside any, and each of the three
has its own issue.

The 0.4.1 rehearsal soaks found the next layer down (#3221). Three WebSocket closes had
no roll or fault to explain them. Two were Close 1001s from the drain lane moving soak-ws
off the node it drained: correct, but the checker only knew about rolls. It reads the
drain lane's `drain-drains.txt` now, and a Close 1001 during a drain is the drain's. The
third was a bare EOF in a drain of node 2, followed by a 502: node 2 retired its replica
without asking the leader whether node 1 had dropped it, which a rolling retirement has
asked since #1355. Chapter 3 tells that fix. The roll that "didn't drain" never started:
its `relish apply --wait` failed in five seconds on an unrelated record read, so there
was no drain to judge. That failure has its own issue (#3270).

### Who may connect, every five seconds

The first feature to use those files is `network`: namespace isolation with `allow_from`,
egress allowlists, and mutual TLS between two workloads. All three are rules about who may
talk to whom, so they share one idea. Something tries every five seconds, from every node,
and logs what happened.

`soak-net-target` lives in namespace `soak-net` and lets one app in from outside it,
`soak-callers/soak-net-allowed`. Two busybox callers in `soak-callers`, one per node, dial
`soak-net-target.soak-net.internal:8080` with `wget` and log a verdict: `ok`, `eperm`,
`refused`, `dns`, `timeout`, `http` or `other`. The allowed caller has to get through.
The denied one has to get `eperm`, the error the connect hook returns when it refuses a
connection on purpose. That distinction matters more than it looks. A denied caller that
fails because DNS is down hasn't shown isolation working; it has shown nothing. So the
record counts the EPERMs, and a run with too few of them fails the row, even if nothing
ever connected.

Egress took a detour. The plan said to list the target's VIP in the probe's allowlist and
check that an unlisted VIP was refused. Reading `onion_connect.bpf.c` first saved us from
writing a check that could only fail: the connect hook applies the allowlist to every
destination *except* a VIP. A VIP is namespace isolation's business. So `soak-egress`
dials its own container address instead, where it runs two listeners. Port 8080 is on its
list (`10.0.0.0/8:8080`) and 8081 isn't. Both are its own, which isolation always allows,
so whatever refuses 8081 can only be the allowlist. It also dials `1.1.1.1:443`, which it
doesn't list. The hook refuses that at `connect()`, before a packet leaves, so the check
doesn't need the internet. And it resolves a name each round, because an allowlist always
lets the workload reach the node's DNS responder.

The mTLS pair was the most interesting to build, because it's the first thing in the soak
that uses a workload certificate the way a user would. Reliaburger puts a SPIFFE identity
in `/run/reliaburger/identity/`: `cert.pem` and `key.pem` to present, `ca.pem` to verify
the peer. The identity is the certificate's URI SAN, `spiffe://CLUSTER/ns/NS/app/NAME`,
and there's no DNS name in it. That rules out the obvious tools. `curl` checks a host
name, and won't check a URI. nginx can verify an upstream's name with `proxy_ssl_name`,
but cuts the name at its first colon, as if it were a port, so `spiffe://…` becomes
`spiffe`. Python's `ssl` module gets it right: verify the chain, turn host name checking
off, and compare the peer's URI SAN from `getpeercert()` with the identity you expect.

So `soak-mtls-a` (one per node) and `soak-mtls-b` (one) run the same short Python script.
Each serves TLS on 8443 and admits only the other. Each round it makes three connections:
to its peer with its certificate, which must answer `OK`; to its peer with no certificate,
which must be refused; and to itself over loopback with its own certificate. That last one
is a valid cluster identity, just not the one it admits, so it must answer `FORBIDDEN`. The
script builds a new TLS context for every connection, reading the files as they are at
that moment. A renewed certificate, or a trust bundle holding two Workload CAs during a CA
rotation, is used at once, with nothing to reload. The server answers `OK` with the serial
of the certificate it saw, so when that serial changes inside one run of the client, a
renewal has gone through under live mTLS. The record counts those renewals.

The checker's side has two jobs that sound simple. The first is not counting a line twice.
The harness reads each probe's lines at every heavy check, with `relish logs --since` from
two minutes before the last read, so the reads overlap on purpose. Every line carries a
random run id (one per start) and a sequence number, so the checker keeps the highest
sequence it has seen per run, skips anything at or below it, and counts a jump as missed
lines. The second is "for more than 60 seconds outside fault windows". The checker only
sees a window at its own checks, so the module keeps windows as intervals: from the last
check before it saw one open until the harness's `window_closed_at`. A window that opened
and closed between two checks shows up only as a newer `window_closed_at`, and becomes an
interval too. A failure streak is then judged by the longest stretch of it that no window
covers. A denied caller that connects, or a peer admitted without the right identity, gets
no such grace: it fails at once, inside a window or not.

The tests run the workloads' own scripts on the host. The busybox probes run with stand-in
`wget`, `ip` and `httpd` commands, and a `sleep` that ends the loop after one round, and the
mTLS script runs against a throwaway PKI shaped like the cluster's: a root, a Workload CA,
leaves with only a URI SAN. They check the pair completes mutual TLS, refuses a peer signed
by a CA outside the bundle and a server with the wrong identity, and picks up a renewed
certificate from a second CA without a restart. The pulse also runs `relish test`'s
`firewall` group now, which checks a listed and an unlisted caller, a changed list and a
caller on another node at every pulse. Like every new check in 0.4.0's gate, the feature is on probation.

### Breaking a node the way Smoker does

The soak had broken nodes for months: SIGKILL on Bun, power cuts, netem delay, a full disk,
throttled fsync. None of those went through Smoker. The harness did them itself, with
`limactl` and `tc` and `systemctl`, so the gate said nothing about whether `relish fault
node-kill` does what the manual says. Smoker's node and disk faults sat at Beta for exactly
that reason. The fix is the obvious one: make the soak use them.

So every cycle now has a Smoker slot after the chaos slot, and it takes the four kinds in
turn: `disk-io` on the volume writer, then `node-pressure`, `node-drain` and `node-kill` on
a follower. Four cycles of the compressed schedule reach all four, and the final's eight
reach each twice. The plan asked for two a cycle on the compressed schedule; one is enough,
because the harness always finishes at least four compressed cycles, and a fast tier that
waits less is a fast tier that stays fast. Node faults never aim at the leader. Smoker's
own rail refuses that without `--include-leader`, and the leader-kill slot already covers
losing it.

Injecting a fault proves very little. A refused request would show up, but a fault that's
accepted and then does nothing wouldn't. So each kind is read back from the node while it's
held. A disk throttle shows up as a byte rate in some cgroup's `io.max`. Node pressure leaves
its helper's cgroup under `/sys/fs/cgroup/reliaburger-chaos`. A killed node has to be seen
by the others as something other than `alive`, so the harness asks another node's API every
five seconds. A drained node must take no new instance: the harness lists every instance
when the drain starts and again during it, and a new instance id on the drained node is a
failure. (A restart keeps its id, so only a placement counts.) Each reading becomes an
`effect:` event, which lands in the record's "Observed fault effects" table.

Then the fault is cleared by its id, not left to expire, and the cluster has to settle
under the soak's ordinary rules. That's the real test. A node that comes back from
`node-kill` has been declared dead by its peers, which may have replaced its instances; the
writer's data checks, the Redis counter and the policy checks all have to hold through
that, exactly as they do after a power cut. The harness registers each instance on the
killed node as a restart it may cause, so a crash-loop finding doesn't blame the product
for the harness's own fault.

The job campaign got its own faults. Until now nothing in the gate targeted a job: faults
hit nodes, and jobs suffered along with everything else. In the jobs tiers, after each node
fault, the harness picks a long work run from the controller's snapshot and either kills
two of its running attempts or pauses it for 30 seconds. A kill goes to a run in a reusable
executor, where a killed command is a failed attempt that retries under `max_attempts`. A
runc run killed would become `Unknown` and wait for an operator's replay, which the power
cuts already exercise. The harness writes a line to `jobs/job-faults.jsonl`, the
controller attaches it to the run along with the run's retry count, and when the run
drains the controller reads every one of its results, not the usual sample, and checks
each task is there exactly once, from one grant, with a retry after every kill. The
record's Jobs section says how many faults hit, how many runs were checked task by task and
how many retries followed.

The snapshot is a few seconds old by the time the fault lands, and the seventh fast soak
of the 0.4.0 train caught what that costs: the run it picked had finished its last commands,
and Bun refused the pause with `no running instances`. That's the harness aiming at a
target that has gone, not a refusal, so the slot now prefers a run with commands running
over one only holding executors, and when Bun answers `no running instances` it moves to
another run, up to three tries, passing the gone ones to `fault-target --exclude`. Any
other refusal still fails the fault. If all three runs had ended, the fault is `skipped`,
and the inventory still owes its `fault:job-*` items, so a slot that never lands one shows
there.

All of it is new to 0.4.0's gate, so all of it starts on probation, the same rule the
feature layer follows. The new inventory items show as `MISSING (probation)` rather than
`MISSING`, and an effect that isn't seen, a fault that can't be injected or a problem in a
faulted run's accounting is a failure of class `probation`: it's in the record, with its
evidence bundle, and it fails nothing. What isn't on probation is the settle and the data
checks. If a node that `node-kill` let back loses the writer's data, that's a bug in a
feature we already call Ready, and the gate should stop on it.

Some of this can only be judged in a real soak. Whether Lima's guests throttle a virtio
disk through `io.max`, whether a node-kill's clear reaches the quiesced node through
another node's API, and how long gossip takes to call a quiesced node dead are all facts
about the running system, not the harness. The unit tests stub `relish` and the guests and
check the slots ask for the right things in the right order; the first fast tier answers
the rest.

### Changing the locks while people are inside

Renewing a certificate is routine: the cluster does it every half hour. Replacing the CA
that signs it is not. Between `relish ca rotate` and its finalise, two Workload CAs are
trusted at once, `ca.pem` holds both, and every verifier has to accept a peer from either.
Signing-key rotation for workload JWTs has the same shape: for 75 minutes the JWKS serves
two keys, and a token from before the rotation has to keep verifying. Both had unit tests
and a manual page, and the gate had never run either. That's why their rows sat at Beta.

The `rotation` feature adds no workloads, because chunk B had already built the hard
part. The mTLS pair reads its identity files for every connection, so a two-CA bundle is
in use the moment Bun writes it. All this feature has to do is change the trust under
them and watch. Once a tier, in a cycle slot, it rotates the JWT signing key, then the
Workload CA, then the Node CA. (A final does the Node CA second, as the plan has it; a
fast tier does the Workload CA second, because workloads renew every half hour, and its
new certificates have to show up before the hour is out.) Each rotation runs on the
council leader, signed with the root CA backup and age identity the quickstart wrote and
printed. That's the backup a user is told to move offline, so the soak proves it can
actually be used, and the staged install checks it with `relish ca verify` first.

The clocks decide what each tier can show. The Node CA finalises in about a minute: the
council knows every node's leaf, so it can tell when they've all moved. The Workload CA
can't be finalised for an hour, because workload leaves aren't tracked one by one and
the council waits until any leaf the old CA signed must have expired. The old JWT key
retires after 75 minutes. A 60-minute fast tier gets the Node CA rotated and finalised,
the Workload CA and the signing key rotated, and that's all. Only a final sees a
Workload CA finalise and a key retire, so only a final owes them.

Every observation goes into one file, `rotation/observations.log`, a line each:
`ROTATE`, `FINALISE`, the certificate each node's API serves (`NODECERT`), each mTLS
instance's certificate with the CA in its own `ca.pem` that signed it (`WORKLOADCERT`),
each token and whether it verified (`TOKEN`), each node's JWKS, and what each node said
to an API token from before the JWT rotation (`OLDTOKEN`). The checker keeps a byte
offset into the file and reads only whole lines past it, so a line the harness is halfway
through writing waits for the next check. That one decision made the checker easy to
test: every case in `test_soak_feature_rotation.py` is a handful of lines written into a
file.

"Issued after the rotation" took a second look. A leaf's `notBefore` isn't when it was
issued: Bun backdates every leaf five minutes, so a verifier whose clock runs a little
slow still accepts it. A check that compared `notBefore` with the rotation time would
have called every certificate issued in the five minutes after it "from before", and
excused one from the wrong CA. So the checker adds the backdate back, and allows 30
seconds on top for the host's clock and the guests' to disagree.

Finding which CA signed what needs no trust in the files' order. The harness hands
`openssl verify -partial_chain` each CA in the instance's `ca.pem` in turn as the only
anchor, and the one that verifies the leaf is its issuer. For a node, the API serves the
leaf and its Node CA together, so the second certificate in the handshake is the CA, and
`openssl verify` with the root as the anchor proves the chain. Tokens are checked the way
an outside verifier would: take the `kid`, find that key in the same node's JWKS, and
check the Ed25519 signature with OpenSSL. The API never sees `token`, which is for
services outside the cluster, so nothing else would notice a bad one.

One check is weaker than it sounds, and the record says so. "Tokens signed with the old
key are refused after the overlap" can't be told apart from "tokens expire": a token
lives an hour, and the overlap is that hour plus 15 minutes of margin, by design. So the
pre-rotation token has always expired before its key retires. What the soak can check
is that it's accepted while it's valid, refused after the retirement, and that the JWKS
stops serving the old key on time. Rotating the root itself (#362) and the Ingress CA,
whose finalise waits 90 days, stay out of the gate.

### Withdrawn, but not restarted

The health lifecycle (chapter 1, "Withdraw early, restart late") changed what a failing check does, and a gate that only watched for restarts couldn't tell the new behaviour from a broken one. So it got a lane of its own, `features/health.*` and `soak_features/health.py`, built from the same three hooks as the kitchen.

Three apps run on every node, small enough to fit what the admission budget below had left (8 MiB a node, so their requests are 2 to 4 MiB): a Redis with a `tcp` check, a BusyBox "database" that only listens 20 seconds after it starts, with an `exec` check and a two-minute `startup_timeout`, and a BusyBox web server whose HTTP check reads a file. Each cycle's slot takes one node's flip instance, deletes the file through that node's own `/v1/exec`, and times three things: when the node calls it `not-ready`, when no node's `/v1/resolve` still routes to it, and, after the file is back, when every node routes to it again. Its restart count before and after goes on the same line. The flip's `restart_after` is ten minutes, well past the slot's waits, so a restart there is a bug, not a timing.

The checker adds two things the flips can't show. The slow starter must never be given up, or seen starting past its window, outside a fault window: under the old rules its 20 s of refused connections cost a probe count that a slow node could stretch past the grace. And at every check `ps` inside each `soak-health-db` must show at most one `wget`, the probe in flight: two would be one its timeout didn't kill, which is the leak the runc tests in chapter 1 look for on one machine and this looks for over eight hours.

`/v1/resolve` is what a node says it routes to, which isn't quite the same as where a request goes. So once every node has let the flipped instance go, a host prober asks node 1's ingress for the flip app's `/who`, twenty times, a quarter of a second apart. Each instance writes `soak-health-flip ready` there when it starts, and the flip writes `soak-health-flip flipped-CYCLE` into the one it takes out, so an answer carrying a flip marker is a request a not-ready instance served. Any marker counts, not only this cycle's: an instance still answering with an earlier one is one whose restore went wrong, and an answer from it is no better. The line gains `ingress=ANSWERED/STRAY`, and the gate row wants at least one answer over the run and no stray one. An ingress that answered nothing fails the flip too: without answers the check proves nothing. Node 1 is the only ingress forwarded to the host, so a flip while it's down records `ingress=-` and is judged on routing alone.

Writing the prober turned up a bug the lane had shipped with. `health.sh` waited for the flip instance's `state` to read `running`, then `unhealthy`, and #634 had renamed those to `ready` and `not-ready` in the same release. Every flip would have failed with "no running soak-health-flip" before it started, and the checker's unit tests couldn't see it, because they fed it lines `health.sh` had supposedly written. The new tests in `test_soak_feature_health.py` source `health.sh` itself against a stand-in cluster (shell functions in place of `relish`, `/v1/exec`, `/v1/resolve` and the ingress) and run a whole cycle, so the words it waits for are tested against the ones Bun reports. The process-runtime lane had the same stale `running` in its first step, and now waits for `ready`.

### A front door that has to move

The failover address (chapter 3, "One address, one owner") is only worth having if it moves when it should, and a gate that never moved one couldn't say it does. So it got a lane too, `features/front_address.sh` and `soak_features/front_address.py`, and a step in the staged install, `staged/40-front-address.sh`.

There was a question first. The soak talks to its VMs through Lima's port forwards on `127.0.0.1`, and a failover address lives on the VMs' own segment, Lima's `user-v2` network, which the host can't route to. Would gratuitous ARP even move an address between those guests? `user-v2` is a userspace switch, not a bridge, and a switch is entitled to have opinions about MAC addresses. We asked it. Three throwaway Lima VMs on `user-v2` (their own `LIMA_HOME`, deleted afterwards, never the shared test VM), a web server on two of them, and `192.168.104.200/24` added to the first with three gratuitous ARPs from a twenty-line Python script. The third VM's `curl` reached the first. Then the address came off the first, went onto the second with its own announcement, and a `curl` every 200 ms from the third switched from one to the other with no failed request in between. Guest to guest, the switch behaves like a LAN. Host to guest, nothing does, so the prober lives in a guest.

The lane declares `soak-front` at setup, 200 hosts into the first node's segment (`pick`), and waits for a holder that answers. Then each cycle's slot moves it, alternating between the two ways an address leaves its holder. On even cycles `relish addresses move soak-front`, the graceful handover that a stop, an upgrade or 0.4.1's cordon all go through. On odd ones a SIGKILL of the holder's Bun, inside a fault window the soak settles like its own `bun-kill`, which leaves the address to the lease and its margin. Throughout, a guest that doesn't hold the address sends it a plain HTTP request every 250 ms for 40 seconds, and any HTTP answer counts, as for the cluster's own reachability check. The line it writes has the longest gap between two answers, and the gate holds it to the QEMU trio's budgets: 10 seconds after a move by hand, 15 after a kill. The checker also reads `GET /v1/addresses` and every node's `ip -o addr show to` at each settle and heavy check: outside a fault window the council must name a holder and no other device may answer, and never, fault or not, may two nodes have the address on an interface at once. That last one is the whole point of the three fences.

A new lane brings the product's own opinions with it. With `soak-front` declared, `relish wtf` can say `address-unheld`, `address-intruder` or `address-unreachable`, all critical, and the soak gates every settle and the final tier on critical wtf findings. So one bad minute for a lane on probation would have failed the run, which is exactly what probation promises not to do. A feature module can now name the resources it owns (`WTF_RESOURCES = ("address.soak-front",)`): `feature_wtf_entries` takes their entries out of the report the soak gates on and hands them to the module's `wtf_findings`, which holds them to the same limits as the core. On probation they're warnings; once the lane graduates they're failures. The kill's settle gets the same treatment: `settle` takes a disposition, and the lane's says `probation`.

The "never two" check had its own trap. It read the three guests one after another, a second or two each, and an address moving from the first-read node to the last-read one would be seen on both. Now the three reads run at once, and a read that finds two holders is read again two seconds later; only the second counts.

Why not a `systemctl stop` for the "stop" case? A graceful stop is exactly what the handover's drain is for, but the soak's own notes say a graceful restart can wedge a node whose retirement it interrupts, so the lane leaves stops to the soak's own graceful-stop special and moves by hand instead, which runs the same drain.

The staged install's step is the same idea in five minutes: declare `staged-front`, see a node take it and answer a `curl` from the other VM, `relish addresses move` it, see the next one answer, and remove it, so a soak bootstrapped from that install starts clean. Both are on probation for 0.4.0, and the tests in `test_soak_feature_front_address.py` source the hooks and the step against stand-ins for `relish`, `limactl`, the guests and a clock that only `sleep` moves, so the step's two-minute waits run out at once.

The stand-ins were too polite, though. In the 0.4.0 gate the step failed both staged installs before declaring anything: it had found a node address on one VM only. The step reads the nodes from the cluster's `state.json` in a `while read` loop and asks each guest for its interfaces with `limactl shell`, and `limactl shell` is ssh underneath, which forwards its stdin to the guest. Inside the loop its stdin was the rest of the node list, so the first guest swallowed the other two names and the loop ended after one VM. It's the oldest trap in shell scripting, and the fake `limactl` never read its stdin, so the tests couldn't fall into it. Now the guest call gets `< /dev/null`, and the fake drains its stdin as the real one does, so the tests fail the way the gate did if anyone takes the redirect out (#3022).

### Servers on the Mac: GitOps, S3 and a controller

0.4.1's gate took three more rows from the soak coverage plan: Sync from Git, Parquet export to object storage, and your own controllers. Each one needs something on the other end that the soak didn't have. A GitOps sync needs a repository to pull, an export needs a bucket, and a controller needs someone to tell it what to want. They follow the same layout as the others (`features/gitops.sh`, `features/s3.sh`, `features/controller.*`, and a module each in `soak_features/`), but two of them also run a server on the Mac, which no feature had done before.

A server the harness starts with `&` has the same problem as the ingress probe: if the harness dies, the server doesn't, and the next run finds a Git daemon squatting on its port. So both run under `soak_host_service.py`, a small supervisor that starts the server in its own process group and watches three things: a SIGTERM from the feature's finish hook, the harness's PID, and a deadline (the run's length plus six hours). Whichever comes first, it sends SIGTERM to the whole group, then SIGKILL ten seconds later, so a server that ignores the first signal, or forked a child that does, still goes. The tests start a shell that traps TERM and sleeps, kill the "harness", and check that nothing in the group is left. The guests reach both servers through `host.lima.internal`, Lima's name for the Mac on its `user-v2` network, and both listen on loopback ports only, chosen once and kept in the metadata so a resumed run serves the same address.

The GitOps lane runs `git daemon` with one bare repository, points the cluster at `git://host.lima.internal:PORT/soak.git` with `relish gitops set`, and commits from a clone in the evidence directory. Every cycle commits the next step, an env value on `soak-git-a`; every third deletes `soak-git-b` and the next puts it back; and cycles 1, 4 and 7 commit an app with a `script` and no signature. The cluster must refuse that one (a script needs a verified signature even when `require_signed_commits` is off) while it keeps running the commit before, and the harness then reverts it. "Running the commit" means more than `last_applied_commit`: the spec of `soak-git-a` carries the step, it has a ready instance, and a deleted app is gone from the desired apps and from every node, all within 120 seconds. A failed read of the desired apps isn't a deletion, so the helper wants an answer before it believes one.

The S3 lane runs the same pinned SeaweedFS that `make test-s3` uses (`scripts/test-s3.sh --fetch-weed` now just fetches it) and points node 1's log export at `s3://soak-export/logs`. Bun reads the address and keys from the standard `AWS_*` variables, so a systemd drop-in gives them to node 1's Bun and nothing else. The core soak already checks that every Parquet file leaving a node's store reaches the export directory byte for byte. Rather than write that check twice, the lane drops a marker on node 1 that takes its logs out of the core's check, lists node 1's store and the bucket in the core's own line format, and hands the lines to the same `export_findings`. Each object is read back once and hashed; after that it's `verified`. The store is listed before the bucket, so a file pruned in between is already in the bucket when we look.

Then each cycle runs `relish logs-search` over the bucket from the Mac, and that's where the lane found its first bug before it ever ran in a soak. Against 0.4.0's `relish` the search fails: DataFusion says "No suitable object store found for s3://…". `logs-search` builds a session and registers the listing table, but never registers an object store for `s3://` or `gs://` URLs, so it can only read a local directory. The feature row now says so, and the lane, on probation, records the failure every cycle until the fix lands.

The controller lane is the manual's "Writing a controller" made real. `soak_controller.py` is about 300 lines of standard-library Python that run as a host `script` app (so each node's allowlist gains `/bin/sh`), with a deployer token scoped to `soak-ctl`. It follows `GET /v1/events?follow=true`, wakes on anything about its namespace, checks every five seconds anyway, as the manual tells you to, and applies `soak-owned` with `owner = "soak-controller"` whenever the cluster doesn't already want the count the harness wrote. The harness writes that count to every node, since the controller could be anywhere, and waits for the cluster to run it. On cycles 0, 3 and 6 it also applies `soak-owned` itself without the owner, the way an operator re-applying an old file would, and the cluster must skip it. The controller logs every stream it opens and loses, and an `alive` line a minute; each check pulls the new lines from every node by byte offset, and the checker wants the stream open again, and staying open for 30 seconds, within 120 seconds of every leader kill the harness made. The node's API certificate names the node, not `127.0.0.1`, so the controller checks it against the node's name, which the harness writes beside the token.

The same dry run found two more things. The first was in the checker. To kill Bun on the controller's node, the dry run used `systemctl kill`, which signals every process in the unit's cgroup, not just Bun, and that took out the small owner process Bun keeps beside each host workload. The controller itself lives in its own cgroup, so it survived, and the restarted Bun refused to start at all: "process owner died while its workload still runs", every two seconds, until we killed the controller by hand. In each second Bun was up, the controller's stream opened, so the first draft of the check, which wanted any sign of an open stream after the kill, called it resumed. So the check learnt to want a stream that stays open. The second is the crash loop itself, which is a product bug: one stray workload process shouldn't keep a whole node down. The soak's own kills send SIGKILL to Bun's main process only, which leaves the owner alone, so the lane doesn't trip on it.

That fix overshot, and the 0.4.1 rehearsal soaks showed how. Their first version of the check wanted an `alive` line that found the stream open, and no drop at all, between 30 and 120 seconds after each kill. Both fast tiers failed it, 4 and 5 of 8 kills, though no drop had lasted more than 7.1 seconds (#3220). The controller's own log told the story. Its stream never noticed a leader kill on another node, because the node it asks serves the stream, merging every member's events, and doesn't go through the leader. It dropped only when its own node's Bun went down: a leader kill on that node, a deploy-kill, the upgrade walk restarting Bun. Two of those came 102 and 112 seconds after a leader kill, inside the window, so the check blamed the kill for them. The harness also logs each fault twice under one phase, once when it's injected and once, with `settle_seconds`, when the cluster has settled, and the lane read both as kills. So 8 kills were really 4, and each drop failed two of them.

Now the lane takes only the injection line, and the check asks the question we meant. Is there a moment within 120 seconds of the kill when the stream is open (a `stream-open` line, or an `alive` line that finds it open), followed by 30 seconds in which a later line from the same process shows it still open? A drop after that belongs to whatever fault came next, and that fault's own kill, if it has one, gets judged the same way. Lines from another process don't count: when the controller moves, the old process's last lines and the new one's interleave. Replayed on the rehearsal's evidence, the new check passes all 4 kills in each fast tier, 8 in the jobs final and 3 in the earlier V02 run. The 120-second bound stayed. The longest drop was 7.1 seconds, so a tighter one would pass too, but the bound is about a controller noticing, not about how fast Bun restarts.

All three lanes ran into the admission budget from the next section before they ran at all. The soak's worst node had 14 MiB of admission room left, and the first draft's requests (4 MiB for each busybox app, 32 MiB for the controller, three replicas of `soak-owned`) asked for 48. So the busybox apps now request 2 MiB, `soak-owned` alternates between two replicas and one, and `test_soak_admission_budget.py` counts all of them. The controller asks for nothing at all, and not by choice: a dry run of the hooks against a real quickstart cluster found that Bun refuses a host app that declares memory or CPU, since a host process has no cgroup to enforce them in ("workload declares cpu/memory limits but this node runs the process runtime"), so its manifest has neither. The test also learnt that an app whose spec never changes never rolls, so the controller, `soak-owned` and `soak-git-b` add no surge. The sum is now 1,434 MiB of 1,438 under the test's deliberately gloomy placement, which is why the plan wants the first fast pass to measure each node's real low point before the final.

### The third fast pass: the budget nobody added up

The features' third fast tier ran on 6 December 2026, and its first ten-minute cycle took
24 minutes. The second took an hour. By the time we stopped it, most of the failed rows
traced back to one line in a rollout's error:

```text
RolloutFailed on rb-…-3: node capacity cannot admit cpu=0m mem=16Mi; available cpu=445m mem=10Mi
```

The guest had more than 480 MiB of RAM free. What it didn't have was admission room. Bun
admits work against a budget, the node's memory less `[resources] reserved_memory`, which
on a 2 GiB quickstart guest is 1,950 − 512 = 1,438 MiB. Every app replica's memory
request goes in, and so does every task attempt and reusable executor the job campaign
holds. Add up the soak's own apps and every feature's, and the worst node asks for about
250 MiB. The job campaign asked for 1,240: sixteen process executors and five shared runc
ones for the target load, plus three long runs at 64 MiB a task. Every node sat at 1,404 to
1,436 MiB from the campaign's first minutes.

That alone wasn't the bug. A fresh placement that doesn't fit makes job work yield
(#1967): the app gets a claim, idle executors retire, and it starts a few seconds later. A
rolling replacement doesn't. Its refusal is a full one, by design, and the rollout rolls
back. So every soak generation, every soak-ws roll and every blue-green switch on a full
node failed, and soak-bluegreen, pinned to node 3, then lost its old instances to a
power-off and never got them back. Nothing had ever added the numbers up, so nothing
noticed the soak had outgrown its nodes.

Now a test does, `test_soak_admission_budget.py`. It reads every manifest the soak applies
(the soak's, each feature's, the ones hooks write, the tour's), places them the pessimistic
way (one replica per node for `"*"`, pinned apps on their labelled node, every other
replica on the same node), adds one rolling surge for every app at once, adds what the job
campaign's six standing runs hold at their per-node concurrency, and asks for the total
to fit in 1,438 MiB. To make it fit we halved the process executors to eight (they ran
about 8,000 tasks a second, against a 1,390 target), dropped the long runs to 40 MiB, and
gave the tiny busybox apps request ranges like `4Mi-16Mi`: the request is what admission
counts, the top of the range is the limit. Blue-green keeps both replicas on node 3,
because a cluster rolls one node at a time and two nodes would serve two versions for a
whole rollout. The budget just has room for its green now.

That test counts what apps ask for, not what they use, and the two drifted apart as we
added features. 0.4.2's soaks went down to between 151 and 226 MiB of available memory on
one node, where we aim for 384. The snapshots said why: free memory followed the number
of containers, at about 20 MiB each, and the worst node had 40. No node ran out. We cut
the process executors again for 0.4.3, from eight to five, and kept the nodes at 2 GiB,
because that's the size a user gets. We also found that the record had been too kind. It
gave each node's lowest memory outside fault windows, but a fault is exactly when apps
pile up on the nodes that are left, so now it gives both numbers. And the tests for that
line had never run: two classes in one Python file had the same name, and the second
silently replaced the first.

The same run had a Bash bug of the kind this chapter warned about. Bash's dynamic scoping
lets a hook append to the harness's `settings` array. It also lets a hook hide one. The
capacity hook declared `local ... up='' down=''` for its scale-down time, and the harness
keeps an array called `down`, one flag per powered-off node, which `api_node` reads as
`${down[i]}`. Inside the hook, `down` was an empty string, `${down[1]}` was unset, and
`set -u` killed every sample with `down[i]: unbound variable`. The sample ran in a `$(...)`
subshell, so the hook carried on, read "unknown", and reported that the app "had unknown
replicas before any load". The tests stubbed `api_node`, so they never saw it. Now one
test runs the harness's real `api_node` under the hook, and another refuses any `local`
in a feature hook that reuses a harness global's name.

The overrun also needed a rule. A feature slot now has a budget, three minutes on the
compressed schedule and ten on the full one unless the feature says otherwise
(`feature_NAME_budget`). Hooks bound their waits with `feature_wait`, and one that runs
out of time records that it gave up, rather than a failure it didn't measure. The harness
writes each slot's length as a `slot:feature-NAME` event, and the record's "Faults and
slots" table shows it, `overrun` counted as failed. The capacity feature, the slowest,
runs its seven-minute autoscaling episode once in a fast tier, not every other cycle.

Three checks misread what they saw, and each one taught the same lesson as the
`Err(_)` section below: know what a failure means before you count it. The pull-through
cache check wanted `linux/amd64` and `linux/arm64` layers on every node, but the cache
keeps only the platforms its nodes pull, plus the index entries of the rest, and the arm64
entries said `linux/arm64/v8`. It now asks each node which platform it pulls. The secrets
isolation probe counted a thief app that was refused for room as one that wasn't refused
for its secret; a probe that gets no answer either way is now inconclusive, and runs again
next cycle. And the key rotation sent `relish secret rotate` to whichever node answered
first, which after a leader kill was a follower that said "not the leader". The hook
now asks the leader, as the CA rotation already did, and the follower's refusal is a
product issue of its own.


Here's a bug that a passing test hid for a while. Bun can run a workload as a plain host
process, not just a container. You tell it a binary path and it runs it. Obviously you don't
want any config you deploy to be able to run *any* binary on the node, so there's an
allowlist in `node.toml`: `[process_workloads] allowed_binaries`. Only those run.

The allowlist worked. The tests passed. And yet an empty allowlist allowed everything.

The check was `self.allowed_binaries.is_empty() || self.allowed_binaries.contains(binary)`.
Read it as English: "allowed if the list is empty, or if the binary is in it." The empty-list
case was meant as a convenience default, but it inverts the security posture. A fresh node
with no `[process_workloads]` section would happily run whatever host binary a deploy named.
The supervisor never even received the parsed config, so *every* production node ran the
permissive default. The design doc had promised "deny-by-default" on page one. The code did
the opposite, and the tests agreed with the code.

The fix is one line of logic and a change of mind. Deny by default:

```rust
pub fn is_binary_allowed(&self, binary: &std::path::Path) -> bool {
    self.allowed_binaries.iter().any(|b| b == binary)
}
```

An empty list now matches nothing. A binary runs only if an operator named it. The same rule
extends to inline scripts, because a script is just host execution of `/bin/sh` -- so the
shell has to be allowlisted too, or the script is refused like any un-listed binary.

The interesting part is the test. It isn't enough to assert that an allowlisted binary runs;
that was already true. The test that earns its keep asserts the *refusal*, and asserts that
the policy came from config rather than a built-in default:

```rust
#[tokio::test]
async fn host_exec_not_allowlisted_is_refused() {
    let mut sup = test_supervisor();               // no allowlist configured
    let spec = exec_app_spec("/usr/bin/python3");
    let err = sup.deploy_app("job", "default", &spec, Instant::now())
        .await.unwrap_err();
    assert!(matches!(err, BunError::DeployFailed { .. }));
    assert_eq!(sup.list_instances().len(), 0, "nothing must be created");
}
```

Two assertions, two promises: the deploy is refused, and nothing was created as a side effect
before the refusal. A companion test allowlists the same binary and asserts it runs, so we
know the gate opens as well as closes. This is the shape of every good security test in the
suite. Don't just prove the happy path works. Prove the door is locked when it should be, and
prove it's the operator's key that opens it.

The same admission gate refuses two other silent lies while we're here: a workload asking for
a GPU on a node that has none (or has `gpu_enabled = false`), and a workload asking for
cpu/memory limits on a rootless node that can't enforce them. In each case the old behaviour
was to accept the work and quietly deliver less than asked. The new behaviour is a clear
error. A refusal you can see beats a guarantee you can't.

### `Err(_)` is not a locked door

A later audit found the runner's own cases breaking exactly this rule. The namespace-scope
case sent a write it expected to be refused and matched the outcome with `Err(_) => Ok(())`.
Any error was proof of enforcement — a connection reset, a TLS failure, a 500 from a
half-started agent. The test named a security property and would go green on a network blip.
Worse: even asserting the status wasn't enough. The real refusal is a 403 whose body says
`token scope does not allow …`, and a *role* failure is also a 403 — so the case now matches
the message, not just the code. And a transport failure while probing an enforcement boundary
is neither pass nor fail; it becomes `Unknown`, the runner's "no verdict" outcome, because
"couldn't reach the door" says nothing about whether it was locked.

The quota case had the more interesting disease: its premise was wrong. It expected the
second `apply` to be rejected — and quota enforcement doesn't live there. Apply admits an app
to desired state; the *scheduler* enforces quota, by declining to place the over-budget app.
So on a healthy cluster the case's expected rejection never happens, and the only reason it
ever passed was the same `Err(_)` sponge soaking up unrelated failures. The rewrite asserts
the enforcement that actually exists: both applies succeed, and the scheduling evidence shows
the second app pinned at zero scheduled replicas — re-checked after a settle window, because
a *late* grant is precisely the bug. Since 0.1.3 it also waits for the council to record why
(`max_apps`), because an unplaced app with no stated reason was the other half of the problem
(Chapter 2). When a test can't say what mechanism it's testing, check whether the mechanism
exists.

The placement case rounds out the set: it swept per-node status errors into "not hosting"
(`unwrap_or(false)`) and only ever asserted the *negative* — no wrong node hosts the replica.
An unreachable node is the likeliest home of a misplaced replica, and a sweep that can't see
it proves nothing. It now returns `Unknown` on any node it can't inspect and asserts the
positive: the set of hosting nodes is exactly the labelled one.

## The gate that runs on real hardware

A unit test is only as honest as its fixture. If you invent the shape of the world and then
assert your code handles that shape, all you've proved is that your code agrees with your
imagination. Two bugs slipped through exactly this way, and the thing that caught them was a
final acceptance gate that ran the whole programme against the real world before we called it
done.

The first was a chaos fault that did nothing. Reliaburger can inject a DNS NXDOMAIN fault, so
you can test how your app behaves when a dependency stops resolving. The fault wrote its
target into an eBPF map. The unit tests wrote to that map and read it back, and everything
agreed. But DNS resolution had long since moved to a userspace resolver, and that resolver
never looked at the map. So the fault wrote a note nobody would ever read. Every test passed;
the feature was a placebo. The fix moved the fault into the userspace resolver, where DNS
actually happens, and the test now drives a real query through the resolver and asserts it
comes back NXDOMAIN. Ask the thing that answers, not the thing that used to.

The second only showed up on an actual Mac. Apple's `container inspect` tells you whether a
container is running, and after a self-upgrade Bun re-adopts its surviving workloads by asking
exactly that. The parser had been written against a guessed JSON shape -- `State.Status`, an
object -- and the fixtures matched the guess, so the unit tests were green. The real `container`
CLI returns an *array*, and puts the status at a lowercase top-level `status`. On real
hardware the parser matched none of its paths, decided a running container was "unknown", and
declined to adopt it. No fixture could have caught this, because the fixture *was* the bug.
Only `make test-apple`, run on Apple silicon, exercised the real CLI -- so that's where it
surfaced, and where we captured the true schema and pinned the fixtures to it.

It happened again a few weeks later, the other way round (#1535). Apple's
`container` 1.x moved the state into an object, `status.state`, and the
addresses under `status.networks`, and an absent name became a failed command
saying `Error: container not found: <id>` where 0.x had printed `[]`. The
fixtures still pinned the 0.x shape, so they stayed green while the real CLI
gave "unknown container state" again. The parser now probes both shapes,
newest first. The absence rule took more care: Chapter 14's adoption treats a
failed inspection as "we don't know", never as "gone". So we accept exactly
one failure as absence, the line that names our own container, and a test
checks that the same message naming any other container, or any other error,
still refuses.

Neither bug was subtle once you saw it. Both were invisible from inside the test suite,
because both suites tested a model of the world rather than the world. That's the whole reason
the acceptance gate exists: run the portable suite, then the cluster and upgrade suites
in-process, then the privileged Linux suite in CI, then the Apple suite on a real Mac, and
only *then* believe the green. A passing test earns trust in proportion to how much of the
real world it touched.

## Coverage is a map, not a target

`cargo-llvm-cov` instruments the compiled programme and records which source regions execute.
Our `make coverage` runs the portable suite once under instrumentation and writes an LCOV
report; `make coverage-html` turns the same counters into HTML when someone wants to read them. On Linux CI that same run is the test gate, so we don't pay for the suite twice. The first combined Linux CI measurement covered
79.65% of lines, so CI started at 78.65%, one percentage point lower, and can ratchet upwards. It took until November for anyone to turn the ratchet. By then the suite covered 88.60% of lines, so the floor sat ten points under it, and a new subsystem with a fifth of its lines tested would have passed. The floor is now 87.60%, and every minor release reads its last `portable Linux` run and raises the floor again if coverage has risen (#2487). A floor that only goes up is only useful if somebody pushes it.

Instrumented programmes write their counters to a `.profraw` file as they exit. Our
crash-recovery tests SIGKILL instrumented Bun processes on purpose, and one day a kill landed
mid-write: every test passed, then `llvm-profdata` refused the truncated file and failed
the whole report. The report steps now pass `--failure-mode all`, which skips an unreadable
profile with a warning and only fails when none can be read. Skipping one killed process's
partial counts can pull coverage down a hair. It can't push it up, so the floor still means
what it says.

Those files add up. cargo-llvm-cov names each one after the process that wrote it (`%p`, the
pid, in LLVM's pattern), and nextest runs every test in its own process, so every test leaves
a profile behind. The lib tests' binary is big, and each of its processes writes 5 MB of
counters. That came to 44 GB on a hosted runner that starts with 74 GB free. On
18 November 2026 the runner lost contact with GitHub three times, with no log. A watcher on a
run that passed showed memory was fine, and free disk down to 5 GB. A slower runner fills it.

LLVM can merge as it goes instead: drop `%p` and every process of one binary adds its counts
into a small pool of shared files. We tried that and didn't take it. A process killed halfway
through writing leaves the pool file truncated, and after that every later process fails to
merge into it, so one SIGKILL from a crash-recovery test would silently throw away thousands
of tests' coverage. So the job makes room instead. It deletes the runner image's Android,
.NET, Haskell and other SDKs that nothing here uses, stops nextest if free disk drops under
2 GiB, and fails its report when the low point is under 10 GiB. A shrinking margin now turns a
step red with a number on it, long before it costs us a runner.

That wasn't the end of it. The next run freed 27 GB, kept 48 GB to spare, and still lost its
runner. Memory was the other half. The crate's lib tests compile in one rustc that peaks at
12 GB, and the lib on its own takes another 7 GB. Both need only the dependencies, so any
parallel build starts them together. In the Lima VM, under a runner's 14 GiB and 3 GiB of
swap, four jobs and three jobs ran out and the kernel killed the lib tests' rustc. Two jobs
didn't help: the same pair still overlapped, filled the swap and stalled for minutes. On the
runner nobody dies. We'd shielded it from the OOM killer, so the host pages instead, the
runner's heartbeat stops, and GitHub gives up on it. So the coverage build went to one job
at a time: the peak is 12 GB and nothing swaps. It costs time, about three times as long to
build in the VM. The watcher also logs swap and the kernel's memory-stall figure, and stops
the build if available memory stays under 512 MiB for a minute while swap is in use. Paging
hard is now a failed step with a log, not a vanished runner.

The Ubuntu 26.04 job had been losing runners the same way, and on 20 November one finally
came back with a log. Its build had been compiling the lib and the lib tests together when the
host went quiet for 34 minutes. Available memory had dipped to 1 GiB and the host had started
to swap; then the watcher, which samples every five seconds, wrote nothing at all. When the
step's own `timeout` ended it, the load was 41 and every task had spent 98% of the last ten
seconds waiting on memory. The kernel stacks
the job printed on failure gave the answer. The writeback thread was stuck in
`dm_snapshot`'s `wait_for_in_progress`, and `df` showed `/` on `/dev/mapper/cow-root`. That
runner had come up with its root on a device-mapper snapshot and no swap. So our "give the
compile swap" step put an 8 GiB swap file on the snapshot. Each page swapped out was a write
the snapshot had to copy first, and that copy needs memory, which was exactly what the host
had run out of. All 70 passing runs from 15 to 20 November had the plain `/dev/root` and kept their
image's 3 GiB swap file. Now `scripts/ci/give-swap` refuses to put swap on device-mapper,
`make test-linux` builds the lib tests on their own before the lib, so the two big rustc
processes never overlap, and the watcher gets a third trigger: a "full" memory stall of 60% or
more, held for 30 seconds, stops the build whether swap is in use or not. Passing runs peak at
49% for one ten-second sample. None of that helps a host that freezes outright, because the
watcher freezes with it. That case is why the step's own `timeout` stays.

The same day the 24.04 job, which had none of those guards, lost two runners of its own. We
went back through every CI run of the past week to see where. All three of its losses since
15 November came in one step, "Prove rootless port adoption", and in no other. That step runs
`make test-rootless-runc`, and in CI it's the job's first build, cold on a train or a pull
request. Its recipe didn't have the split build `make test-linux` had just been given, so the
lib and the lib tests compiled side by side again. It has the split now, and the job has the
26.04 job's guards: the shield, swap, the watcher with its three stops, and a limit on every
heavy step inside a longer job limit, so a hang fails one step and the rest still report.

A step limit has a catch: when it fires, it kills the processes we wanted to look at. So the
watcher now takes snapshots on a schedule. `scripts/ci/runner-snapshot` prints memory, swap,
the pressure-stall figures, which tests nextest is running and for how long, the process
tree, the kernel stacks of every stuck task and test binary, and the end of the kernel log.
The 24.04 job takes one every five minutes from minute 20; the 26.04 job takes one at minute
36, past every passing run and before its tests' own 40-minute `timeout`. Each snapshot gets
its own file, so a later one can't overwrite the one taken before a kill, and the job's last
step uploads them all. A host that freezes outright still keeps nothing, but a hung step now
leaves a picture of itself from a few minutes before it died.

In the worst week we'd made the 26.04 job advisory: it still ran, but its failure only
warned, so a lost runner couldn't block the merge queue. Once these guards reached the trains
on the evening of 20 November, we counted again. Up to 23 November the 26.04 job ran 59 times
on `main` and the trains without being cancelled for a newer push, and passed all 59 in 23 to
34 minutes; the 24.04 job passed 58 of 58 in 25 to 37. Thirty-one of those runners came up
with `/` on the device-mapper snapshot that had frozen a host, so `give-swap` added nothing,
and they ran on the image's 3 GiB of zram or on no swap at all. No run came near a stop: the
lowest free memory in any of the 117 was 0.7 GiB, and the kernel killed nothing outside the
tests' own memory-limited cgroups. No 26.04 snapshot has fired yet, because no passing run
reached minute 36. So the job is required again.

The crate kept growing, and "no swap at all" stopped being enough. On 1 December the 26.04
job failed three times in one day, each time within five minutes of starting: the kernel killed the
one rustc building the lib tests at 15.2 GB resident, on a 15.7 GB runner with `/` on the
snapshot. Runners with swap built the same commits and paged 0.8 to 2.6 GB out at that peak.
We measured that rustc in a Lima VM with CI's toolchain and flags. It peaked at 15.6 GB with
four jobs, and the obvious knobs barely moved it: two jobs gave 14.8 GB, one job 14.1 GB at
80 seconds more, no debug info at all 14.9 GB, and 64 or 1,024 codegen units 14.9 and 15.4
GB. Most of that memory is the compiler's picture of the whole crate, built before code
generation starts, so cutting the code into more or fewer pieces doesn't shrink it. The host
needed swap that never touches the snapshot. That's zram: a block device in memory that
compresses whatever is written to it, so a page swapped out costs a fraction of its size and
no disk write at all. Some 24.04 runners on the snapshot already came with 3 GiB of it, and
used it. Now `give-swap` sets up zram wherever `/` is on device-mapper, installing the kernel
module if the image leaves it out, at a higher priority than any swap file. In the VM, cut
down with reserved huge pages to 14.7 GB, the build was killed at 14.3 GB without it, just
as in CI, and passed with it in 4 minutes 39 seconds, with 1.7 GB in zram at the peak.

Zram later earned a second job. The coverage run keeps one profile file per test process, so
its disk use grows with both the code and the tests, and on the 0.4.0 train (12 December 2026)
it left 8.6 GiB of `/` free on a runner whose swap file sat there, under the 10 GiB floor the
job asserts. Five of the gigabytes it used were that swap file. So the coverage job now asks
`give-swap` for zram by name (`give-swap 8388608 zram`) on every runner without a separate
`/mnt`, and spends memory it was going to page anyway instead of disk it might run out of.

A third followed on the 0.4.1 and 0.4.2 trains (#3239). Twice the 26.04 job's watcher stopped
its build for a memory stall, 89.58% and then 72.46% of ten seconds held past half a minute,
while the build linked its test binaries. Its own log said this wasn't a peak: available memory
never fell under 10.5 GB. But swap on the runner's swap file grew to 3 GB in under a minute,
and the disk was 72 to 82% "full" on io pressure. Paging had queued behind the links' own
writes, so every task waited. That job now asks for zram on every runner too, so a page out
never waits on the disk, and the watcher's limit stays where it was.

Two days later the floor fired again, twice in a row: 9.5 and then 10.0 GiB free, against
26 GiB on `main`. The resource log made it plain where the space went. Free disk sat flat
through the build and fell by about 100 GB in the thirteen minutes the tests ran, which is
some 12,000 profiles of about 8 MiB each. Deleting more of the image would buy a few
gigabytes, gone again a few hundred tests later. The profiles themselves are mostly zeros:
each one holds a counter for every line of the binary, and one test touches a sliver of
them. zstd at its fastest level shrinks one to 27% of its size, and still to 27% when it
works in btrfs's 128 KiB pieces.

So the job now mounts `target/` as a btrfs file system with `compress-force=zstd:1`, kept
in a sparse file on `/` (`scripts/ci/compress-target`). The compiler, nextest, the coverage
owner and `llvm-cov report` read and write the same files as before; only the disk under
them sees the compressed bytes. That matters here, because the owner pins what the coverage
run does, and a merging step between the tests and the report would be a change to the
evidence, not to the disk. `compress-force` and not plain `compress`, because btrfs gives up
on a file whose first blocks don't shrink, and a profile opens with its function records,
which barely do. It's best effort: with no btrfs module, or a mount that fails, `target/`
stays a plain directory, and the 10 GiB floor is still there to say so.

Coverage finds unvisited code. It does not tell us whether an assertion is useful, whether a
webhook test accidentally exercised startup, or whether a five-second performance limit is
portable. The audit found all three in a suite with lots of coverage. Read the uncovered
lines, but read the covered tests too.

## Examples are tests when we run them

Twenty-one configuration files sat under `examples/`. The Make target labelled itself a
dry-run, then called `relish apply` without `--dry-run`, discarded both output streams and
reported every file as broken because no agent was running. It managed to test the absence
of Bun 21 times. Two configs really were stale, but the useful errors went into the same
bin.

The repaired check sends every file through the real parser, validator and planner, and
keeps a failed command's diagnostic. Successful plans stay quiet. It started as a Makefile
target that paid for its own `cargo build`; it's now `tests/examples.rs`, an ordinary
integration test that finds the binary through `env!("CARGO_BIN_EXE_relish")`. Cargo sets
that variable at compile time to the path of the `relish` it built for the tests, so the
check costs nothing extra and runs on every platform `make test` does. It catches the same
drift a reader would hit after copying an example.

The docs are examples too, and for a long time only the five-minute tour was checked. The
audit found the manual telling operators to run `relish events` three times (there's no such
command yet), a whitepaper join transcript missing the `--node-id` that `join-token create`
requires, and a dozen TOML blocks that failed validation because a sub-table like
`[app.api.health]` had no app around it. The manual is compiled into `relish`, so those
mistakes shipped inside the binary. `tests/suite/doc_snippets.rs` now reads every fenced
block in the manual, both READMEs and the whitepaper. Shell blocks have each `relish`
invocation run under `RELISH_PARSE_ONLY=1`. TOML blocks go to the type that really reads them:
`Config` plus `validate()` for workloads, `NodeConfig` for node tables, the scenario loader
for `[[step]]` files. Inline `` `relish …` `` spans in prose must at least name a real
subcommand with real flags. Finding the commands means reading a little shell, and slice
patterns make that short:

```rust
match rest {
    [first, tail @ ..] if first == "sudo" || first == "export" || is_assignment(first) => {
        rest = tail
    }
    [limactl, shell, _vm, tail @ ..] if limactl == "limactl" && shell == "shell" => {
        rest = tail
    }
    _ => break,
}
```

`tail @ ..` binds the rest of the slice to a name, so peeling `sudo` off the front is a
pattern, not index arithmetic. A block that can't parse has to say so on the line before its
fence: `<!-- snippet: fragment -->`, or `planned #N` and `pending #N` naming an open issue.
A `pending` block is still checked and must still *fail*, so the marker can't outlive the
issue. Markdown renderers drop HTML comments, and so does `relish manual`, so readers never
see them.

We apply the same rule to platform promises. The `ebpf` Cargo feature can be selected on
macOS even though Aya and the kernel hooks exist only on Linux. An Aya-using branch therefore
needs both conditions:

```rust
#[cfg(all(feature = "ebpf", target_os = "linux"))]
mod maps;
```

You have met `#[cfg]` already. `all(a, b)` is its Boolean AND: the compiler includes the
item only when both predicates are true. The matching fallback uses
`not(all(...))`, so an all-feature macOS build still gets the unsupported stub. Hosted macOS
now runs the all-target, all-feature Clippy command. That's a compile-time check of the
boundary, not a hopeful comment saying the code is portable.

## A pipeline you're willing to wait for

By the time the review tiers landed, a green push took half an hour and about 212
runner-minutes, and more than half of those minutes went to runs that a newer push had
already cancelled. Nobody waits half an hour for feedback. They push again, which cancels the
run, which makes the wait longer. So we measured where the time went before touching anything.

Two-thirds of it was compiling. The portable suite, which takes five minutes to
run, ran seven times per push: default and no-default features in three jobs, plus macOS. The
only default feature is `kubernetes`, and nothing in the code depends on it being *off*, so the
four no-default runs repeated the same tests to prove the crate builds without one
dependency. A second `clippy --no-default-features` proves that in seconds. The coverage job
compiled and ran the suite again under instrumentation, beside the uninstrumented run it
duplicated. The 10,000-member scale test had its own 21-minute release build, because
everyone assumed it was slow. Timed in a debug build, it took 1.3 seconds.

The rest of the fix follows one idea: build once, then fan out.

- **One instrumented run.** Portable Linux runs the suite once under `cargo llvm-cov`, and that
  single run is the test gate, the coverage floor and the JUnit report.
- **One build for the acceptance suites.** A `build-tests` job compiles every test binary and
  packs them with `cargo nextest archive`. The cluster, upgrade and wall-clock jobs download
  the archive instead of each spending nine minutes compiling all 75 binaries to run a dozen
  tests. It works because GitHub checks the repository out at the same path in every job, so
  the paths that `env!("CARGO_BIN_EXE_bun")` baked into the test binaries still point at real
  files after extraction.
- **One cache per build, saved from `main`.** Thirteen per-job caches overflowed GitHub's
  10 GB limit, so every pull request evicted the last and most jobs started cold. Jobs that
  build the same profile now share a key, and only `main` writes it. We thought about letting
  release trains write too, then read the logs: a train's macOS job already restored main's
  cache on a full match. rust-cache builds the key from the toolchain, the environment,
  `Cargo.lock` and `Cargo.toml` (ignoring version numbers), so a branch with main's
  dependencies hits it. Most of the build is our own crate, and that is never cached.
- **One Clippy pass on macOS.** The `lint` job runs Clippy twice on Linux, with every feature
  and with none. macOS only needs the first pass. Its own code is behind
  `cfg(target_os = "macos")`, and no feature switches it off, so the all-features pass covers
  it. Code that only the no-features pass compiles depends on a feature alone and builds the
  same on Linux. Dropping the second pass on macOS saves about three minutes.

Building once still left a repeated cost. Each acceptance suite is a Make owner that runs
nextest twice: `list`, to record which tests it selected, then `run`. Both passed
`--archive-file`, so both unpacked the whole 2.9 GB archive. Four owners made eight
extractions in `acceptance`, and the one cluster owner made two. On one October run those
extractions took six minutes and 43 seconds, and only one per job was needed.

Now each job extracts the archive once, in a step of its own, before any suite starts:

```sh
cargo nextest list --archive-file tests.tar.zst --extract-to . --extract-overwrite \
    --workspace-remap . --list-type binaries-only --message-format json
```

`--list-type binaries-only` extracts and reads the archive's metadata without starting a test
binary. The suites then use nextest's build reuse instead of the archive: `--binaries-metadata`
and `--cargo-metadata` point at the two JSON files the extraction left in `target/nextest`,
and `--target-dir-remap target --workspace-remap .` say where the build and the workspace
live now. The Make recipes still choose the tests and own their prerequisites. Only the
source of the executables changed.

Our first attempt (#933) didn't survive hosted CI. It treated the extracted tree as
untrusted: it hashed every extracted file into a receipt and had each owner rehash the lot
before discovery, between discovery and execution, and afterwards. That's several passes over
gigabytes of test binaries, which could easily eat the time we were trying to save. It also
never ran a test. Its list of allowed paths expected only the two metadata files under
`target/nextest`, and a real archive also carries `target/nextest/libdirs`, the Rust standard
library the binaries link against. Both jobs stopped at "invalid immutable archive payload
path".

So what does the evidence actually need? The extracted tree lives in one job on one runner,
and nothing outside that job can write to it. The job checks the archive's hash against the
build job's output once, before extracting. Then it writes a small receipt: the archive's
digest, the extraction command, and the digests of the two metadata files. The workflow
passes the receipt's digest to each suite as a trusted step output. Each suite checks those
two small files before it lists anything, and its sealed evidence carries the receipt. When
the evidence gate aggregates, it checks that the suite reused exactly that metadata, from
the builder's archive, with the same nextest. A suite that opened the archive again, or
named different metadata, fails the gate. It's the same chain as before, archive to suite,
with no multi-gigabyte rehashing.

The local recipes work the same way, by the way: `make test-upgrade-node` followed by
`make test-upgrade-cluster` shares one `target` directory too.

Building once also meant downloading once per job, and that turned out to be the fragile
part (#977). The archive held all 47 binaries, 3.0 GB, and `actions/download-artifact` fetched
it in anything from 33 seconds to almost five minutes. One download took 13 minutes and pushed
`acceptance` past its limit, so we gave each attempt five minutes and one retry. That made
things worse in a way we didn't see at first. On a slow runner both attempts ran out of time,
and the retry started again from the first byte. In one run the cluster job failed this way
three times in a row, while the acceptance job next to it fetched the same archive in 35
seconds. The action logs nothing while it transfers, so a slow download and a hung one looked
the same.

So we fixed the two things that made a slow runner fatal. The archive now holds only the
twelve test binaries those jobs run, plus the `bun`, `relish` and `testapp` they launch, which
Cargo builds for any integration test. A test reads the make targets' `binary(...)` filters and
fails if a suite names a binary the archive lacks. And a small script,
`scripts/ci/fetch_artifact.py`, fetches the archive instead of the action. Each attempt asks
for the bytes it doesn't have yet with an HTTP `Range` header, so a dropped connection resumes
rather than restarts. An attempt is abandoned only after a minute without a single byte, not
after a fixed wall-clock limit, so a slow but steady transfer finishes. It logs its progress,
so the next slow runner tells us how slow. One detail bit us in the tests: Python's
`response.read(1 MiB)` waits for the whole megabyte, so the bytes that arrived before a stall
were thrown away with the timeout. `read1` returns whatever has arrived.

The last piece is choosing what a run needs. A small script diffs a pull request against its
base and sets three outputs, and every expensive job asks one of them:

```yaml
  cluster:
    needs: [changes, build-tests]
    if: needs.changes.outputs.heavy == 'true'
```

`needs` makes a job wait for others and gives it their outputs; `if` skips it when the
expression is false, and a skipped job counts as passing. A pull request that touches only
book chapters sets `code` to false and runs no Rust at all, unless it touches chapter 2 or 4,
the READMEs or the manual. Those count as code, because `documentation_first_run` checks
their snippets and the manual is compiled into `relish`. A pull request stacked on another
branch skips the acceptance suites unless someone labels it `full-ci`; it gets them when it
targets `main`. From 0.1.4 on, each release collects its pull requests on one `release-*`
merge-train branch, and from 0.2.1 those pull requests get a lighter set, for reasons the next
section explains. Benchmarks run on `main`, nightly, and on changes to the code they measure.
The gossip numbers gate nothing. The task-array benchmarks gate on a regression, measured
against the baseline the last `main` run saved. Why not Criterion's own few per cent? Because a
hosted runner is a different machine every night, and a gate that trips on the runner's mood
is just another flake.

At first the gate was absolute: fail when any benchmark is more than twice as slow as the
baseline. That held until the night of 12 October 2026, when five runs in a row failed it,
on `main` and on the 0.2.1 train alike, and then blocked the 0.2.0 candidate build three
times. Every benchmark was 1.4 to 2.1 times slower, including `index_set/insert_sequential_1m`,
at 2.07 in each run, and nobody had touched that code. The runner was slow, not our code. Once
the merge queue requires the final gate, that's every merge and every release blocked by a
cloud provider's bad night.

So now each run measures its own runner. `bench_baseline.py` takes each benchmark's ratio to
the baseline, then divides it by the median ratio of the *other* benchmarks in the same run. A
uniformly slower machine cancels out, and a benchmark fails only when it's more than twice as
slow as the rest of its run. We kept the real numbers from those five runs as a test fixture:
the worst of them, a 0.1 ms JSON encode at 2.93 times the baseline, comes out at 1.86 against
the rest, and passes.

It passes, but only just. At a tenth of a millisecond, timer resolution and one unlucky
context switch move that benchmark more than any change to the encoder would, and 1.86 is
uncomfortably close to two. So `state/json_encode_1m` became `state/json_encode_1m_x64`: each
iteration encodes the same finished 1M-task state 64 times, which puts the mean at a few
milliseconds. It still measures one thing, JSON encoding of task-array state, and the
throughput still counts encodes, so its per-encode figure stays comparable by eye:

```rust
const JSON_ENCODES: usize = 64;
group.throughput(Throughput::Elements(JSON_ENCODES as u64));
group.bench_function("json_encode_1m_x64", |b| {
    b.iter(|| {
        (0..JSON_ENCODES)
            .map(|_| serde_json::to_vec(&finished).map_or(0, |bytes| bytes.len()))
            .sum::<usize>()
    })
});
```

The closure returns the total bytes rather than nothing, so the compiler can't decide the
encodes are unused and optimise them away; Criterion's `iter` feeds the return value through
`black_box` for exactly that reason. `map_or(0, ...)` turns each `Result` into a length, with
0 for an error that never happens here, and `sum::<usize>()` uses the turbofish to say what
type the sum is.

Why rename it, rather than keep the name? Because the gate matches benchmarks by name. Under
its old name, the first run after the change would have compared a 64-encode workload with
`main`'s one-encode baseline, seen a ratio of about 64, and failed. A new name has no baseline,
so `bench_baseline.py` reports it as "new" and gates nothing; the old name is simply absent,
which isn't a regression either. The first `main` run after the merge records the new
baseline, and every run after that is gated as usual. `make test-ci-scripts` pins both halves
of that against the 12 October runs.

Two details came from the same data. First, a fast runner never tightens the bound: the median
counts as at least 1. Two earlier runs that day had fast CPUs and a slow disk, with the median
benchmark at 0.82 and the storage one at 1.66. Divided by the median, storage would have been
2.05 and failed a run that was fine. Second, a slow runner and a change that slows down most of
the suite look exactly the same from inside one run, and the median would quietly absorb that
second one. So the run also fails when its median ratio is above two. That's the old absolute
gate, asked of the median rather than of every benchmark, so the new gate passes everything the
old one did.

The median takes care of a slow machine. It can't take care of a slow minute. On 13 October,
`storage/ledger_and_index_64k` failed twice in one day, once at 2.89 times its baseline, on pull
requests that never touched storage, and passed on each re-run. That benchmark writes a ledger
and a result index for 64k tasks to a temporary directory, so it's at the mercy of the hosted
runner's disk, and a disk that stalls for a few seconds during one benchmark slows that benchmark
alone. The rest of the run is fine, so the median can't see it.

A real regression is repeatable. A stall isn't. So when a benchmark is over the limit, the
gate measures it once more, on its own, and fails only when it's over the limit both times:

```python
def criterion_filter(names):
    return "^(" + "|".join(re.escape(name) for name in sorted(names)) + ")$"
```

Criterion runs every benchmark whose name its filter matches *anywhere*, so the filter is
anchored at both ends: `executor/process_true_256/1` mustn't drag in a `/16` sibling. The
re-run costs a minute or so, against an hour of re-queuing a merge train. The run's median
isn't re-measured: re-running the whole suite would double the job, and a whole-run slowdown
is exactly what a disk stall *doesn't* cause. The step summary shows both measurements of
anything it re-measured, so a benchmark that passed on its second try is still visible to
anyone reading the trend.

Measuring twice assumed the stall was brief. It isn't always. In the 0.2.1 merge queue the
storage benchmark came out at 3.20 times the rest of its run, and at 2.93 on the re-measure a
few minutes later: that runner's disk was slow for the whole job (#1038). We went back through
every `criterion-task-arrays` artefact we still had, 179 runs over a week. Eight failed on this
benchmark alone, and in none of them was any other benchmark above 1.11 times the rest. The
giveaway was inside each failing benchmark: its ten Criterion samples ranged from about 15 ms to
as much as 134 ms, where a healthy runner keeps them within a few per cent. Most of the
benchmark's time goes on fsyncs, so what it really measures is the disk.

We had three ways out. Normalising it against a disk-bound reference in the same job sounds
like the median trick again, but the samples rule it out: the disk changes speed several times
over within one benchmark's few seconds, so a reference measured just before or after sees a
different disk. Dropping the benchmark from the gate would stop the failures and also stop it
catching anything. So we split it. A twin, `storage/ledger_and_index_64k_tmpfs`, does exactly
the same writes in a directory on `/dev/shm`. That's tmpfs, a filesystem held in memory, where
an fsync returns at once, so what's left to measure is encoding, writing and indexing the
records, which is what a change to the ledger code can actually make slower. The twin is
gated like any other benchmark. The on-disk original is passed to `--report-only`: the summary
shows its ratio, marked "report only", but it can't fail the run, isn't re-measured and isn't
counted in the median the others are measured against. The one regression this no longer
catches is a change that adds fsyncs, since those are free on tmpfs. It still shows up in the
on-disk ratio for anyone reading the summary, but nothing fails on it. We accepted that: until
the disk under the runner is steady, a gate on fsync time is a gate on the runner's disk.

Why the median of the suite, and not a dedicated reference workload, a fixed loop measured
alongside? We looked at it. Benchmarks bound by CPU, process spawning and disk speed up and
slow down independently (2.07, 1.35 and 1.34 in the same run), so the verdict would hinge on
which kind of loop we picked, and on that one loop's own noise. A new workload would also have
no history to test against, and no entry in `main`'s baseline until the train landed.

Speed is only half of it. A flaky suite teaches everyone to press "re-run" without reading,
and then a real race looks exactly like noise. Our retries stay at zero, so a failure that
passes on a re-run goes into a register (now `docs/flakes.md`) with its cause the same day. Of
the seven we chased down, three were product races, not test problems: a node back from a
fault spread stale suspicions about healthy peers, a rollout interrupted by a crash dropped the
reservation its own retirement needed, and a two-second kill deadline was too short for a busy
host. We fixed those in the product. Pressing re-run would have hidden all three.

A register rots too. By 0.2.0, fourteen open rows pointed at one issue that had closed a week
earlier, so nobody owned them. Now a nightly job reads each open row, asks GitHub whether its
issue is still open, and fails when one isn't. Closing an issue no longer quietly orphans
its flakes: either the row says Fixed (with a loop that used to fail and now passes), or it
links a successor. Re-running those loops for the register paid for itself straight away:
one test whose old cause was fixed failed twice in a hundred runs for a new one, a stop that
races the child's own exit on macOS.

The check had a blind spot of its own: it only read rows marked "Open". By November the
register had 281 rows and not one of them said "Open", so the nightly job checked nothing
and passed in seconds. A row saying "Not reproduced; recheck if it recurs" needed no issue,
and so had no owner. Now four words close a row out: Fixed, Not a defect, Infrastructure
and Superseded. Any other status leaves the flake unresolved, and the row needs an issue
(#2491). The first run found nine rows that didn't fit, and every one of them was done; they
had just said so in their own words.

Some flakes are tests that quietly share the machine. The port allocator skips any port
something on the host already listens on, so a published port never shadows a host daemon.
Its bookkeeping tests built the allocator the same way, over the fixed range 10000 to 10003,
and one failed on a macOS runner with the range "exhausted" after only two allocations
(#1711): something else held one of those ports. Those tests now opt out of the probe with
`without_host_probe()`, because they check counting, not the host. One test keeps the probe,
and it binds an ephemeral port itself first, so the port the probe must refuse is one the test
holds, whatever else the runner is doing.

### Light checks on the train, everything in the queue

By 0.2.1 the waiting was back. Every pull request into a train got the whole of CI, and a
release had a dozen of them in flight. We timed twelve runs: 45 to 55 minutes of wall time.
Runner queueing was mostly under ten minutes, so the runners weren't the problem. Portable
macOS was the critical path in almost every run, at 35 to 49 minutes, then acceptance at about
34. Everything else finished in about 15. Inside the macOS job, compiling the test binaries
took 27 minutes; running them took seven.

So we asked what a pull request into a train actually needs to prove. That it compiles, lints
clean on stable and on the minimum compiler, and passes the portable suite with the coverage
floor. Portable Linux does all of that in about 15 minutes. macOS, the privileged and cluster
suites, upgrades and benchmarks still have to pass, but on what lands, not on every draft of
it. `select-jobs.sh` now gives a pull request into `release-*` a fourth output, `macos=false`,
along with `heavy=false`. The full set runs in GitHub's merge queue, on the batch merged onto
the train before any of it lands (and, until November, again on the push to the train). A `full-ci` label still
buys the whole set on the pull request, and the gate PR into `main` (its head is a train) gets
it too.

Two things had to stay true. First, the evidence gate mustn't get weaker. It used to need only
the evidence owners, so a failed `lint` job wouldn't have stopped it, and the merge queue can
require exactly one check. `ignored-test evidence` now waits for every other job,
fails when any of them failed or was cancelled, and still runs the owner checks. The
aggregator accepts a light selection only when the run's own event is `pull_request`. A push,
a merge-queue group or a manual run must show every owner, whatever select jobs said. In the
queue, evidence binds to the temporary commit the queue built
(`github.event.merge_group.head_sha`), exactly as a push binds to its own commit.

Second, macOS had to get quicker, because the queue now waits for it. We split it into three
jobs with nextest's `--partition hash:K/3`. Why hash and not `count`? `count` deals each
binary's tests out in turn, so adding one test moves every later test to a different shard. A
hash keeps a test where it is, so "it failed in shard 2" stays true tomorrow and reproduces
locally. The cost is a slightly uneven split, and with seven minutes of tests between three
shards that's seconds.

Three jobs means three envelopes, and that opened a new way to cheat: two shards that both
skip the same test would each look complete. The merge closes it. A partitioned
`nextest list` still names every test, marking the ones it left to other shards as a
mismatch with reason `partition`, so each shard's list carries the whole suite. The gate
checks that the three lists name the same tests, that no test ran in two shards, that every
test ran in one, and that the required cases add up. Each shard's seal names its shard, so one
envelope can't be uploaded under another's name. A shard re-run on its own after a failure
keeps the attempt number GitHub gave it, so the check that one job's owners share an attempt
treats each shard as its own job.

Did splitting pay? Less than we hoped. The first full run with shards ran each shard's tests in
under three minutes instead of seven, but each shard still compiled the whole suite
for 38 minutes, so a shard took 42 to 44 minutes against the 45 before. That's level with
acceptance, so macOS is no longer the only critical path, and no further. Three macOS jobs
also wait longer for runners: one shard queued for 28 minutes behind other pull requests.
The real win is the light set. A pull request into a train no longer touches macOS at all,
and hears back in 15 to 20 minutes instead of about 50. Making macOS itself faster means
compiling once, not testing in parallel.

It turned out each shard wasn't even compiling once. It compiled twice. `make test` first runs
`make warm-executables` (the #722 step in chapter 14), and that ran `cargo build --bins`. A
plain build resolves features without the dev-dependencies, and one of them turns on
`proc-macro2`'s `span-locations`. So when nextest's `cargo test --no-run` came next, it saw
different features and rebuilt `proc-macro2`, `syn`, every proc macro, the library and all
three binaries. That's 8 to 10 minutes on a 3-vCPU `macos-15` runner, and the rebuild also
replaced the binaries the step had just warmed. The fix is one line: the warm step now runs
`cargo test --no-run` itself, and nextest finds everything fresh
([#846](https://github.com/reliaburger/reliaburger/issues/846)). Across nine full runs before
the fix, shard jobs took 23.6 to 46.1 minutes, and the slowest shard in a run had a median of
about 41.6. On the first full run with the fix, the shards took 31.0, 34.3 and 35.8 minutes,
and the step that builds and runs the tests took 29 to 35. That's one run, not a median, but
the slowest shard came in about six minutes under the old median. macOS is still the longest
job in the set, a few minutes longer than acceptance's 26.5 to 32.6, and what's left is the
compile itself.

The `full-ci` label turned out to be the leak. Most train pull requests touch privileged
Linux, the cluster or acceptance, so most of them wore it, and each one then asked for three
macOS runners that queued for over an hour. So on a pull request into a train, `full-ci` now
means every heavy job except macOS: select jobs says `heavy=true, macos=false`, and the
aggregator calls that selection `train-full`, accepted, like the light set, only when the
event is `pull_request`. The queue and the push to the train still demand all three shards.

That still left the pool running dry. The organisation's plan runs five macOS jobs at once,
and a full run takes three, so two full runs at once is already one too many. Over 60 runs
from 25 to 28 October the shards queued a median of 0 minutes, but 24 at p90 and 47 at
worst, and on 28 October one pull request's shards waited 70 to 90 minutes. Counting where
the runs came from showed a duplicate: every merge into a train started two full runs on the
same code, the push to the train and the gate PR's `synchronize`, six macOS jobs per merge.
Dependabot and ordinary pull requests into `main` took more slots for code that had nothing
to do with macOS ([#1443](https://github.com/reliaburger/reliaburger/issues/1443)).

The rule now is that macOS runs where it can find something Linux can't. Every push, to a
train or to `main`, and the nightly still run all three shards, so no commit lands without
them, and the candidate build demands them. The gate PR gets the light set on each push,
because the train's commit has just passed everything; at code freeze the maintainer labels
it `release-gate`, and from then on it runs everything and the evidence gate refuses it
without every owner. Any other pull request gets macOS only if it touches macOS-specific
code, or someone labels it `macos`. "macOS-specific" is a list of paths (the Apple runtime,
the installers, the demo scripts) plus any Rust file holding a `target_os = "macos"` cfg on
either side of the change, so deleting macOS code counts too. `select-jobs.sh` reads that
with `git show` into a variable and matches it with `case`, not `git show | grep -q`: under
`set -o pipefail`, `grep -q` exits at its first match, `git show` can die of `SIGPIPE`
writing the rest, and the pipeline then reports failure for a file that matched.

"The maintainer labels it at code freeze" is a habit, though, and a habit is what the audit
of November 2026 found doing the work of a lock
([#2483](https://github.com/reliaburger/reliaburger/issues/2483)). `main`'s ruleset forbade
deleting the branch and rewriting its history, and nothing else: no required check, no required
pull request. An unlabelled gate PR ran the light set, went green, and its merge button worked.
There are two halves to fixing that. The code half is ours: the evidence gate now refuses a
`release-*` pull request into `main` that's out of draft and has no `release-gate` label, with
a message saying to add it, and `open_train.py` opens the gate PR as a draft. The other half is
a repository setting, a ruleset that makes `ignored-test evidence` a required check on `main`,
and changing who may merge what is the maintainer's call, not an agent's. So the runbook now
says which ruleset enforces each sentence, and gives the one `gh api` command that shows whether
it does.

Three weeks later we undid the split. By November the macOS queue was worse, not better:
over three days, 147 macOS jobs queued a median of 6.9 minutes, but 90 at p90. The job logs
said why. Shard 3 of one run spent 30 minutes compiling and 3.1 testing; on `main`, with a
full cache match, the same shard compiled for 17 minutes and tested for 2.9. Three shards
compile the identical suite three times, so a full run took three of the five runners for
about 120 job-minutes to do about 9 minutes of testing. One full run plus `build.yml`'s macOS
build took four of the five, and the next full run waited.

So portable macOS is one job again
([faster-feedback plan, F1](https://github.com/reliaburger/reliaburger/pull/1614), maintainer
decision of 6 November 2026): one compile, the lint, the whole suite and the doctests, about
30 to 50 minutes in one runner. On an idle queue that's about six minutes slower than the
slowest shard was. On the queue we actually have, four full runs fit beside the macOS build instead of one,
and a full run uses about 60% fewer macOS minutes. The evidence machinery stayed put.
`SHARDS` now says 1, the job runs `--partition hash:1/1`, which nextest treats as the whole
suite, and the gate's merge checks one list the way it checked three: every listed test ran,
and the required cases are all there. The lesson? Parallel jobs only help when they split the
expensive part. Ours was the compile, and every shard paid for it in full.

One job still took a 66-minute median, and most of what it tested was Bun. But Bun ships for
Linux only: on a Mac, the quickstart runs it inside a Lima VM. What a Mac user runs natively is
`relish`. So since 0.2.8 the macOS job builds and tests `relish` and the code only macOS
compiles, and nothing else
([#1720](https://github.com/reliaburger/reliaburger/issues/1720)). The selection is one nextest
filterset in `make test-macos`:

```make
$(NEXTEST) --lib --bin relish --test suite --test runtime_selection -E 'binary_id(reliaburger::bin/relish) | (binary_id(reliaburger) & (test(/^relish::/) | test(/^grill::apple::/) | test(/^grill::records::tests::absolute_start_time/))) | (binary_id(reliaburger::suite) & (test(/^relish_/) | test(/^user_directories::macos_/))) | binary_id(reliaburger::runtime_selection)'
```

`--lib --bin relish --test suite` tells Cargo which test binaries to build at all, which is
where the time goes: the other 38 integration test binaries never compile. `-E` then picks
tests inside them. `binary_id(...)` names a test binary exactly, `test(/regex/)` matches a
test's full path, and `&` and `|` combine them. Besides relish, it keeps the tests that exist
only on macOS, because nowhere else can run them: the Apple Container adapter, process start
times off Linux, where `relish` keeps files under `~/Library` and how Bun picks a runtime on a
Mac. Bun itself only gets a compile check, through the lint. A measurement run took 31 minutes
from a cold cache, against the 66-minute median, and 23.5 of those minutes were still compiling,
because relish's unit tests live in the library's test binary and that compiles the whole
crate. Splitting `relish` into its own crate is the obvious next move.

The evidence gate needed telling. Its manifest listed 250 finite cases as required on macOS,
and the gate refuses a run where a required case didn't run. A relish-only job runs 19 of
them. We didn't edit 231 entries by hand: `scripts/ci/macos_selection.py` parses the
filterset, evaluates it against each case's binary and test name, and keeps `portable-darwin`
exactly where the job will run the case. Every one keeps `portable-linux`. A test fails if the
manifest or the qualification matrix ever disagrees with the filterset, so narrowing what
macOS proves is a change somebody has to review, not something that happens by accident.

With macOS off the light set, portable Linux was every train PR's critical path, at about 30
minutes in the five green train PRs before
[#1723](https://github.com/reliaburger/reliaburger/issues/1723). Only about 15 of those
minutes were the build and the tests. The rest was three things the coverage run didn't need.

The doctests and the nightly-signing key test ran after it, in the same job, and took about six
minutes between them. Neither is instrumented, so neither could reuse the coverage build;
they only waited for it. They now run in their own job, `doctests and feature tests`, which
starts when portable Linux does and finishes long before it.

The coverage run ended with three `cargo llvm-cov report` calls: LCOV, HTML and the floor. Each
call merges every `.profraw` file into one profile and then reads every test binary's coverage
map again, so each cost about two minutes. One call does both jobs that matter, because
`--fail-under-lines` works with any output format: cargo-llvm-cov writes the LCOV file, then
asks `llvm-cov` for a JSON summary and compares its line percentage with the floor.

```make
$(COVERAGE_REPORT) --lcov --output-path target/coverage/lcov.info --fail-under-lines $(COVERAGE_MIN_LINES)
```

Nobody opens the HTML on a pull request, so CI writes it only on pushes to `main` and the
nightly, with `make coverage-html`, from the counters the run already left behind. The floor
didn't move, and the evidence owner still checks it: `coverage_owner.py` pins the recipe stage
by stage, so it now expects three stages instead of five, and the floor check is part of the
last one.

On the change's own pull request, portable Linux took 17.0 minutes, its coverage step 15.3
against 23 to 27 before, and the new job 5.7. Over every green train PR on the light path,
the run without runner queueing went from a median of 30.0 minutes to 19.5
([measurements](../qualification/2026-11-09-v0.2.8-train-pr-timings.md)). What an author waits
didn't fall with it: in the same days the runs queued for a median of 56.6 minutes, against
7.6 before. Timing a run's jobs from when they started, not from when it was created, is what
separates the two, and the extra job is one more runner each PR asks for when they're short.

Two smaller fixes came with it
([#1724](https://github.com/reliaburger/reliaburger/issues/1724)). `make ci` now runs its
quick checks first: formatting, the ignored-test owners and the CI scripts' own tests take a
minute or two, and a slip in one of them used to show only after Clippy and the whole suite
had compiled. Make runs a target's prerequisites in the order they're listed (unless you pass
`-j`), so the fix is the order of one line. The lint job in CI does the same, running `rustfmt`
before it restores a cache.

The other was the cache quota. GitHub keeps 10 GB of caches per repository and quietly evicts
the least recently used beyond that, and we were at 9.57 GB. A cache saved on a pull request
that has since merged can never be restored again, but it still counts, and it can push out
`main`'s, which every train PR restores. A nightly workflow now deletes caches whose pull
request is closed, whose branch is gone, or which a newer cache of the same family on the
same ref has replaced. The rule is a pure function, `stale(caches, open_pulls, branches)`,
tested on fixtures, with the `gh` calls kept at the edges so it can be tested without network access.

Then November's runner losses pushed portable Linux back up. With the coverage build at one
job at a time, portable Linux went from a median of 22.7 minutes over 13 green train PRs to 34.8 over
the next 14. Part of that was avoidable. `Swatinem/rust-cache` keys its cache on the
toolchain and `Cargo.lock`, and only `main` saved one. So the cache that paragraph protects,
`main`'s, wasn't one a train PR could use: a train changes the lock file, and no train PR
ever restored a cache. Run 44721359618 says "No cache found" and then builds every
dependency, one crate at a time, for about ten minutes. GitHub lets a pull request restore
caches saved on its base branch, so now the train's own pushes save that cache too. Pull
request and merge-queue refs still never save one, so nothing a PR builds ends up in a cache
another run trusts.

That fixed the build. It didn't fix the wait. On the evening of 20 November the 0.3.1 train
had five groups in the merge queue, and jobs sat for up to 96 minutes before a runner picked
them up. A train PR whose own jobs took 30 minutes took 70 to 110 to go green. The account
runs a fixed number of hosted jobs at once, so the question wasn't how fast a job ran. It was
who else wanted a runner.

So we counted. Over the 194 `ci.yml` runs from 18 to 20 November, 22,120 runner-minutes, a
queue group starts 20 jobs and burns about 280 runner-minutes, and the queue builds up to
eight groups at once. Three kinds of run were waste.

The biggest was the push to the train. The merge queue pushes exactly the commit its group
tested, and the run IDs prove it: in 15 of the window's 18 train pushes, a merge-group run with the
same `head_sha` had already passed every job. The push then ran all 20 again, about 4,100
runner-minutes for answers we already had. We already had a function that decides whether one
run can stand in for another: the candidate build's `ci_reuse.py`, which demands the exact
commit, the first attempt and every job green. It gained one option, `--event merge_group`,
and select jobs calls it on a train push. When it finds the queue's run, the push runs only CI
policy and the gate, and `every_job.py` accepts a push that skipped the code jobs only when
select jobs names the run it rests on, in a `tested_by` output. Anything doubtful, an API error
or a re-run that went green, runs everything, as before.

One thing that push still did was save the dependency cache from the paragraph above. So
when the train's `Cargo.lock`, `Cargo.toml` or `.cargo/config.toml` differs from `main`'s,
the push still runs portable Linux alone, for its cache. That's one job instead of twenty.

The second was groups the queue had already thrown away. When an entry fails, the queue
re-forms: it drops the groups behind the failure, deletes their `gh-readonly-queue/...`
branches and starts new ones. It doesn't cancel the dropped groups' runs. Our `concurrency`
block couldn't either: a merge-group run's group is its own run ID. Could a better key fix
it? A dropped group and its replacement share the PR number, but the number lives inside the
branch name, and workflow expressions have no way to cut a string. The base SHA in the name
changes with every re-formation. So five superseded runs kept 78 jobs and about 1,100
runner-minutes going after the queue stopped caring, two of them for over an hour.

The branch is the signal. If `gh-readonly-queue/release-1-3-1/pr-2154-09de86c7...` is gone, the
queue will never read that run's checks. `queue_sweep.py` lists the unfinished merge-group
runs and cancels each whose branch has gone. Like the cache trimmer, the rule is a pure
function over API rows and a lookup, tested on fixtures taken from that evening:

```python
def superseded(runs, branch_exists, now):
    found = []
    for run in runs:
        branch = run.get("head_branch") or ""
        if run.get("event") != "merge_group" or not branch.startswith(QUEUE_PREFIX):
            continue
        if run.get("status") == FINISHED:
            continue
        if now - parse_time(run["created_at"]) < GRACE:
            continue
        if branch_exists(branch) is False:
            found.append(run)
    return found
```

`branch_exists` answers `True`, `False` or `None`, and only a definite `False` cancels: a 502
from the API keeps the run. A finished run is skipped because a group that merged loses its
branch too.

When should it run? Every re-formation either starts a new group, a `merge_group` event, or
merges one, a push to the train, so a small workflow listening to both catches each dropped
run within a minute or so. It's its own workflow, `queue-sweep.yml`, for the same reason the
cache trimmer is: cancelling a run needs `actions: write`, and `ci.yml` is also called by
`build.yml` and `ci-retarget.yml`, which grant it `actions: read`. GitHub refuses a called
workflow that asks for more than its caller grants, whatever the job's `if` says.

The third was small jobs. The dependency audit and the demo app's Go tests each take under a
minute, but a job is a job: each waited for its own runner, and the gate waits for the last.
That evening `demo app` waited 96 minutes to run for 30 seconds. They're steps of `CI policy`
now, which runs on every change anyway, so a train PR asks for 9 runners instead of 11 and a
queue group for 18 instead of 20. A queue group that changes only documentation now skips the
code jobs as a pull request does, since its code is the code of the group in front of it.
Two of the window's 32 groups would have.

"Only documentation" turned out to be the risky phrase. `is_docs_only` named a few files
under `docs/` that tests read, then called the rest documentation. But the suite reads the
release log, the book chapters and the qualification records, relish's concept-budget test
reads `docs/testing/concept-budget.json`, and relish packs the book, the design docs and
`testing.md` into its source bundle. A pull request that edited one of those ran no Rust test,
nor did its queue group, and the first run to notice was the push after it landed, with the
train already red for every group behind it
([#2485](https://github.com/reliaburger/reliaburger/issues/2485)). So the rule is inverted:
under `docs/`, only the plans, talks, research notes and the PDF configuration are
documentation, and everything else is code until shown otherwise. A list of exceptions
rots the day a new test reads a new file; a list of things nothing reads rots much more
slowly. A test also greps `src/` and `tests/` for `"docs/...` literals and asserts that none
of them names a file the selector would skip.

The benchmark output had a smaller version of the same mistake. Its name is `gossip`, because
`make bench` once ran only the gossip benchmarks, and it was set by gossip paths alone. Then
the scheduler's planning pass and policy evaluation joined the same target, and a pull request
that changed either, or broke their benchmark's build, didn't run them until the merge queue
([#2493](https://github.com/reliaburger/reliaburger/issues/2493)). The output keeps its name,
since renaming it touches the workflow and two test files for no change in behaviour, and now also
fires for `benches/scheduler.rs`, `benches/policy.rs` and the modules they import.

Together that's about a quarter of the window's runner-minutes, 5,700 of 22,120, that no
longer compete with the PRs an author is waiting for. What we didn't do matters as much.
Portable macOS, 52 to 57 minutes with a warm cache, still sets the length of every queue
group. And the queue builds up to eight groups at once, 160 jobs, a setting in the
repository ruleset that only the maintainer can change.

Should it be one? We'd meant to find out by queueing a compatible pair of PRs and a
conflicting pair on purpose. The 0.3.3 train did it for us on 24 November, 27 times, so we
read the answer back from the API instead of spending runners on a staged one. The first
surprise was that a "group" is never a group. Every one of the 53 merge-group commits on
the last two trains has, as its first parent, the head of the entry ahead of it: each PR is
built alone, stacked on the one in front. The ruleset's `max_entries_to_merge` of 8 only
lets several entries that have all passed land in one push. Builds don't combine.

That makes concurrency a question of waiting, not of cost. Each entry is built once
whatever the setting, so the queue's runner-minutes stay the same; only a failure makes it
rebuild the entries behind. At eight groups, a group's jobs waited a median 633
job-minutes for a runner and ran for 276, and the slowest took the whole 240-minute
timeout. At one, an uncontended group takes 70 to 80 minutes, so the queue would land under
one PR an hour against the 2.25 an hour that arrived. Little's law, the number in flight
equals the arrival rate times the time each one spends, puts the answer near three.

Three held for a month. On 27 December the queue starved again, this time behind
the appliance image, an hour-long build every PR into a train started (the next
chapter has that half). Once that build moved off the train's PRs, the maintainer set
five groups at once and switched the queue from `ALLGREEN`, where every entry needs a
green build of its own, to `HEADGREEN`, where a green entry lands the ones ahead of it,
since its commit contains them. A flaky failure in the middle of the queue no longer
throws away the builds behind it. The settings live in the ruleset, so `open_train.py`
writes them whenever it adds a train, and a second run only writes when they've drifted:

```python
for rule in body.get("rules", []):
    if rule["type"] != "merge_queue":
        continue
    parameters = rule.setdefault("parameters", {})
    if any(parameters.get(key) != value for key, value in QUEUE_SETTINGS.items()):
        parameters.update(QUEUE_SETTINGS)
        changed = True
```

`setdefault` returns the dictionary's value for a key, inserting the default first if
the key is missing, so `parameters` is the rule's own dictionary and `update` changes the
body in place. The body is a deep copy of what GitHub returned (`json.loads(json.dumps(...))`),
so the fetched ruleset, which the tests compare against, never changes.

The second surprise was the conflicts. Four PRs that day edited the same rows of
`docs/flakes.md` or `CHANGELOG.md` as a PR queued ahead of them. The queue spotted each one
at once and marked it `UNMERGEABLE`, built the entries behind it past it, and said nothing
until the PR reached the head, between one and a half and two and a half hours later, when
it dropped it. All four merged cleanly onto the train, so checking against the train would
have missed every one. `queue_conflicts.py` checks against the queue's tip instead, with
`git merge-tree`, and walks back to the entry that brought the conflict in:

```python
def find_blocker(head, train_tip, ahead, conflicts):
    bases = [(None, train_tip)]
    bases += [(entry["pullRequest"]["number"], entry["headCommit"]["oid"])
              for entry in ahead if entry.get("headCommit")]
    tip_paths = conflicts(bases[-1][1], head)
    if not tip_paths:
        return None
    for number, base in bases[:-1]:
        paths = conflicts(base, head)
        if paths:
            return number, paths
    return bases[-1][0], tip_paths
```

`bases[-1]` is Python's last element, and the list comprehension skips the entries the
queue never built, which have no head commit. One merge decides the common case, a clean
PR; only a conflict pays for the walk. Replayed on the day's four, it names #2249, #2234,
#2234 and #2253, the PRs each one had collided with.

Why not make the conflicts go away with `merge=union` in `.gitattributes`, which keeps both
sides' lines? We tried it on the same pairs with `git merge-file --union`. One of them,
#2234 against #2249, carried the same flake row on both sides, "Open" on one and "Fixed" on
the other, and union kept both. On the changelog, a bullet appended to one subsection while
another PR added a new subsection after it landed under the wrong heading. A conflict a
person resolves in a minute beats a register that lies quietly. The settings went to the
maintainer as a recommendation: three groups at once and a 360-minute timeout.

That left portable Linux, which builds the crate for 13 of its 25 to 31 minutes, one
compile at a time. Every train PR waits for it. Did the build really have to be that slow?
The problem was never parallelism as such. It was two particular rustc processes running at
the same time: the lib tests at 12 GB and the lib at 7 GB. Why do they even start together?
Because `cargo test --lib` doesn't link against the library at all. It compiles
`src/lib.rs` a second time, as a different crate, with `cfg(test)` switched on, so every
`#[cfg(test)] mod tests` block and every `#[test]` function is in it. The two compiles
share the dependencies and nothing else, so the moment the dependencies are done Cargo
starts both.

`CARGO_BUILD_JOBS=1` kept them apart, but it costs more than it looks. Cargo hands its
rustc processes tokens from a jobserver, one per job, and rustc uses those tokens for its
own codegen threads too. At one job, the lib tests' rustc type-checks over half a million lines and then
generates code on one thread, while three of the runner's four cores sit idle.

`make test-linux` already had the fix: build the lib tests on their own, then the rest. So
the coverage recipe does the same, inside cargo-llvm-cov:

```make
coverage:
	$(CARGO) llvm-cov clean --workspace
	$(CARGO) llvm-cov --no-report test --lib -- --list
	$(CARGO) llvm-cov clean --profraw-only
	$(CARGO) llvm-cov --no-report nextest --profile $(NEXTEST_PROFILE) --no-tests=fail
	mkdir -p target/coverage
	$(COVERAGE_REPORT) --lcov --output-path target/coverage/lcov.info --fail-under-lines $(COVERAGE_MIN_LINES)
```

The second line builds the instrumented lib tests and nothing else, at full parallelism.
Then nextest's own build compiles what's left, and the lib comes first, because every
binary and integration test links it. The big two never overlap, so the peak is still one
12 GB rustc, and every phase gets all four cores.

Two details are less obvious than they look. First, why not `--no-run`? Because
cargo-llvm-cov claims that flag for itself (it's a deprecated way of asking for a report)
and never passes it to Cargo. So the build runs the lib tests' binary with `--list`
instead, which prints the test names and runs none of them. The binary is instrumented, so
even that listing writes a `.profraw` file on exit, and the third line deletes it before
the real run. Second, does nextest really reuse what `cargo llvm-cov test` built? Only if
Cargo sees the same compiler, flags and environment, and cargo-llvm-cov sets those the same
way for both subcommands. The only thing that differs is `LLVM_PROFILE_FILE`, which matters
when a test runs, not when it compiles. We checked on a throwaway crate: after the split,
nextest left the lib tests' binary untouched and compiled only the lib, the binary and the
integration test.

The coverage owner that runs `make coverage` in CI pins the recipe line for line, so it
learned the new stages, and its contract learned what a build stage may do. A stage of the
form `--no-report test` must end in `-- --list`, must come before the one instrumented run,
and must be followed by a `clean --profraw-only` before that run. The owner still accepts
the nextest handshake only during the run stage, so a build stage that tried to pose as the
run is refused. The report reads the run's profiles and nothing else.

How much does it buy? We can't know until a runner says so, and the first CI run is the
measurement. In the Lima VM, under a runner's memory and four cores, the uncapped build
(both big compiles together) took 5:51, two jobs took 10:51 and one job 17:35. The split
should land between the first two: the big two run one after the other, but each with four
codegen threads. Scaled to the runner's 13 minutes at one job, that's about 4.5 to 8
minutes, call it 6, which takes portable Linux from 25 to 31 minutes to about 18 to 24, a
median near 21. That's close to the 19 we were after, not at it, and the job's limit drops
from 85 minutes back to 62. What should the first runs be watched for? The watcher's
`mem_floor:` and memory-stall stops, any kernel OOM line in the report step, and a lost
runner. The lib still compiles alone, since everything after it links it, so any of those
would mean the targets built after it, four at a time with the suite among them, hold more
than we think.

The runners answered within a day. Over 80 train runs from 21 to 24 November, portable Linux
took a median of 23.7 minutes, 20.4 to 30.2, with no memory stop and no lost runner. That's
two minutes over the estimate's median, and the job's own resource log says where they went:
about 2 minutes of setup, 7.5 of build (3.5 of them the lib tests alone, at a load of about
1.3, because a single rustc type-checking one crate is mostly one thread), 8.5 running the
suite and 3 writing the coverage report. The suite is the next lever for the light path, and
[Eight threads on four cores](#eight-threads-on-four-cores) below pulls it.

Portable macOS was the bigger target. It sets the length of every merge-queue group, and
over 83 runs on the 0.3.2 and 0.3.3 trains it took a median of 58.4 minutes, anywhere from
32 to 103. Its tests take under two minutes of that. The lint before them, which
type-checks the same crate, takes about two. The rest was one line of `make test-macos`:

```make
$(CARGO) test --no-run --lib --bin relish --test suite --test runtime_selection
```

That one compile took 21 minutes in one run and 93 in another, for the same build from the
same full cache hit. A build whose time swings by a factor of four with nothing changed
isn't short of CPU. It's short of memory. The `macos-15` runner has three cores and 7 GB,
and the line above compiles the lib tests (10 to 12 GB of rustc on Linux) beside the lib
(about 7 GB): #1943's mechanism, on a host with less than half the memory. The fix was
already in the Makefile twice, so `test-macos` got it too:

```make
test-macos:
	$(CARGO) test --no-run --lib
	$(CARGO) test --no-run --lib --bin relish --test suite --test runtime_selection
```

The second line rebuilds nothing the first built: same flags, same profile, so Cargo finds
the lib tests' binary fresh and compiles the lib, the binaries and the two integration
tests. `test_make_prebuilds.py` pins the order, as it does for the other two recipes.

The job had no way to say whether a slow build paged, so it got a watcher too:
`scripts/ci/watch-macos-memory` writes one line every 15 seconds with the load, free memory,
swap in use, swap-outs so far and the biggest process. Linux's watcher reads `/proc`, which
macOS doesn't have, so this one asks `sysctl`, `memory_pressure`, `vm_stat` and `ps`, each
looked up on `PATH` so the tests can stand in fakes for them. It never stops anything. Its
job is to leave evidence, and its tests check that a missing tool leaves a field empty
rather than ending the log.

The first two runs after the split took 34.8 and 46.5 minutes, against the 58.4 median: 24:55
and 33:35 for the lib tests, 4:43 and 6:43 for the rest, under two for the tests. Better, and
still a wide spread. The first run's log shows why the lib tests are slow on their own. Free
memory fell from 78% to 35% in the first six minutes, swap started two minutes later and grew
for sixteen more, and by the time the binary linked about 4.6 GB had gone out to swap. One rustc of the lib
tests is more than this runner holds. Splitting `relish` into its own crate, so macOS
compiles only what it tests, is still the real fix.

#### Eight threads on four cores

Once the build was quick, the suite was the biggest piece of portable Linux left: about 8.5
of its 24 minutes. nextest runs one test per CPU by default, four on a hosted runner, and
keeps all four slots busy. Yet the runner's load sat between 2 and 5. Why would a full
queue leave cores idle? Because a lot of the suite isn't computing. It's a test waiting out a
stop grace, a health check's interval or a proxy's 30-second timeout, holding a slot while
the CPU does nothing. More slots than cores fills those gaps.

The risk is the other way round. Every test that does burn CPU now shares a core with more
neighbours, and a suite this full of deadlines is exactly where a busier host turns into
flakes. So the number had to be measured, not guessed. We ran the whole portable suite under
coverage, with CI's toolchain and flags, in a Lima VM cut to a runner's size: 4 vCPUs and
16 GB, with swap. Ten full runs at four threads and ten at eight, alternating, so that
whatever else the Mac Studio was doing landed on both. Every failure counted, and nothing
was re-run.

Eight threads took the suite from a median of 469 seconds to 294, 37% less, and even then
the VM's CPUs were idle 44 to 58% of the time. Two of the ten runs at four threads failed
one test each; four of the ten at eight failed, five failures in all. Four distinct tests,
and none was a bug in Reliaburger. Every one was a test that asked too early or measured too
tightly:

- A rollout reports complete once its replacements run, but an old instance whose cleanup
  outlasts the agent loop's turn stays listed, stopped, until a later turn retires it. The
  test read the list once.
- A test left a record write in flight with a 1.5-second stall, slept 1.8 seconds and
  expected it to have landed. On a busy host the write's blocking task starts late.
- Status answers from a snapshot the loop publishes at the end of each turn, so right after
  a failed apply it can still say `preparing`.
- Two stubborn stops that overlap should cost one 2-second grace, not two. The test allowed
  1.8 graces and saw 3.65 and 3.86 seconds. But serial stops can't take less than two graces,
  since each waits out its whole grace before the kill, so two graces is the bound that
  proves the overlap, and it leaves the slack a loaded host needs.

The first three now wait for the state they check, with a deadline, instead of reading it
once or sleeping a fixed time. The fourth asserts what it means. The second reproduced on
the Mac Studio too, 3 failures in 120 runs at a load of 22, and passed 240 of 240 after.
With all four fixed, ten more runs at eight threads passed, every one, at a median of 238
seconds; the host was quieter by then, so that number flatters eight a little. Two runs at
twelve took 191 and 212 seconds. That's tempting, but two runs prove nothing about flakes,
so twelve waits for its own ten.

What does that buy on a runner? At four threads the suite was about 8.5 of portable Linux's
24 minutes. If CI scales the way the VM did, eight threads make that about 5.4, and the job
about 20.5 minutes. Closer to the 19, still not there; the pull request's own runs are the
real measurement.

Where does the number live? Not in the environment. The evidence owners strip every
`NEXTEST_*` variable before they run anything, deliberately, so that nobody can change what a
gate ran by setting one. A `NEXTEST_TEST_THREADS` in the workflow would be thrown away, and
it should be. The setting goes in the recipe the owner already pins:

```make
	$(CARGO) llvm-cov --no-report nextest --profile $(NEXTEST_PROFILE) --no-tests=fail --test-threads=8
```

`coverage_owner.py` holds that line, the stage list and the exact command line
cargo-llvm-cov generates for nextest, which puts `--test-threads=8` straight after
`--no-tests=fail`. The adapter compares the child's arguments with that list before it lets
the run start, so a run at sixteen threads, or at the default, is refused as a different
selection. Changing the number is a reviewed change to the recipe and the owner together,
and it should come with flake runs like these.

Why only here? The thread count is a property of this job's runner and this suite. The
`ci` profile in `.config/nextest.toml` is shared by the privileged Linux and cluster jobs,
whose tests start real clusters, and they keep the default. So does portable macOS, whose
tests take under two minutes on three cores. The heavy groups (`process-heavy`,
`cluster-heavy` and the rest) still cap their members inside the eight.

### macOS leaves the queue

Splitting its build didn't get portable macOS out of the queue's way. On 24 November, with the 0.3.3
train filling up, portable macOS took 50 minutes in a good merge-group run and over two hours
in a bad one, much of it waiting for one of the five macOS runners the plan allows. It was
cancelled or failed three times that day. Each time the queue dropped the group, re-formed
everything behind it and started every job again. One PR's CI waited more than three hours
for a runner at all.

The fix is to ask the queue a smaller question. What must every commit on a train prove before
it lands? That it builds, lints, and passes every Linux suite, portable and privileged, cluster
and acceptance, because that's where Bun runs and where almost every change lives. What must a
*release* prove? Everything, macOS included. Those don't have to be answered at the same
moment.

So `select-jobs.sh` now answers `macos=false` for every merge group:

```bash
if [ "${EVENT}" = merge_group ]; then
    if [ "$code" = false ]; then
        emit false false false false false false
    else
        emit true true true true false true
    fi
    exit 0
fi
```

The fifth argument is `macos`. That one `false` isn't enough on its own, because three other
places assumed the queue ran everything, and each had to learn the new rule without getting
weaker anywhere else:

- The evidence aggregator calls a heavy selection without macOS `train-full`. It used to
  accept that only from a `pull_request` event. Now a `merge_group` may qualify with
  `train-full` too, but never with the light set, and a push or a manual run still has to show
  every owner.
- `every_job.py` needed nothing: a job that select jobs skipped already counts as skipped, not
  failed.
- `ci_reuse.py` has two callers with different needs. The train push asks, with `--event
  merge_group`, whether the queue already tested its commit. There a skipped `portable macOS`
  is fine, or every train push would run all twenty jobs again. The candidate build asks
  whether it can skip running `ci.yml` itself. There it isn't fine, so a merge-queue run no
  longer counts for a candidate at all.

Where does macOS run now? A new workflow, `macos-nightly.yml`, runs the same three commands as
the CI job (`make lint-macos`, `make test-macos` and relish's doctests) every night on the
newest `release-*` train with work `main` doesn't have. It picks the branch the way the nightly
mutation run does:

```bash
train=$(git branch -r --list 'origin/release-*' | sed 's/^ *//' | sort -V | tail -n 1)
if [ -n "$train" ] && [ -n "$(git rev-list -1 origin/main.."$train")" ]; then
  ref=$train
fi
```

`sort -V` sorts version numbers numerically, so `release-1-3-10` comes after `release-1-3-9`.
Why a separate workflow and not a second `schedule` in `ci.yml`? GitHub runs every scheduled
workflow from the default branch, at `main`'s commit, so `ci.yml`'s nightly tests `main`. A
nightly that tests a train has to check the train out itself, and doing that inside `ci.yml`
would have put a "which commit am I testing?" question into every job's evidence binding. A
test in `tests/suite/toolchain_pins.rs` holds the two workflows to the same Rust, nextest,
runner and commands, so the nightly can't drift from what the CI job would have run.

The release keeps all of it. The gate PR, once labelled `release-gate`, runs portable macOS,
and its evidence gate refuses it without. Merging it pushes to `main`, which runs everything.
The candidate build rests only on a push or nightly run in which `portable macOS` passed, or
runs `ci.yml` itself. What we gave up is a day: a macOS break can now sit on a train until the
nightly finds it, instead of being refused at the door.

Except the nightly didn't run. Not once. We'd reasoned our way to a separate workflow precisely
because GitHub schedules from the default branch, and then merged that workflow into the train,
not `main`. A scheduled workflow GitHub can't see on `main` doesn't exist as far as GitHub is
concerned: `gh run list --workflow macos-nightly.yml` answered "workflow not found on the
default branch", and it couldn't be started by hand either. The train got macOS runs only by
accident, on the two pushes that followed a docs-only merge group
([#2481](https://github.com/reliaburger/reliaburger/issues/2481)). The fix is a rule and a check.
The rule: a schedule-only workflow (one that only `schedule` or `workflow_dispatch` starts) goes
to `main` in its own small PR. The check: `open_train.py` lists `main`'s workflows before it
writes anything, and refuses to open a train while the local tree has a schedule-only one that
`main` lacks.

What didn't we do? We didn't make the macOS job `continue-on-error` in the queue: it would
still take a runner for an hour and still set each group's length, only without counting. We
didn't shard it again: three shards each compiled the whole crate, which is why it became one
job. And we kept the macOS-code rule for pull requests. A PR that changes the Apple runtime, a
file with a `target_os = "macos"` cfg or the installers still runs portable macOS itself, where
its author is watching.

Two smaller changes went in the same day. A draft pull request, or one from a `0-4-0/` branch
(work for a release whose train isn't open yet), now runs only select jobs, CI policy and lint,
whatever its labels say. A new `lint` output carries "there's code to lint" on its own, since
`code=true` would start every Linux suite. `ready_for_review` starts the full run, and
`converted_to_draft` starts a cheap one which, being in the PR's concurrency group, cancels
the expensive run still going. `appliance.yml` and `build.yml` follow the same rule. And the
cargo-fuzz job no longer runs on pull requests. Its 14 to 33 minutes now run only nightly and
by hand, while the portable suite still feeds every target its checked-in corpus on each PR.

That nightly had the macOS nightly's blind spot twice over
([#2482](https://github.com/reliaburger/reliaburger/issues/2482)). A scheduled run checks out
`main`, and `fuzz.yml` had no step to move it anywhere else, so a decoder changed on a train got
no fuzzing until the gate PR merged, which is the day the release is built. It now has the same
"newest train, else `main`" step as the other two nightlies, with `fetch-depth: 0` so the train's
branch is there to pick. `mutants.yml` already had the step, but only the train's copy did: the
copy on `main`, the one GitHub schedules, was still the old weekly run of `main`. All three files
go to `main` in their own pull request, and a test holds each of them to the same rule: nightly,
never on pull requests, and on the newest train.

### What the queue waits for

By the 0.3.4 train, the question had moved. Batches reach the train through integration
pull requests, which run only the cheap checks, so the run an author really waits for is the
merge queue's: every job but portable macOS, on the merged result. Over the 29 green code
groups from 25 to 27 November it took a median of 36.9 minutes, with no queueing at all. The
fast-train settings had fixed the wait for a runner. What was left was the run itself.

Which job sets it? Not the one you'd guess. `benchmarks` finished last in 18 of the 29
groups, at a median of 33.2 minutes, and its numbers gate nothing: Criterion's output is
uploaded and nobody compares it. Its log says where the time went. `cargo bench --bench
gossip` printed `Finished` after 20 minutes 2 seconds, with every dependency restored from
the cache; the benchmarks themselves then ran for about six minutes, and `bench-large` for
seven. Twenty minutes to compile one crate is the release profile doing what we asked. Back
in [The Full Package](09-the-full-package.md) we set `codegen-units = 1` to halve the
binaries. A Cargo *profile* is a named set of compiler settings (`dev`, `release`, `test`
and `bench` are built in), and `bench` inherits `release`'s, so every benchmark build hands
LLVM the whole crate as one unit, on one of the runner's four cores.

Smaller binaries don't matter to a merge group. Code that builds and runs does. So on pull
requests and merge groups the job runs

```sh
make bench CARGO="cargo --config profile.bench.package.reliaburger.codegen-units=16"
```

`--config` overrides one setting for one invocation, as if it were in `.cargo/config.toml`,
and `profile.bench.package.reliaburger` narrows it to our own crate. That narrowing matters
more than it looks. Cargo fingerprints every crate with its profile settings, so the obvious
`CARGO_PROFILE_BENCH_CODEGEN_UNITS=16` would have rebuilt every dependency,
which the cache had restored with one unit, and set for the whole job the variable would
also have changed `rust-cache`'s key, since the action hashes every `CARGO_` variable it
can see. The package override changes neither. On the Mac Studio, with four build jobs to
stand in for the runner's four cores, rebuilding the crate for `cargo bench --bench gossip`
took 10 minutes 25 seconds at one unit and 4 minutes 22 at sixteen, and Cargo recompiled
nothing but `reliaburger`. Scaled to the runner's 20 minutes, that's about 8, which takes
the job from a median of 33.2 minutes to about 21.5, well inside the others. The nightly and pushes still build the release
profile, so the numbers kept from them stay comparable with the old ones, and the task-array
job, whose gate compares against `main`'s baseline, doesn't change at all.

With the benchmarks out of the way, the two privileged Linux jobs set the pace, and one of
them had a bug of its own. The Ubuntu 26.04 job's cache step said "No cache found" in every
run, the nightly on `main` included, and the nightly's last lines said why:

```text
/usr/bin/tar: ../../../.cargo/registry/src/.../fnv-1.0.7/lib.rs: Cannot open: Permission denied
##[warning]Failed to save: "/usr/bin/tar" failed with error: The process '/usr/bin/tar' failed with exit code 2
```

That job runs `make test-linux` as root, so the crates Cargo unpacked under `$CARGO_HOME`
were root's, and `rust-cache` saves as the runner, from a post step after the job's last
one. A warning, not a failure, so nothing went red; the job just built every dependency
cold, about four minutes of each run, for as long as it had existed. The fix is a last step
that runs whatever happened and hands `$CARGO_HOME` and `target/` back to the runner, and
the 24.04 job, which builds as root too, got the same step before it could hit the same
thing. A test checks that every job using `scripts/ci/as-root` and `rust-cache` ends with
it. Only `main` saves that cache, so the four minutes come back once this reaches `main`.

Replaying the 29 groups with those two changes moves the median from 36.6 minutes to 33.4,
and to 32.0 once `main` saves the 26.04 cache. The next floor is plain to see: the 24.04
privileged job at 30.4 minutes and the cluster suites, which end at 29.7. Both are real work,
the rootless proof, the OCI interruptions and the provisioned tests in one, and twenty
minutes of multi-node clusters in the other, and splitting either costs another runner and a
second cold build for a minute or two. That's where we stopped.

The light path didn't move. Portable Linux sets every light pull request, a median of 22.4
minutes over the 13 green ones since 24 November, and its resource log splits that into
about 1.5 of setup, 4 building the instrumented lib tests, 3.5 building the rest, 6.4
running the suite at eight threads, and 4.4 writing the coverage report. The suite ran at
a load of 5 to 10 on four cores, so more threads won't help. The report merges about 70 GB
of `.profraw` files, one per test process. Fewer, bigger profiles would shrink that, but the
coverage owner pins the recipe, and changing it is a change to the evidence contract, not a
CI tweak.

### A release gate that fits in a week

Pull requests were quick by 0.2.3. The release wasn't. From code freeze to ready-to-tag took
most of a week, and the gate itself only accounted for about two days of it. Where did the
rest go? Into three queues. Every benchmark, soak and day run needs a quiet host, so they all
ran one after another on one Mac. Every failure meant a new candidate, about a day each. And
the performance records had to be in before the tag. None of that was a test failing. It was
tests waiting.

The candidate build had the same disease in miniature. 0.2.3's took 1 hour 53 minutes. The
binaries were done in under an hour; `validate-release` took the rest, re-running the whole of
`ci.yml` on a commit that had already passed it twice, on the gate PR and on the push to
`main`. Its macOS shards waited over an hour for hosted runners before they ran at all.

So the 0.2.4 gate changes in four ways
([#1363](https://github.com/reliaburger/reliaburger/issues/1363)).

**Trust a run that already passed, but only that exact run.** `build.yml` now starts with a
job that asks the GitHub API whether `ci.yml` passed on exactly the commit being built
(`scripts/release/ci_reuse.py`). The interesting part is what "passed" means. A run's
overall conclusion isn't enough: a job whose `if:` is false finishes as *skipped*, and a
skipped job doesn't fail its run. So the script looks at every job, and demands `success`
from each one on a list it keeps of every job `ci.yml` has, `ignored-test evidence`
included. A test parses `ci.yml` and fails when that list drifts, so a new CI job can't be
quietly left out. Only a push, merge-queue or nightly run counts: a pull request's run tests a
merge commit rather than its head, and may have skipped the heavy jobs on purpose.

The first version had a hole the review found
([#1436](https://github.com/reliaburger/reliaburger/issues/1436)). The API reports a run's
*latest* attempt: its conclusion is the last attempt's, and `filter=latest` lists that
attempt's jobs. So a flaky failure on `main`, re-run until it passed, looked exactly like a
clean pass and became the candidate's whole source-CI evidence. That quietly undid retries
= 0, the rule that a test passing on a second try is a flake to register, not a pass. The
run's `run_attempt` field says which attempt the result came from, and the script now
accepts only attempt 1. A re-run's green can still merge a pull request; it just can't
stand in for the candidate's own suite, and the job summary names the run and the attempt.

Then the workflow has to say "run the suite unless we found that". GitHub Actions has a trap
here. By default a job whose dependency was skipped is skipped too, so a candidate job that
`needs: validate-release` would never run on the fast path. The fix is to take control of the
condition: `!cancelled()` stops the default skip, and then the condition lists every
dependency's `result` explicitly, accepting a skipped `validate-release` only beside a reuse
the search reported. The search fails safe. An API error, a missing run, a cancelled shard,
another commit: all of them leave `reuse` false, or empty if the job itself died, and
`validate-release` checks `!= 'true'` rather than `== 'false'` so that an empty answer runs
the suite too. The signature still only ever covers a commit that passed everything; it just
doesn't make it pass twice.

It took two more releases to notice that the fast path never ran. 0.2.6's candidate took 89
minutes and 0.2.7's about two hours, and both re-ran the whole suite. Why? Look at when they
were dispatched: 0.2.6's three seconds after the gate PR merged, 0.2.7's two minutes after.
The push to `main` had started its CI run, but that run had nowhere near finished, and the
script asked the API for *completed* runs only. Nothing completed, so nothing to reuse, so
run the suite. Every rule was right; the question was asked too early
([#1722](https://github.com/reliaburger/reliaburger/issues/1722)).

You could fix that in the runbook: "wait for `main`'s CI to go green before dispatching". But
a rule a person has to remember at code freeze is a rule that gets forgotten at code freeze.
So the script now waits. If a push, merge-queue or nightly run on the commit is still queued
or in progress, and nothing on the commit has passed yet, it asks again every minute, for up
to two hours, and then applies exactly the same rules as before. The waiting is free, or
nearly: the build jobs don't depend on the search, and building the binaries takes about 40
minutes anyway. For 0.2.6 the candidate would have been ready when the push's run finished,
about 53 minutes in, instead of 89, and three macOS jobs would never have queued.

Waiting adds new ways to be wrong, so each one is spelled out and tested with a fake clock
that never sleeps. A run that fails while we wait ends the wait at once and runs the suite. A
run still going after two hours runs the suite. A pull request's run is never waited for,
since it could never be reused. An API error mid-wait runs the suite, just as it did before.
The `find passing CI` job's own timeout is longer than the wait. A job killed by its timeout
would still fall back safely, since an empty `reuse` runs the suite, but it would die without
saying why; the script's own deadline writes the reason into the summary. And one race is the other way
round: a build dispatched the moment a merge lands can ask before GitHub has even created the
push's run, so with no run at all on the commit the script keeps asking for three minutes
before giving up.

The evidence also moved somewhere more durable. The job summary is a web page that expires
with the run; `candidate.json` is the file qualification pins by its SHA-256. So the record
now carries `source_ci`, the run id and attempt of the `ci.yml` run the candidate rests on:
the reused run, or the build's own when it ran the suite itself. A qualification record can
cite it, and because it's inside the digest, nobody can swap it afterwards.

**Qualify the train every night.** The long tiers (power-cut and reboot runs, the V02 and jobs
soaks) now run on the train's tip each night, one after another on the quiet host
(`scripts/release/nightly-qualify.sh`). At code freeze, `nightly.py freeze-check` only has to
show that the latest green night ran the candidate's code. "The candidate's code" needed a
definition: the candidate is built on `main` from the gate PR's merge, which is a new commit.
So the check accepts the same commit or the same *tree*. Git hashes a commit's whole snapshot
into one tree hash, so two commits with equal trees hold byte-for-byte the same files,
whatever their history. It also refuses a green night that a later red night on the same code
contradicts, because a gate that remembers only its good days isn't one.

**Scale the gate to the release.** The 8-hour job final catches slow accumulation, and a
patch release that touches neither the formats nor the agent loop rarely gives it anything
new to find. So patch releases run the fast tiers and the power-cut and reboot runs, and the
final is for minor releases and for anything that moves `CURRENT` in `src/compatibility.rs`
or touches `src/bun/agent*`. That rule is mechanical, so `release_tier.py` applies it to a
tag range rather than leaving it to someone's judgement at the end of a long week.

At first, though, only a person ran it. `nightly.py` took the gate as `--gate` and defaulted
to `patch`, and the runbook's examples passed `--gate patch` for 0.2.4, a release that moves
`CURRENT` and the agent loop
([#1428](https://github.com/reliaburger/reliaburger/issues/1428)). Follow the doc, or leave
the flag out, and `freeze-check` would pass a nightly green only for the patch gate, and the
8-hour final would never run. A rule that's mechanical should be applied by the machine at
the point it matters, so `run` and `freeze-check` now work out the gate themselves: the
release is the version in the commit's `Cargo.toml`, the previous release the nearest `v*`
tag behind it, and the rest is `release_tier.decide`. `--gate` survives only to raise the
gate; asking for less than the rule says is refused, with the rule's reasons.

**Then it ran one night, not every night.** The nightly was built, tested and installable for
weeks, and it never ran every night. The Studio had better things to do with its nights:
agents, the power-cut endurance run, the odd 24-hour memory run. And a train in the middle of
its week is still taking merges, so a green night on Tuesday says little about the candidate on
Friday. What `freeze-check` needs is one green night on the code that becomes the candidate,
which is the train the evening before the freeze. So that's when it runs (maintainer decision,
20 November 2026, [#1721](https://github.com/reliaburger/reliaburger/issues/1721)):
`nightly-qualify.sh --once` arms a single night. At the cut-off the night dispatches
`build.yml` on the train and `stage.yml` on the nightly channel, waits for both, runs the long
tiers and disarms itself.

"Runs once" turned out to need three locks on the same door, because launchd thinks in
calendars, not in dates. A calendar entry has no year, so a job for 24 November would fire
again next year. A Mac asleep at the cut-off runs the missed job when it wakes, perhaps the
next day. And unloading a launchd job from inside it stops it. So the job is named for its
date and marked `LaunchOnlyOnce`; the night deletes its own job file before it does anything
else, refuses to run on any other date, and asks a detached shell to unload the job a few
seconds after it exits. Kill it halfway and the job file is already gone. Every night also
asks `power_cut/quiet.py` whether a release gate holds the host, and holds the quiet lock
while its tiers run, so the endurance run pauses instead of booting VMs beside a soak.

Staging a train's build hit one more wall in 0.3.0. GitHub won't let a workflow's
token create a release on a commit whose `.github/workflows/` differ from the default
branch's: that needs the `workflow` scope, which no workflow token can have. 0.3.0's candidate
4 was the first train build whose `ci.yml` had moved on from `main`'s, and `stage.yml` failed
with a bare 403. The tag was never the evidence, though. The digest-pinned `candidate.json`
names the commit, and the nightly checks it against the tip, so a nightly's tag now points at
the `main` commit `stage.yml` runs on. If staging still fails, the night stages the build
itself with the same `candidate.py` and the operator's own login, and says so in its log.

**Publish performance after the tag.** Benchmarks, the profile and the day run don't decide
whether a release works, so they no longer stand between it and its users. A regression they
find is a bug for the next patch release.

**Run the binary you ship, not just its version.** The gate's staged installs and soaks
all run on Apple silicon. They exercise the macOS `relish` and, inside the quickstart's VMs,
the aarch64 `bun`. Nothing ran the x86-64 pair before it was published except `bun
--version`, which never starts a cluster. CI's tests don't count either: they build debug
binaries on a newer Ubuntu, and the release is a `--release` build with eBPF on 22.04. A
glibc symbol 22.04 lacks, or a panic on the start-up path, would have reached the first
person to run `bun` on an x86-64 server. So the build job now starts each Linux release `bun`
it has just built, with its own `relish`, on the process runtime, applies one app that
sleeps, waits for it to run, and deletes it, all before it uploads the artefacts
([#2486](https://github.com/reliaburger/reliaburger/issues/2486)). It reuses the feature
demos' one-node cluster, so it's a real `relish init`, mTLS and an admin token, in a few
seconds. It doesn't load the eBPF object or start runc; those need root,
and the privileged Linux job tests them from source. The Linux cold installs still run after
promotion, once per minor release, and the closure record says so.

That smoke test starts the process runtime, but nothing in the gate used it.
Every soak node runs runc, and the soaks' "process" jobs are host jobs, run
by the process executor inside a runc node. So the features page held the
process runtime at Alpha, and then at Beta. The maintainer had decided that
its lack of containment is the design, not a flaw to fix, so the only thing
between it and Ready was evidence. The process-runtime lane
([#2646](https://github.com/reliaburger/reliaburger/issues/2646)) is that
evidence. It takes the candidate's two Linux binaries, checks them against
`candidate.json`, makes a one-node cluster with `relish init`, and starts
`bun --runtime process`. Then it runs one app through what a user would do
to it: kill it, roll it, offer it an image it must refuse. Last, it runs
`relish test --profile process-grill`, the acceptance profile that had
existed since 0.1.0 and that nothing had ever run.

Running it for the first time paid for itself straight away. The profile
needs `/bin/sh` allowed for its job cases, and mTLS for its registry cases,
and the manual mentioned neither. And one case,
`hanging_health_check_marks_instance_unhealthy`, can't pass in the default
two minutes. A probe that hangs from the start takes its 1 s timeout plus
the 1 s interval, and an instance is only given up on after 60 such probes,
which is about three minutes. The lane runs the profile with
`--timeout 300s`, and the manual now says why.

One node couldn't run everything. Eight of the profile's required cases
need several nodes: three replicas spread over at least two of them, an app
pinned to a labelled node, a service resolving to backends on different
nodes, a rolling deploy, and the council and membership checks. The first
lane listed them as "not run on one host". The maintainer's answer was that
the process runtime isn't Ready until the gate runs them too, so the lane
grew a `--nodes 3` mode.

Three Buns on one runner would fight over ports: each node's API, gossip
and Raft ports, and the host ports their process workloads bind. Linux has
a cheap answer in network namespaces. Each one is a separate network stack,
with its own loopback and its own port numbers, so `ip netns add` three
times gives three machines' worth of networking on one host. A `veth` pair
is a virtual cable: one end goes into the namespace as its `eth0`, and the
other plugs into a bridge, a virtual switch that also holds the host's own
address, 10.88.0.254. That's how `relish` on the host reaches every node's
API at 10.88.0.1 to .3.

Two details mattered. First, Bun refuses to listen anywhere but loopback
while its token store is empty, so node 1 starts on 127.0.0.1, the lane
makes the first admin token inside node 1's namespace, and then node 1
restarts on every address. Second, `ip netns exec` needs root, but Bun as
root on Linux runs its nftables perimeter, which the one-node lane doesn't
have. So `setpriv` drops back to the user's uid before Bun starts, and all
three nodes run the same way the one-node lane runs its one.

We checked that none of the eight cases should be dropped instead. Five
deploy the `bun testapp` exec workload, which is exactly what the process
runtime runs. The three membership cases deploy nothing at all. The
placement case does need a label on some node, or it reports "unknown", so
node 1 carries one.

The first run against a published release was v0.3.6, on both
architectures: the one-node lane passed its exec-app steps, and the three
nodes passed all 25 cases that apply, with none of the required ones
skipped. That was the evidence the row was waiting for, so the process
runtime is Ready, with its restrictions said plainly: no isolation, by
design; foreground processes only; no images. The record also says what the
gate doesn't cover. Sixteen cases need a container runtime (volumes, config
files, `allow_from`, ingress routes, workload certificates), so the profile
skips them on this runtime, and the row says those features are tested only
on containers. Ready is a statement about what the gate ran, not about
everything the runtime might do.

Two weeks later the three-node lane failed twice in a way it couldn't
explain: the workflow's log showed the step's heading, "three-node cluster
on the process runtime", then exit code 123 and nothing else
([#3159](https://github.com/reliaburger/reliaburger/issues/3159)). Exit 123
is what `xargs` returns when a command it ran failed, and the step has one
`xargs`: the line that stops node 1 after it has minted the first admin
token, `sudo ip netns pids rbpr1 | xargs -r sudo kill`. The kept `lane.log`
had the rest: `kill: (2322): No such process`. `ip netns pids` had listed a
process that exited before `kill` reached it. The log names only its pid,
so which process it was isn't known; any short-lived process in the
namespace would do. A sweep like that can't promise that every process it
lists still exists when it gets to it. So the lane
ignores `kill`'s complaint and checks what it actually needs, that the
namespace empties within 30 seconds, as its clean-up already did.

The silence was a second bug, and a Bash one. Each step runs its function
as `"$@" >> lane.log 2>&1`, under `set -e`. When a simple command fails
inside that function, Bash leaves the redirection before it runs the `EXIT`
trap, so the trap's summary reaches the workflow's log. When the failing
command is a pipeline, as here, the trap runs while the redirection is
still in force, and the summary, the record and the last lines of
`lane.log` all went into `lane.log`. Now the script saves its own stdout
and stderr as file descriptors 3 and 4 when it starts (`exec 3>&1 4>&2`),
and the trap puts them back first (`exec 1>&3 2>&4`), so it writes to the
caller however it was reached. An `ERR` trap, which `set -E` hands down to
functions, records the command that failed and its line, and the summary
prints it with the end of `lane.log` and of each Bun's log. The Buns
themselves start with 3 and 4 closed, so a node that outlives its step
doesn't hold the workflow's output open.

What we didn't do is move release builds onto the new quiet host. It's tempting, since it's
fast and it's ours, but a release build is the one place where "who could have touched this
machine?" must have a boring answer. Hosted runners give that.

The runner isn't the only thing in that answer, though. The build job runs two
third-party actions, the Rust toolchain installer and the build cache, before
it runs `cargo build`, and both were referenced by tags like `@v2`. A tag is a
pointer its owner can move. Someone who moved `rust-cache`'s `v2` to a commit
that tampers with the restored `target/` directory would get a release that is
signed with our key and attested as "built by `build.yml` on `main`", and
both statements would be true. So every third-party action is now pinned to a
commit, with its tag in a comment for Dependabot to update
([#2405](https://github.com/reliaburger/reliaburger/issues/2405)), and a test
refuses a `uses:` line that isn't. The toolchain action used to carry the
compiler version in its tag (`@1.98.0`); pinned to a commit, it takes the
version as a `toolchain:` input instead.

### Lanes that follow the manual

By 0.4.0 the features page still had rows the gate had never touched.
Recovering a lost council, retiring a dead node, building a cluster by hand
and proving a fix with `relish agent patch` were all documented, all tested
somewhere in the suites, and none of them had ever run against a release
candidate on real machines. A row can't be Ready on the strength of a test
that runs the code in one process with a fake network. So 0.4.1 adds three
lanes, each with its own disposable VMs and its own record.

The by-hand lane, `qualify-by-hand.sh`, had an obvious first draft: copy
the commands from `docs/linux-servers.md` into a script. It would have
passed for a release or two and then quietly stopped testing the guide.
The day someone edits §4.3 to add a flag, the script still runs the old
command, stays green, and a reader following the guide hits a wall the gate
never saw. So the lane doesn't keep a copy. `by_hand.py` reads the guide
itself, files each fenced block under the numbered section above it, and
picks out the blocks it needs: the install script from §2.1, the `node.toml`
from §3.2, the unit file from §3.3, the join from §4.3. It changes only
what a reader would change: the example addresses become the VMs', the
version and download URL become the candidate's, and the
`sha256:<ROOT_CA_FINGERPRINT>` placeholder becomes the fingerprint `relish
init` printed. The guide pipes the master key and the join tokens over
`ssh user@node-02`; the VMs hold no SSH keys for each other, so the lane
runs the two ends of each pipe on the two VMs and joins them on the host.
Every such change is listed in the record, under "Deviations from the
guide", so nobody has to take the lane's word for what it ran.

The guide is now an input to a test. If a block the lane needs moves or
disappears, `by_hand.py` raises `GuideChanged` naming the section, and
because `test_by_hand.py` reads the real guide, that fails `make
test-ci-scripts` on the pull request that changed the guide, not on the
gate a week later.

The operations lane, `qualify-operations.sh`, builds its cluster the same
way (the two scripts share `by_hand_cluster.sh`, a Bash file each one
`source`s), adds sealed council backups, and then does what the manual's
operations chapter says to do on the worst day: stop every node, restore
the council from a backup on node 1, and bring the others back. The step
that matters most is the one the manual warns about. An old voter that
comes back without being wiped still believes in the old council, so the
lane starts the old leader on purpose and waits for `relish council status`
to list it as fenced. Then it does the whole thing again from node 1's own
Raft data instead of a backup.

Retiring a node is harder to observe than it sounds. `relish
decommission-node` answers with a record, and the council counts a retired
identity, but the promise in the design is about something else: within a
refresh, every node refuses the retired node's certificate. So the lane
copies node 3's certificate and key to node 1 and makes an mTLS handshake
with it to the reporting port of nodes 1 and 2, before and after. TLS 1.3
makes this a little subtle. The client finishes its side of the handshake
before the server has judged the client's certificate, so a refusal doesn't
show up in the handshake at all; it arrives as an alert on the first read.
`operations.py probe` therefore reads one byte with a short timeout: a
timeout means the server is waiting for a frame, so it admitted us; an
alert, a reset or a close means it refused. The probe that runs before the
decommission is what makes that reading trustworthy. If an admitted
connection looked like a refusal, the "before" check would fail first, and
the lane would never report a fence it didn't see.

The third lane, `qualify-agent-patch.sh`, runs `relish agent patch` the way
an agent would, with `-o json`, and judges each answer by its `data` rather
than its exit code, because a failing test run is still an answer with exit
code 0. Its canned change adds one line to Bun that logs a marker unique to
the run, so the proof that `try` booted the patched binary is in the
throwaway node's journal. It found a trap before it ran once. On macOS
`patch build` makes its Lima build VM under the name `reliaburger-test`,
which in the default `LIMA_HOME` is the shared development VM other agents
use. The lane sets a `LIMA_HOME` of its own, so its build VM is a different
machine with the same name, and it deletes that one afterwards. It's also
the only one of the three that needs a quiet host: the build is a full Rust
build.

The first run of the by-hand lane, against the published 0.4.0, stopped
after one step with no error at all. The loop read its steps from a file on
standard input, and the first `limactl shell` inside the loop read the rest
of that file as its own input and threw it away, so the loop saw end of file
and finished, happy. It's the oldest trap in shell scripting (`ssh` does the
same), and the fix is to give the loop its own descriptor: `while read -u 3
...; done 3<steps.tsv`. The second run typed all 51 steps from the guide
into three VMs and passed, catalogue pulse included. The third failed at
§3.4, minting the admin token: `systemctl status` had said Bun was active,
and a second later its API still refused connections. A person never sees
that gap, because typing the next command takes longer than Bun takes to
listen. The lane can't simply retry the mint, since a mint that did reach
Bun would leave a second admin token behind, so it waits for the API to
answer first and lists the wait among its deviations.

That deviation didn't last. A person on a slow terminal, or one pasting the
whole block at once, hits the same gap, so the gap belonged in the guide,
not in the lane. §3.4 now waits for `/v1/health` itself, up to two minutes,
before `relish token create`. The lane's own wait and its deviation line
went, and `by_hand.py` refuses a guide whose §3.4 mints before it waits:
the lane keeps the guide honest about the fix it once papered over.

The three lanes then joined the nightly on the train's tip, on probation,
the same safety valve 0.3.6's gate gave a new check: each runs against the
night's staged build after the fast soaks, its record lands beside theirs,
and its row in the night's README says `(probation)`. A failure there is
triaged like any other, but it neither turns the night red nor skips the
job final. Proving a fix stays out: its full Rust build would compete with
the soaks for the quiet host.

The operations lane's first full run found two problems in the lane, not in
Reliaburger. Right after the council came back, `relish wtf` called the
hello service critical, with no healthy backends, while all three replicas
were ready; ten seconds later it was clean. The catalogue catches up with
ready instances a moment after they're ready, so the lane now asks `wtf`
again for up to three minutes and records how long it took, as you would by
running it twice. The second was Lima's. Its shared `user-v2` network, the
one that lets the VMs reach each other, never delivers to a VM again once
that VM has been stopped and started: the other nodes' ARP requests go
unanswered. A power-off is exactly that, so the lane stands in for one. It
cuts node 3 off from the others with an nftables table of its own and kills
its Bun, which is all the cluster can see of a machine that lost power, and
"power on" is a reboot from inside the guest, which keeps the network. The
mTLS probe runs from node 1, so its verdict never depended on node 3's
network.

### A key nobody else trusts

One question was left over. The nightly's soaks install a staged build through `curl | sh`,
so somebody has to build and sign the train's tip every day. With the release key? A
release-signed build of unreleased code is something every cluster that trusts the release
key would accept, the same reason CI doesn't sign the soak build
([the runbook](../releasing.md#soaking-a-candidate-in-ci) has the long version). That was a
decision for the maintainer, not a line of YAML, and the answer was a second key.

A second key on its own isn't enough, though. Signing is only half of it; the other half is
who *trusts* the signature. Relish checks every bun and guest image it installs against the
keys compiled into it, so a nightly signed with a new key would fail its own install unless
the nightly binaries trust that key. And they must trust it without any released binary
trusting it too. That's a job for a Cargo feature. `src/upgrade/keys.rs` now holds two
lists, and picks one at compile time:

```rust
fn compiled_keys() -> &'static [&'static str] {
    if cfg!(feature = "nightly-signing") {
        NIGHTLY_SIGNING_KEYS
    } else {
        EMBEDDED_RELEASE_KEYS
    }
}
```

`cfg!(...)` is the expression form of the `#[cfg(...)]` attribute you've already met. It
evaluates to a plain `true` or `false` when the crate compiles, so the optimiser drops the
branch that can't run, but, unlike `#[cfg]`, both branches still have to type-check in every
build. That's what we want here: `cargo clippy --all-features` sees both lists, and a typo
in either breaks every build, not just the nightly one. Cargo features are additive flags
declared in `Cargo.toml` (`nightly-signing = []`, a feature that turns on no dependencies)
and switched on with `--features`. In Go you'd reach for a build tag; in C, `-D` and an
`#ifdef`.

`build.yml` passes `--features nightly-signing` only when it builds a `release-*` branch, and
signs that build with the `RELIABURGER_NIGHTLY_KEY` secret in a step that only runs there. The
release key's step only runs on `main`. So the trust graph has two islands and no bridge: a
nightly relish refuses a release-signed bun, a released relish refuses a nightly one, and a
released bun never upgrades to a nightly. `package.py` is belt and braces on top: it refuses to
sign a nightly with any key on the release list, and refuses to run at all if the release key
is anywhere in its environment.

The staged nightly gets its own name too, `nightly-v0.2.4-RUN-ATTEMPT`, and the website
installer refuses a mirror by that name unless `RELIABURGER_ACCEPT_NIGHTLY=1` says
qualification is asking. That's a guard rail, so nobody installs one by pasting the wrong URL,
and on a fresh install it's the only one: with the variable set, the bootstrap runs the
nightly's own `install.sh`, which installs the nightly's own `relish`, which trusts the
nightly key. The keys guard the direction that matters, a released binary already on a
machine taking a nightly one. Old nightlies don't pile up either: each
nightly staging deletes all but the newest seven.

## Dependencies are code too

The lockfile is part of the programme. A perfectly tested call into a vulnerable archive
parser remains a vulnerable call, and an optional crate can sit in `Cargo.lock` without
appearing in the compiled graph. We need both facts. `cargo audit` compares every locked
crate with the current RustSec database; `cargo tree -i package` walks backwards from a
package to show why it exists.

That distinction mattered immediately. `tar` handled real image and build archives, so we
patched it. `quick-xml` arrived through the cloud object-store client and parsed remote
responses, so we upgraded `object_store` and migrated its changed Rust API. `quinn-proto`
was locked behind reqwest's optional HTTP/3 support, but `cargo tree --target all` found no
enabled path. We patched it anyway. Cheap uncertainty is still uncertainty.

Two findings had no clean compatible fix. Parquet brings in an unpatched Thrift allocation
issue, and ratatui brings in an `lru::IterMut` soundness issue. The latter affected method
isn't called by ratatui's layout cache. The former can parse a crafted Parquet object when an
operator points the remote log-query command at it, so trusted storage is a compensating
control, not a fix. We wrote both decisions down, named an owner and gave them an expiry.
Both expiries did their job: ratatui 0.30 later brought a fixed `lru`, and moving to
DataFusion 55 removed Thrift from the graph altogether (Chapter 6 tells that story).

A later `rkyv` advisory showed why the compiled graph matters too. Cargo locked
`rust_decimal`'s optional `rkyv` 0.7 dependency, but `byte-unit` disables the defaults that
would enable it. `cargo tree --target all -i rkyv` found no active path, and Reliaburger reads
no rkyv archives. The advertised fix starts at the incompatible rkyv 0.8 API while
`rust_decimal` 1.x deliberately pins its optional integration to 0.7. We recorded a temporary,
expiring exception instead of pretending that changing an unused lockfile version was a fix.
The exception had a condition attached: `make audit` asked Cargo for the active `rkyv`
graph first, and failed if any feature or target activated it, or if Cargo couldn't answer.
The October 2026 dependency refresh (below) retired it. The newer lockfile no longer
carries `rkyv` at all, so the guard's own `cargo tree -i rkyv` failed with "did not match
any packages", and we deleted the exception and the guard together. A test in the suite
now fails if `rkyv` ever comes back.

Then, the day after 0.2.1 finished qualifying, the opposite case arrived. The private keys
of some emSign intermediate certificates had leaked, and RustSec flagged both the root list
we bundle (`webpki-roots`) and the verifier (`rustls-webpki`). Every outbound HTTPS call to a
public endpoint trusts that list: image pulls, object storage, `relish` over `wss://`. A
`cargo update` fixed the verifier and the 1.x root list. But one copy of `webpki-roots`
stayed at 0.26.11, because `tokio-tungstenite` still asks for 0.26, and the audit still
failed on it. That release's source is one line, `pub use parent::TLS_SERVER_ROOTS;`, where
`parent` is the 1.x crate under another name. Rust lets a crate re-export another crate's
items, so 0.26.11 serves exactly the roots of whichever 1.x the lockfile picked, and that's
now the fixed 1.0.10. So the flagged version was safe, but only because of what it
re-exported. We gave the advisory a narrow exception, and a test in `tests/suite/` reads
`Cargo.lock` and fails if any copy of the three crates is older than its fix. The exception
leans on that test. RustSec reached the same conclusion the same day and amended the
advisory to list the 0.26.11 shim as unaffected, so the 12 November review found an
exception that excused nothing and deleted it. The test stays: the shim is only safe while
the 1.x underneath it is.

The repository audit denies every new vulnerability and maintenance warning. Its short
exception list carries a review date (10 February 2027 at the time of writing), and the Make
target fails after that date until we review it. The date lives once, as `AUDIT_REVIEW_DUE`
in the `Makefile`, and a test fails if the `Next review:` line in `.cargo/audit.toml` names
another, so moving one can't leave the other behind. CI runs the audit on changes and releases; a weekly job catches a new advisory
even when nobody changes the source. An exception without an owner and an alarm is just a
quieter way to forget a problem.

Now a green portable run means something narrow and valuable: the portable behaviour ran,
without retries, on this machine. The privileged, cluster, upgrade, slow and benchmark jobs
make their own claims. Smaller claims. Better evidence.

### A fix you never picked up

`cargo audit` answers one question: does a crate we lock have a published advisory? It
says nothing about the bugs upstream fixed quietly, in a changelog line rather than a
RustSec entry. The 0.2.1 release gate found one of those the hard way. A soak powered off a
node while redb was growing the Raft log's file, and on the next start Bun panicked on an
assertion in redb's page manager, every time, until we wiped the node
([#1024](https://github.com/reliaburger/reliaburger/issues/1024)). redb 4.2.0's changelog
describes exactly that crash, fixed. We were on 2.6.3. Nobody had chosen to stay there; we
had just never asked to move.

Two Cargo mechanisms got us there, and both are doing their job. The first is the version
requirement. `redb = "2"` in `Cargo.toml` doesn't mean "version 2". It's a caret range,
`>=2.0.0, <3.0.0`: any release that semantic versioning (semver) promises won't break our
code. Below 1.0 the leftmost non-zero number counts as the major version, so `nix =
"0.31"` takes any 0.31.x and never 0.32. If you know Go, this is close to a `go.mod`
line, which also never crosses a major version, though Go makes that a new import path
(`/v2`) where Cargo just refuses. Python's `~=` operator is the nearest pip equivalent.

The second is the lockfile. When Cargo first resolves the graph it picks the newest
version inside each range, then writes the exact choice, with a checksum, to `Cargo.lock`.
A binary project commits that file, so every build, CI run and release uses the same bytes
until someone runs `cargo update`. That's the point: a release we soaked for eight hours
must be the release we ship. Go's minimal version selection reaches a similar place
differently, by choosing the oldest version that satisfies everyone; Cargo chooses the
newest and then freezes it.

Put those together and the drift is obvious. Our lockfile moved when we added a crate or
fixed an advisory, and at no other time. By October 2026 a plain `cargo update` had 244
compatible updates waiting, and eighteen direct dependencies were a major version or more
behind, redb among them. No range would ever have reached 4.x on its own.

So we made moving routine
([#1026](https://github.com/reliaburger/reliaburger/issues/1026)). The first PR of every
minor release runs `cargo update`, which stays inside the ranges, and the release's soak
then proves the new set. Dependabot opens the same lockfile-only refresh as one grouped PR
each week between releases. Major versions stay deliberate, one crate per PR, because
they're allowed to break an API or a wire format. Dependabot didn't know that at first:
grouping only minor and patch updates doesn't stop it proposing majors, so the day the
config landed it opened eight PRs, one per major, each running the whole CI. Both
ecosystems now ignore `version-update:semver-major` outright
([#1288](https://github.com/reliaburger/reliaburger/issues/1288)). `make outdated` lists them (it runs
`cargo update --dry-run --verbose`, which changes nothing), and a weekly job prints the
list, without ever failing the build. A lag report that broke builds would get muted
within a week. One that nobody reads would rot just as fast, which is why the refresh is a
numbered step in the release runbook, not a good intention.

The first security-relevant major bump shows why. reqwest 0.12 to 0.13 needed two edits
to compile: `query` is an opt-in feature now, and one test called the removed
`tls_built_in_root_certs`. Everything else built first time. And three of its defaults had
moved underneath us.

reqwest 0.12, built with our `rustls-tls` feature, checked public certificates against
the Mozilla root list compiled into the binary, did its crypto with *ring*, and spoke only
HTTP/1.1. 0.13 checks them against the operating system's trust store, falls back to
aws-lc for crypto, and the `http2` feature turns on HTTP/2 in the TLS handshake. We
didn't ask for any of those. We switched off reqwest's default features and picked
`rustls-no-provider`, which brings no crypto provider of its own. That doesn't help,
because of *feature unification*. Cargo builds each crate version once per build, with the
union of the features every dependant asked for. `object_store`, our backup crate, was
already on reqwest 0.13 with `rustls` and `http2`, so our reqwest got them too. If you
know Go modules, there's no equivalent: a Go package has no optional features to merge.
In Cargo a feature is a one-way switch, and any crate in the graph can flip it on for
everyone.

The trust store is the one that bites. On Linux, reqwest 0.13 reads the host's CA bundle
when it *builds* a client, before any request. On a host without one it refuses to build
at all, even for a plain `http://` scrape, and `reqwest::Client::new()` panics. We had
`.unwrap_or_default()` fallbacks that would have turned that into a panic on a node with
a stripped-down image.

So every production client now starts from one function, `http_client::builder()` in
`src/http_client.rs`:

```rust
pub fn builder() -> reqwest::ClientBuilder {
    let _ = crate::tls_provider::ring().install_default();
    reqwest::Client::builder()
        .http1_only()
        .tls_certs_only(bundled_roots().iter().cloned())
}

fn bundled_roots() -> &'static [reqwest::Certificate] {
    static ROOTS: std::sync::LazyLock<Vec<reqwest::Certificate>> =
        std::sync::LazyLock::new(|| {
            webpki_root_certs::TLS_SERVER_ROOT_CERTS
                .iter()
                .filter_map(|der| reqwest::Certificate::from_der(der).ok())
                .collect()
        });
    &ROOTS
}
```

`tls_certs_only` trusts exactly the certificates we hand it: the same Mozilla list 0.12
bundled, from `webpki-root-certs`. `http1_only` puts the handshake back to HTTP/1.1.
Installing ring as the process's default provider matters because reqwest asks rustls for
that default before it reaches for aws-lc. The `let _ =` throws away the error you get
when a provider is already installed, which is the common case after the first call.

`tls_provider::ring()` is a one-line wrapper around `rustls::crypto::ring::default_provider()`.
rustls 0.23.48 marked that function deprecated: ring has no post-quantum key exchange, and
aws-lc does. Calling a deprecated function is only a warning in Rust, but we build with
`-D warnings`, so every one of the forty-odd places that asked for a provider stopped
compiling. We could have switched to aws-lc, but that brings a C and CMake build into
every target we ship, and it deserves its own decision. So `src/tls_provider.rs` is now
the only caller in the crate, with `#[allow(deprecated)]` on that one function. An attribute in `#[...]`
annotates the item that follows it; `allow` silences one named lint there and nowhere else.
When we move to post-quantum key exchange, that's the one line to change.

rustls 0.23.49 went one step further and deprecated `ServerConfig::builder()` and
`ClientConfig::builder()`. Both read whichever provider the process installed first, so a
config's cryptography depended on which code happened to run earlier. The replacement,
`builder_with_provider`, takes the provider as an argument. `src/tls_provider.rs` now has
`server_config_builder()` and `client_config_builder()`, which hand it `ring()` and pick
rustls' safe default protocol versions, TLS 1.2 and 1.3. That last step returns a
`Result`, because a custom provider might support neither version, so the callers that
build a config map the error into their own `ConfigFailed` variant. Two unit tests check
that both builders end up on ring's cipher suites.

`static` with `LazyLock` is Rust's answer to "compute this once, the first time someone
needs it". In C you'd reach for a global and `pthread_once`; in Python, a module-level
value. `LazyLock` runs the closure on first access, from whichever thread gets there
first, and every later access gets the same `Vec`. Returning `&'static [Certificate]`
promises callers the slice lives for the whole program, which a `static` does.

The clients that pin the cluster CA (relish over HTTPS, node-to-node mTLS, certificate
renewal) didn't change behaviour. They hand reqwest a complete rustls config through
`use_preconfigured_tls`, and that config's roots replace reqwest's. They start from
`builder()` anyway, so there's one rule to remember. A unit test enforces it by reading
the source tree and failing on a bare `reqwest::Client::builder()`, `Client::new()` or
`reqwest::get()` outside test code. Other tests check the parts a default could undo: a
server offering `h2` gets `http/1.1`, ring is the installed provider, and a client handed
the wrong cluster CA is still refused.

Test code may still call `Client::new()`, and that read of the CA bundle cost us a flake
there. The permission matrix test in `src/bun/api/permission_tests.rs` sends about 1,170
requests, and it built a fresh client for each one. On a Mac that's 8 µs a client, because
macOS asks its own trust store only when a certificate needs checking. On Linux each build
parses the host's whole bundle: 8 ms a client in a debug build, so about 9 s of the test
went on clients for plain `http://` requests. On CI's coverage run, eight tests at a time on
a four-CPU runner, the test took 25 to 56 s, and on 29 December it ran out of nextest's
60 s. The fixture now builds one client and every request shares it. In a Linux VM the
test went from 8.5 s to 0.36 s; even on a Mac it takes a third of its old time.

Proxies, the other default people worry about, didn't move. Both versions read
`HTTP_PROXY` and friends from the environment, and neither reads macOS or Windows proxy
settings unless the `system-proxy` feature is on, and nothing in our graph enables it.

The `age` bump from 0.10 to 0.12 shows what "deliberate" means. The API we seal the root
CA backup with changed shape, which the compiler caught. What the compiler can't catch is
whether 0.12 still opens a file 0.10 sealed years ago, so that PR first checked in files
sealed by the old build and made the tests open them (chapter 4 has the details). It also
paid a dividend: `age` 0.12 no longer pulls in the unmaintained `proc-macro-error`, so its
`cargo audit` exception went too.

Newest isn't always the right target, though. `age` 0.12 added recipients for P-256
hardware tokens, and its P-256 code isn't optional. On 23 October 2026 RustSec published
[RUSTSEC-2026-0387](https://rustsec.org/advisories/RUSTSEC-2026-0387): some of
`crypto-bigint` 0.5's constant-time operations could branch on secret values. The
advisory failed 0.2.2's third candidate build. We never use P-256 (secrets and backups are
X25519 and scrypt), but that code was still compiled into `bun` and `relish`, and no
`age` release had moved to the patched `crypto-bigint` 0.7. 0.2.2 was halfway through its
gate, so it shipped with a dated exception and a test that keeps the P-256 chain out of
reach ([the 24 October review](../qualification/2026-10-24-dependency-exceptions.md)).
0.2.3 took the cleaner route. `age` 0.11.5, released the
same day as 0.12.1 and so still maintained, has every API we use and none of the P-256
code. Moving back to it removed `crypto-bigint`, `p256` and `hpke` from the build. It also
brought in `proc-macro-error2`, which is unmaintained but runs only inside the compiler.
That's the same kind of finding as the existing `basic-toml` exception, so it got a dated
exception
([the 25 October review](../qualification/2026-10-25-dependency-exceptions.md)). One
unmaintained build-time macro is a better trade than shipping arithmetic with a known
timing flaw in it, even arithmetic we never call.

Six weeks later the trade came out the other way. In November RustSec flagged
`curve25519-dalek` 4.1.3, the curve arithmetic under `age`'s X25519 keys
([RUSTSEC-2026-0620](https://rustsec.org/advisories/RUSTSEC-2026-0620)): its AVX-512
backend could compute a wrong scalar multiplication. That backend only compiles on a
nightly compiler, and we build on stable, so it got a dated exception too. `age` 0.13,
released on 1 December, moved to `x25519-dalek` 3 and the patched `curve25519-dalek` 5.1,
and its i18n macros moved from `proc-macro-error2` to `proc-macro-error3`
([#2568](https://github.com/reliaburger/reliaburger/issues/2568)). One bump removed two
exceptions. The P-256 code came back with it, but on `crypto-bigint` 0.7.12, the patched
line, and a test still fails if any locked `crypto-bigint` is older than 0.7.6.

0.13 also marks the X25519 API `#[deprecated]`. That attribute is how a Rust library says
"this still works, but stop using it": every use compiles, with a warning that names the
replacement. Our CI denies warnings, so the bump failed to build until we answered it. The
replacement is post-quantum keys (`age1pq1...`), and a file sealed to one can't be opened by
an older `age`. Every secret, backup and export key an operator already holds is X25519, so
switching is a format change, not a refactor, and it's a separate decision. Until then
`src/sesame/age_classic.rs` is the one module that calls the deprecated API. It starts with
`#![allow(deprecated)]`: the `!` makes the attribute apply to the whole module it's written
in, rather than to the next item. The rest of the code calls `generate_identity()` and
`parse_recipient()`, and a new use of the old API anywhere else still fails the lint.
Before the bump we sealed a fresh set of fixtures with the 0.11.5 build, as chapter 4
describes, and checked by hand that 0.11.5 and 0.13 each open what the other seals.

The day 0.2.3's candidate built, RustSec published 13 advisories against `zstd` 0.13, the
compression crate under Parquet. The fixed `zstd` 0.14 was already in our lockfile, but
`parquet`, `arrow-ipc` and DataFusion still asked for 0.13, and no DataFusion release yet
uses the arrow version that moves. Cargo can hold two major versions of one crate side by
side, which is why both were there: each dependency gets the version its own `Cargo.toml`
asked for, and nothing we write in ours can overrule that. The only fix was a release we
didn't have. We decompress only Parquet that Reliaburger wrote itself, so the exposure is
low, and the alternative was holding the whole gate for an upstream release with no date.
0.2.3 ships with a dated exception
([the 26 October review](../qualification/2026-10-26-dependency-exceptions.md)), and
[#1366](https://github.com/reliaburger/reliaburger/issues/1366) removes it once DataFusion
moves.

In the end it didn't wait for DataFusion. On 1 November the zstd maintainer published
0.13.4, a patched release of the old line, and every one of the 13 advisories now names it
as a fix. Parquet asks for `zstd` `^0.13.0`, and a caret requirement in Cargo means "this
version or any later one that's semver-compatible", so 0.13.4 satisfies it without anyone
changing a `Cargo.toml`. One `cargo update -p zstd@0.13.3 --precise 0.13.4` moved the
lockfile, and the 12 November review deleted all 13 exceptions
([the 12 November review](../qualification/2026-11-12-dependency-exceptions.md)). The
6 November review had looked only at DataFusion's release, so we ran with exceptions for a
week longer than we needed. The lesson for the next review: check whether the old line got a
fix of its own before waiting on whatever is upstream of it. DataFusion 56 did arrive, on 24 November, and in 0.4.0 it moved Arrow
and Parquet to zstd 0.14.3, so the lockfile holds one zstd line and
`tests/suite/dependency_audit.rs` now refuses anything older
([#1366](https://github.com/reliaburger/reliaburger/issues/1366),
[the 8 December record](../qualification/2026-12-08-dependency-exceptions.md)).

Two days later, with the candidate most of the way through its 24-hour run, RustSec flagged
`pulldown-cmark` 0.13.4, the Markdown parser behind `relish manual`. The advisory's own
text answered the question that matters: is it reachable? The bug needs a parser option,
wikilinks, that we never turn on, and the only Markdown we parse is the manual compiled into
the binary. The fix was a one-line lockfile change, but taking it meant a new candidate and
the whole gate again, for a bug no 0.2.3 user could reach. 0.2.3 shipped with another dated
record ([the 28 October review](../qualification/2026-10-28-dependency-exceptions.md)), and
`main` took 0.13.5 in [#1409](https://github.com/reliaburger/reliaburger/pull/1409). An
advisory is where the review starts, not the verdict.

The night before 0.3.0's candidate was due, RustSec marked three crates unmaintained at
once: `chrono`, `chrono-tz` and `humantime`. Their maintainer had wound the project down and
pointed users at `jiff`, and from that evening every pull request's audit failed. None of
the three is ours. Our code keeps time with `std::time`, but Arrow, Parquet, DataFusion,
`object_store`, `openraft`, the OCI client, the MCP server crate and the Prometheus parser
all use chrono, and DataFusion asks Arrow for `chrono-tz` itself. An unmaintained advisory
has no fixed version to move to, and the newest release of every one of those crates,
Arrow 60 included, still uses chrono, so the only fix was replacing a dozen other projects'
code. The three got dated exceptions
([the 17 November review](../qualification/2026-11-17-dependency-exceptions.md)) and a test
with two jobs: it fails if Reliaburger itself starts depending on one of them, so the
exception can't become cover for new code, and it fails if an exception outlives its crate
in the lockfile. [#2036](https://github.com/reliaburger/reliaburger/issues/2036) removes
them as upstream moves. Unmaintained means nobody will fix the next bug, not that a bug is
known, and that's what a dated exception is for.

The first one went in December, without any code of ours changing. `object_store` 0.14.3
dropped `humantime`, so a `cargo update` took it out of the lockfile, and the test's second
job turned red until the exception went too. The same refresh took `rmcp` 3.13 and
`prometheus-parse` 0.3, which moved to `jiff`. That doesn't retire chrono, since Arrow,
DataFusion, `object_store`, the OCI client and `openraft` 0.9 still need it, but it shrinks
the list, and a new test fails if any crate outside that list starts locking chrono again
([the 13 December review](../qualification/2026-12-13-dependency-exceptions.md)).

Sometimes the next major version isn't there to take. bincode's list said 1→3, and bincode
3.0.0 turned out to be a crate whose only code is a `compile_error!`, published when its
maintainers stopped. No version clears its unmaintained advisory, so "bump it" became
"replace it": gossip, reporting frames and the Raft metadata moved to postcard, which
changed the wire and durable formats along with the crate (Chapter 2 has the details). A
lag report can tell you you're behind. It can't tell you the road ahead still exists.

Sometimes a major version changes nothing you can see. `pem` 4.0.0, the crate that turns
our certificates and keys into the `-----BEGIN CERTIFICATE-----` text nodes keep on disk,
has the same source code as 3.0.6. Only its `base64` dependency and its minimum Rust
version moved. We still didn't take that on trust. A PEM file is a stored format: if the
new crate wrote different line endings (3.0.6 writes CRLF) or wrapped lines at a different
width, every node would rewrite every certificate it owns. So the PR checked in a root CA
certificate and key written by the 3.0.6 build, and
`pem_files_written_by_pem_3_parse_and_rewrite_byte_for_byte` reads them with 4.0.0 and
writes them back, byte for byte. A one-line `.gitattributes` keeps git from "fixing" the
fixtures' CRLFs, which would make the test check the wrong bytes. The bump also left one
`pem` in `Cargo.lock` instead of two, since rcgen 0.14 had already moved to 4.

One crate never showed up in `make outdated` at all. We were on `oci-distribution` 0.11,
and upstream had renamed it `oci-client` and carried on publishing under the new name. No
newer `oci-distribution` will ever exist, so `cargo update` saw nothing to do. A rename is
invisible to every tool that compares version numbers; only reading the changelog, or the
crate page, finds it
([#1045](https://github.com/reliaburger/reliaburger/issues/1045)). Before we moved, we
checked that `oci-client` 0.18 was a real, maintained release. bincode had just shown us
that the next version can be a tombstone.

`oci-client` 0.18 sits on reqwest 0.13, so the same three defaults moved, but
`http_client::builder()` can't help: `oci-client` builds its reqwest client inside and
takes only a config struct. That struct has a `tls_certs_only` field, so registry pulls
trust the same bundled Mozilla roots, and we install ring before building the client. It
has no HTTP version setting, so registry pulls offer HTTP/2 and use it when the registry
agrees. Chapter 1 shows the code. A test pins the HTTP/2 offer, so the difference stays a
known one rather than a surprise.

The `sha2` bump from 0.10 to 0.11 had the opposite risk. RustCrypto's hash crates move
together on a shared `digest` trait crate, and 0.11 swapped the fixed-size array type a
hash returns: `generic-array` gave way to `hybrid-array`. Code that hex-encodes the
result or turns it into a `[u8; 32]` either compiles or it doesn't. But SHA-256 is
everywhere in Reliaburger: image and blob digests, the self-upgrade binary hash in every
signature envelope, the Raft snapshot checksum, the export checkpoint's file ids. Every
one of those is stored or compared with a value written by an older build, so a digest
that came out different would be an outage, not a compile error. Most of the existing
tests compared one hash with another computed by the same code, and that proves nothing
across an upgrade. So the PR first pinned each use to a *known answer*: the published
SHA-256 test vector for `"abc"`, `ba7816bf…20015ad`, or a fixed input with its digest
worked out once, outside our code. Those tests passed on 0.10 before the version moved, and
they'd fail the moment a new crate changed a single byte. The HMACs on gossip and webhooks
and the API-token hash never moved: they use `ring`, whose `hmac::verify` already
compares tags in constant time.

`tokio-tungstenite`, the WebSocket client behind `relish logs -f` and the TUI's live log
and event panes, went from 0.28 to 0.30 with nothing to fix. Its own source didn't change
beyond a doc comment; it just follows `tungstenite`, whose two releases tightened the
server's check on `Sec-WebSocket-Key` and let clients send header values that aren't
visible ASCII. The question worth asking was the one reqwest raised: does a `wss://`
connection still trust what it trusted before? With a cluster CA, `ws_connect` hands
tokio-tungstenite our own rustls config, and two tests already prove it accepts the
cluster's certificate and refuses an unrelated CA's. Without one, tokio-tungstenite builds
its own config from the bundled `webpki-roots` (the `rustls-tls-webpki-roots` feature),
using whichever crypto provider the process installed, and we install ring first. The new
test `websocket_without_a_cluster_ca_refuses_a_private_certificate` pins that fallback: a
server with a private certificate must fail verification, so a release that quietly
stopped checking certificates would turn it red. A quiet switch to the OS store wouldn't,
since a private CA isn't in that either, so for that we read the diff: the TLS code in
0.30 is byte for byte the same as 0.28's. The bump also leaves two
`tungstenite` versions in `Cargo.lock` for now. Our server side is axum's WebSocket
support, which still uses 0.29, and the two meet only on the wire.

`base64` 0.22 to 0.23 got the same treatment. base64 sits under values we store and
send: every `ENC[AGE:...]` secret, the join and workload certificate bundles, registry
Basic credentials, cosign signatures, and each segment of the workload JWTs we mint. If
0.23 had changed its alphabet or how strictly it reads padding, an old secret could stop
decrypting or a new token could stop verifying somewhere else. So known answers went in
first, worked out with Python's `base64` rather than with our own encoder: `"f"` must
encode to `Zg==` in the standard alphabet and to `Zg` in the unpadded URL-safe one, and
the bytes `fb ff bf` must come out as `+/+/` and `-_-_`. Decoding must still refuse a
missing or non-canonical pad. The tests passed on 0.22 and pass unchanged on 0.23. The
release's headline is a SIMD engine, but we still name `general_purpose::STANDARD` and
`URL_SAFE_NO_PAD`, the scalar engines, so nothing we run changed underneath. pem 4 had
already brought 0.23 into the lockfile; 0.22 stays there for now, because age, axum,
k8s-openapi and oci-client still use it.

`toml` 0.8 to 1.1 is the opposite case: a new parser and a new writer under an API that
barely moved. Two call sites noticed. `relish fmt` hands `toml_edit` a table position,
which is now an `Option<isize>` instead of a `usize`, and one test called
`.parse::<toml::Value>()` on a whole file. Since 0.9, `Value`'s `FromStr` reads a single
value, like `3` or `"nginx"`, so a document has to go through `toml::from_str`. That test
would still have compiled. It would have failed at run time, which is the worse kind of
break.

TOML is in every config file a user writes, so "it compiles" wasn't the bar. We parsed every
`.toml` file in the repository and every TOML block in the docs, 408 of them, with both
versions and compared the trees, then ran the old and new `relish fmt` and `relish export`
over all of them. The parses matched, and so did every formatted file. Only the error
messages moved. 0.9 stopped handing keys to serde in the order the file wrote them, unless
you switch on the `preserve_order` feature. A file with two mistakes in it reported the one
that sorts first, `colour` on line 4 before `replcias` on line 3, and an error that skips
the first mistake you made reads like a bug. So we turned the feature on, and
`parse_config_reports_the_first_mistake_in_the_file` pins it. The feature also makes
`toml::Table` remember insertion order instead of sorting its keys, which changes one output:
`relish setup` now writes `[node]` above `[cluster]`, in the order it asks the questions.
Nothing stores TOML durably (the Raft log and the job store hold JSON), so no cluster
format changed. And `toml_edit` moved to 0.25 with it, the release that shares `toml` 1's
parser, so `Cargo.lock` holds one `toml_edit` instead of two.

`rand` wasn't on the original list at all; it turned up when we reread `Cargo.toml`. Going
from 0.8 to 0.10 crossed two releases of renames: `thread_rng()` became `rng()`, `gen` and
`gen_range` became `random` and `random_range`, the `Rng` trait became `RngExt`,
`choose_multiple` became `sample`, and `OsRng` became `SysRng`. The compiler finds every
one of those. What it can't find is a secret quietly moving to a weaker source, so the PR
checked where each random value goes. API tokens, join tokens, session keys, nonces and
signing keys come from `ring`'s `SystemRandom`, which the bump doesn't touch. The
`relish dashboard` launch and session tokens were the exception: they read `OsRng`
directly. They now read `SysRng`, the same operating-system source under its new name.
`SysRng` can fail where `OsRng` panicked, so `DashboardSession::new` returns the error
instead. Everything else, from registry upload ids to temporary file names, comes from
`rand::random()`, which uses the thread-local generator: still ChaCha12, still seeded from
the operating system and reseeded every 64 KiB, exactly as in 0.8. Port and peer choice
use the same generators.

The seeded tests were the other thing to check, and one of them did care. Mustard's
rescue test replays seed 830, a schedule that strands a gossip member until push-pull
saves it. 0.10 changed how `choose` maps random bits to an index, so seed 830 now
converges on its own. The test has a guard for exactly this, an assertion that the seed
still strands without push-pull, and the guard failed. We rescanned the same 100,000
seeds, picked the new first stranding schedule (seed 160) and updated the numbers in
Chapter 2. What the test checks didn't change, only which seed it checks it with.

And sometimes the compiler does all the reviewing. `nix`, our wrapper over Unix system
calls, went from 0.29 to 0.31, and 0.30 moved its file-descriptor functions to *I/O
safety*. In 0.29, `fcntl`, `fstat`, `fchown`, `syncfs` and the `*at` calls took a
`RawFd`, a bare `i32`, so any integer would do, including one whose descriptor was already closed and
reused. Now they take anything that implements the `AsFd` trait: a `File`, an `OwnedFd`,
a `nix::dir::Dir`, or a `BorrowedFd` (Chapter 8 introduced the pair). The compiler refused
eleven call sites, all in the same shape: we'd called `.as_raw_fd()` to hand nix an
integer. The fix was to hand over the owner instead:

```rust
let stat = fstat(&top).map_err(io)?;
// ...
let stat = match fstatat(&*parent, name.as_c_str(), AtFlags::AT_SYMLINK_NOFOLLOW) {
```

`&top` borrows the open `Dir`, and the borrow checker now proves it stays open for the
call. `&*parent` reaches through the `Rc<Dir>` (a reference-counted pointer, so several
children can share one parent directory) to borrow the `Dir` inside it. In C the same
code would compile with a stale integer and fail at run time, if you were lucky. One call
site, the `syncfs` that flushes an unpacked image, carried a comment promising "`directory`
stays open for the whole call, so the descriptor is valid". That promise is now the
compiler's job, so the comment went. The old `*at` signatures also took `Option<RawFd>`, where `None` meant "the current directory";
the new ones take a descriptor and leave that case to `AT_FDCWD`. We never passed `None`,
so nothing moved. Raw descriptors are still around where nix kept them, such as
`connect`, and in our own `unsafe` blocks that call `libc` directly. nix 0.29 still has
an entry in `Cargo.lock`, because `termwiz`, behind a ratatui backend we don't switch on,
pins it. Cargo records every optional dependency it might need, but it compiles only
those whose features are on, so `cargo tree -i nix@0.29.0` prints nothing.

`dirs` 6 to 7 went the other way: nothing for the compiler to catch, and the kind of bump
that's easiest to get wrong quietly. `dirs` answers "where is this user's home, data or
cache directory?", and we build `~/.reliaburger` (contexts, tokens, dev clusters), bun's
fallback stores and the job bench's image cache on its answers. If a new version returned a different directory,
nothing would fail: users' files would just seem to vanish, because we'd be looking
somewhere else. The 7.0 changelog has one breaking change, and it's Windows-only:
`preference_dir` moved from local to roaming app data. We don't call `preference_dir`,
and the macOS and Linux code didn't change. Even so, the tests came first.
`tests/suite/user_directories.rs` re-runs its own test binary with a throwaway `HOME`
(changing `HOME` inside a running test binary would race every other test) and pins each
answer: the home directory is `$HOME`, the data and cache directories are
`~/Library/Application Support` and `~/Library/Caches` on macOS and `~/.local/share` and
`~/.cache` on Linux, the XDG overrides count on Linux only, and relish state and node data
both land in `~/.reliaburger`. They passed on 6 before the version moved.

`criterion` 0.5 to 0.8 is a dev-dependency, so no node ever runs it, and our benchmark code
built unchanged. The risk sat somewhere else: the task-array gate doesn't read Criterion's
console output, it reads the files Criterion leaves behind. `bench_baseline.py` walks
`target/criterion` for `new/estimates.json`, names each benchmark by its directory, and takes
`mean.point_estimate`. The re-measure hands Criterion an anchored regular expression as its
filter. Any of those could have moved in three major versions, and the gate would then have
compared nothing, or re-measured nothing, without failing. So the PR checked each one against
both versions' source, then ran the suite under 0.5, saved a baseline from it, ran it again
under 0.8 and had `bench_baseline.py compare` read the new run against the old baseline.
Every benchmark found its baseline under the same name, so `main`'s saved baseline carries
over and no run starts from scratch. The 0.8 run's estimates and the 0.5 baseline are now a
fixture, so `make test-ci-scripts` fails if a later Criterion moves them. A forced re-measure
with a tighter limit ran exactly the two benchmarks named in its anchored filter, and not
their `executor/process_true_256` siblings. (The ratios themselves said more about the laptop
than about Criterion: the 0.5 run shared it with other release builds, and the whole 0.8 run
came out at 0.42 of it. That's the runner factor doing its job.) What
did change is inside the measurement: before each sample, 0.8 moves the stack by a different
number of bytes, so that one lucky memory alignment can't flatter a whole run.

The lockfile pins what we tested. It doesn't promise that what we tested is any good.

## Asking the cluster what it can do

Everything above is about *our* tests — the ones that run in CI, against code, before it
ships. The rest of this chapter is about a different animal: tests that run against a
cluster that's already up, from the outside, as a user.

`relish test` deploys real workloads onto a real cluster and checks they behave. That
raises a question CI never had to answer. Our CI knows exactly what it built. A running
cluster is whatever the operator configured — eBPF on or off, ingress bound or not,
a council or a single node. So what does a test do when the thing it tests isn't there?

There are three states, and they're easy to conflate:

1. The subsystem works.
2. The subsystem is switched off.
3. The subsystem is broken.

Guessing from responses collapses all three. A 404 from `/v1/metrics` looks identical
whether Mayo was never configured or has fallen over. Get that wrong in a test runner and
you produce the two worst outcomes available: a failure that isn't one (noise, which
teaches people to ignore red), or a pass that isn't one (a hollow green, which is the very
thing this chapter opened by complaining about).

So the cluster tells you. `GET /v1/capabilities`:

```json
{
  "version": "0.1.0",
  "environment": "staging",
  "container_runtime": "runc",
  "cluster": true,
  "node_count": 3,
  "metrics": true,
  "council": true,
  "ebpf": false,
  "ingress": true,
  ...
}
```

A test that needs eBPF sees `"ebpf": false` and reports **skipped, with the reason**,
which is honest in a way that neither red nor green would be.

### Derived, never asserted

The whole value of this endpoint is that it's true, so not one field is a literal:

```rust
let wired = WiredSubsystems {
    metrics: state.mayo.is_some(),
    logs: state.log_store.is_some(),
    council: state.council.is_some(),
    // …
};
```

`ApiState` carries `Option<Arc<RwLock<MayoStore>>>` and friends. That `Option` isn't
defensive coding — it's the wiring itself. A node built without metrics has `None` there,
and no amount of configuration can make it `Some`. Reporting `is_some()` reports what was
built. This is a small illustration of something Rust does well: the type already
encodes "might not exist", so the capability report is a rename of information the
program was carrying anyway. In a language where everything is nullable, you'd be
maintaining a separate registry of what's switched on, and it would drift.

Two fields resisted the pattern, and both are worth the detour.

**eBPF** is configured *and* observed. `[ebpf] enabled = true` says the operator wants it;
whether the programs actually loaded and attached is a different fact, and a node that
tried and failed logs a warning and carries on without enforcement. So the capability is
`ebpf.is_attached()` at load time, not the config flag. Reporting intent as achievement is
exactly the lie this endpoint exists to prevent.

**Fault injection** was going to be `true`, because the Smoker API is always mounted. Then
it's not information — a caller learns nothing from a field that's always the same. What
they actually want to know is whether any fault can *do* something, and that varies:
cgroup faults need Linux, network faults need eBPF, node-level faults need a cluster plane
to disturb. So:

```rust
fault_injection: statics.cgroup_faults || statics.ebpf || cluster,
```

If a field would always be `true`, it isn't a capability. Either derive it from something
real or delete it.

### Policy decides whether we're allowed to break things

`[cluster] environment` remains useful descriptive metadata. It is a poor
authorisation boundary. It's free-form, absent by default and easy to misspell.
The first proposal treated an untagged cluster as non-production and let a
client-side `--override` bypass the check. Both failures point towards doing
more damage.

The capabilities response now carries the server's typed `[testing]` policy.
Its safety class defaults to `unknown`, and unknown is protected. Each operation
class has its own allowlist entry and minimum authenticated role. Protected
mutation needs a second server-side gate. A confirmation flag can record the
operator's acknowledgement, but it cannot add a permission the server didn't
grant. This is an interlock, not a warning label.

## A workload in your pocket

`relish test` needs something to deploy. The obvious answer is a public image
— `nginx`, or a hello-world container — and it's the wrong one twice over.

It makes the test suite depend on the internet, so a registry outage becomes a
failing cluster test and everyone learns to distrust the result. And it decouples
the workload from the orchestrator: you'd be testing whatever `nginx:latest`
means today against whatever `bun` means today, and when the pair stops working
you get to find out which moved.

So the test workload ships *inside* the orchestrator. `bun testapp` runs a small
HTTP server that every node already has, because every node already has `bun`.
Version-locked by construction, no registry involved.

There's one catch. Since 0.2.1 the process runtime runs no images (#914), so
the `process-grill` profile launches `bun testapp` as an `exec` app of
`/usr/local/bin/bun`, and that path has to be in the node's
`[process_workloads] allowed_binaries` like any other. Shouldn't the profile
just allowlist it itself? We looked at that in 0.2.2 (#935) and said no. The
client can't touch a node's policy, which is the point of a policy. And Bun
quietly allowing its own binary would let anyone who can deploy an `exec` app
run the node agent, as root, with whatever arguments they like: a second agent,
`bun testapp` on any port, every subcommand we add later. An operator who wants
the catalogue on a process node adds the line and owns that choice. Without it,
the cases fail at deploy, refused by the node or left unplaced by the
scheduler, with a reason that points at the host binary.

It's a hand-rolled TCP server rather than axum, which looks like the wrong call
until you remember where it runs: inside a container, in its own network
namespace, on a node under deliberate stress. It should have no opinions and no
dependencies.

### The bind address is not a detail

The original bound `127.0.0.1`. As an in-process test fixture that's exactly
right — nothing else should reach it.

As a *workload*, it's fatal. A container gets its own network namespace, so
loopback inside the container is not loopback on the node. The agent's health
check would connect to the node's own loopback, find nothing, and mark a
perfectly healthy app dead. Worse, it would do so consistently, which reads as a
real bug in health checking.

Binding `0.0.0.0` fixes it and costs nothing: it accepts on every interface,
loopback included, so the in-process tests are unaffected. When code moves from
"test fixture" to "thing that runs in production shapes", its assumptions about
the network are the first thing to re-examine.

### Two paths that ignore the mode

The app's `TestAppMode` is its identity: a `Hang` app hangs, an `UnhealthyAfter`
app starts failing on cue. Every path gets the same treatment, which is what
makes the modes useful.

Two paths break the rule, because tools need them whatever behaviour is being
simulated:

```rust
pub fn special_route_response(path: &str) -> Option<String> {
    // /payload?bytes=N  → exactly N bytes, for throughput measurement
    // /env/NAME         → the variable's value, or 404
}
```

`/env/NAME` earns its place. Chapter 4 decrypts `ENC[AGE:...]` secrets at
container start — but how does a *test* prove the workload got the plaintext?
Asking the API is circular: it tells you what it believes it did. Reading the
variable from inside the process is the workload's own testimony, which is the
only evidence that counts.

`Option<String>` is doing the routing here, and it reads nicely: `Some` means
"this is a special path, here's the response", `None` means "not mine — let the
mode decide". No sentinel, no flag, no separate `is_special_path()` that could
disagree with the handler.

There's one exception to the exception. `Hang` hangs on the special paths too,
because a hanging app that helpfully answers `/payload` isn't hanging, and a
test that relies on it hanging would quietly stop testing anything.

### A size on the wire is a claim

`/payload?bytes=N` takes its size from the query string. That's the same shape as
the Raft frame reader in chapter 4: a number from a stranger, used to decide how
much memory to allocate. So it gets the same treatment — clamped to a ceiling,
not honoured.

It would be easy to argue this one doesn't matter. It's a test app; who would
attack it? But it runs as a real workload on real clusters, sometimes on the
same node as real work, and "who would attack it" is a question with a poor
track record. The bound is one `.min()` call.

### One parser, two front doors

`bun testapp` and the standalone `testapp` binary run identical code, and they
used to have identical-looking `match` statements over the mode string. Note the
tense: they had *drifted*. The library grew an `exit-after` mode; the standalone
binary's parser never learned about it, so passing `--mode exit-after` there
printed "unknown mode" for a mode that existed.

Duplicated logic doesn't stay duplicated, it diverges — and the divergence is
invisible until someone uses the path you forgot. Both now call one
`parse_mode`, and its error message lists the valid modes from a single place,
so the next mode can only be added once.

## A test framework in four types

`relish test` needs to describe a run: which cases exist, what each one did,
and what the whole thing amounts to. Four types carry that, and two of them
teach something about Rust.

### An outcome with data attached

The tempting shape is a boolean, or `Result<(), Error>`. Both are wrong here.
A case still has four top-level states, but a timeout is not a fifth verdict:

```rust
pub enum TestOutcome {
    Pass,
    Fail { reason: String },
    Skipped { capability: Capability, reason: String },
    Unknown { kind: UnknownKind, reason: String },
}
```

This is a Rust enum — a *sum type*, not the integer constants C calls an enum.
Each variant can carry different data. `Fail` explains the assertion,
`Skipped` names the capability which was proven absent, and `Unknown` says why
the runner couldn't establish a verdict.
Coming from Go you'd model this as `(bool, error)` and rely on a convention
about which combinations are legal; coming from Python you'd raise different
exception classes and hope every caller catches the right ones. Here the
illegal states can't be written down: there is no `Pass` with a failure
message.

`Skipped` only means one thing: fresh capability evidence says the requested
facility isn't available. A timeout isn't a skip. A collector error isn't a
skip. A case deciding at runtime that it would rather not run isn't a skip
either. Those are all `Unknown`, because we don't have enough evidence to say
pass or fail. This sounds fussy until a production gate turns green because
the API was down. Then it sounds obvious.

Cleanup gets an independent outcome (`Confirmed`, `NotRequired`, `Failed` or
`Unknown`). A case can pass its assertion and still leave a workload running.
Keeping cleanup outside `TestOutcome` records both facts instead of letting
one overwrite the other.

How does a case body say "unknown" rather than "failed"? The first version used a convention: an error message starting with `__unknown__:` was downgraded. That meant a workload printing `__unknown__:connection refused` could turn its own failure into missing evidence, which is a lot of power to hand a string. Case bodies now return a typed error:

```rust
pub enum CaseError {
    /// An observed assertion or operation failed.
    #[error("{0}")]
    Failed(String),
    /// Available evidence cannot establish a verdict.
    #[error("{0}")]
    Unknown(String),
}

impl From<String> for CaseError {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}
```

`impl From<String> for CaseError` teaches Rust how to turn a `String` into a `CaseError`, and the `?` operator uses exactly that conversion when it propagates an error. So a case can keep writing `something().map_err(|e| e.to_string())?` and every such error becomes `Failed`, whatever it says. The only way to get `Unknown` is to construct it on purpose, through a small `unknown(reason)` helper. The runner never reads the message to decide.

The serde attributes matter for the same reason:

```rust
#[serde(rename_all = "snake_case", tag = "status")]
```

`tag = "status"` produces `{"status": "fail", "reason": "..."}` rather than
serde's default nesting. It's the shape a `jq` one-liner in someone's CI
expects, and once shipped it's an API — hence `schema_version` on the report
and a snapshot test pinning the whole thing.

### Counters that can't lie

`TestReport` carries `total`, `passed`, `failed`, `skipped` and `unknown`
alongside the full results list. Two representations of the same facts is an invitation for
them to disagree, and a summary line contradicting the list beneath it
destroys trust in both.

So the counters are *derived* in one place, from the results, at construction:

```rust
let passed = results.iter().filter(|r| r.outcome == TestOutcome::Pass).count();
```

Not incremented as tests finish. Incrementing works right up until an early
return or a `?` skips one, and then the arithmetic is quietly wrong forever.
A test asserts the four parts sum to the whole.

### Why a test case can't just be an async fn

Here's a piece of Rust that surprises people arriving from Go, where you'd
write `[]func(ctx) error` and move on.

```rust
pub type TestFn = fn(TestContext)
    -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
```

That's a lot of machinery for "a list of test functions". Every layer is
load-bearing.

An `async fn` isn't really a function that runs — it's a function that
*returns a future*, and the compiler generates an anonymous type for that
future, unique to each `async fn`. Two async functions with identical
signatures return two different types. So there is no `fn` type they can share
and no way to put them in a `Vec` directly.

The escape is a trait object: `dyn Future`, which erases the concrete type and
keeps only the behaviour. But a trait object has no size known at compile time,
so it must live behind a pointer — hence `Box`.

And `Pin` is the one with a real story. A future generated from an `async fn`
can hold references *into itself*: if you write `let x = something(); foo(&x).await;`
the generated state machine has a field for `x` and a field pointing at `x`.
Move that struct in memory and the pointer dangles. `Pin` is the type-level
promise that it won't move once polled. Rust makes you say this out loud;
languages with a garbage collector and heap-allocated coroutines never have to
because everything is already behind a pointer.

We wrap it in a small macro so the catalogue stays readable:

```rust
TestCase {
    name: "schedule_fixed_replicas_across_nodes",
    group: TestGroup::Scheduling,
    requires: &[Capability::Cluster, Capability::MultiNode],
    lease: LeaseScope::Applications,
    run: testkit_case!(schedule_fixed_replicas_across_nodes),
}
```

`requires` is the graceful-skip mechanism from earlier in this chapter, in its
final form: the runner compares it against `/v1/capabilities` *before* running
the body, so an unsupported case is skipped without side effects rather than
failing halfway through setup.

`lease` says what kind of server-owned lease the case's resources live under
(more on leases below). An application lease refuses jobs, so a case that
applies one says `LeaseScope::NodeJobs`. That used to be implied by the group:
the runner gave a job lease to the `jobs` group and an application lease to
everything else. The `process-workloads` group has two job cases too, so they
failed at their very first apply, before any job ran (#742). A group is where
a case is *reported*; what it owns is a separate fact, so now each case says
it, and a unit test pins which cases take a job lease.

### A prefix as a safety net

Production runs acquire server-owned leases for their apps and namespaces.
The server checks exact ownership before cleanup; a familiar name is not proof
of ownership. Names still use `rbtest-{run}-{seq}` for recognition. The
lease-free path that focused unit tests use also checks that prefix:

```rust
pub fn is_test_namespace(namespace: &str) -> bool {
    namespace.strip_prefix(TEST_NAMESPACE_PREFIX)
        .is_some_and(|rest| rest.starts_with('-'))
}
```

Note the second condition. `starts_with("rbtest")` alone would match
`rbtestingground`, which might be somebody's real namespace — and the worst
thing this tool could do is stop an operator's apps because a name looked
similar. Requiring the separator makes the match exact in the way that
matters. The check is a named function with its own test rather than an
implication of how the name was built, because "we construct them correctly so
they'll always match" is an assumption, and this is not a place for
assumptions.

## Running them all without a stampede

We have a catalogue of cases and a way to select from it. Now something has to
actually run them. That something is the runner, and it exists so a case body
never has to. A case is a plain `async fn` that applies some config and asserts.
Three concerns that would otherwise clutter every one of them live in the runner
instead: how many run at once, what happens when one hangs, and who cleans up.

Start with concurrency. Forty cases against a three-node cluster, all deploying
apps at the same instant, is not a test — it's a load spike that makes every
case flaky. So the runner caps how many run at once with a semaphore:

```rust
let semaphore = Arc::new(Semaphore::new(config.parallel.max(1)));
```

A semaphore is a counter with a waiting room. `parallel` permits go in; a task
that wants to run takes one and gives it back when it finishes; a task that
finds none waits. The subtle part is *where* you take the permit. Acquire it
before spawning and you've bounded how many tasks you queue, which is not the
same thing at all — you'd spawn all forty and they'd all start. Acquire it
*inside* the spawned task and you've bounded how many actually run:

```rust
set.spawn(async move {
    let _permit = semaphore.acquire().await.expect("never closed");
    run_one(&case, client, namespace, capabilities.as_ref(), timeout).await
});
```

The `_permit` is held for the case's lifetime and dropped when the task ends,
which is what hands the permit to the next waiter. There's no explicit release
call — the `Drop` does it — which is the same ownership story as a mutex guard,
one of the places where Rust's "resources are freed when their owner goes out of
scope" rule quietly does the bookkeeping a Go `defer` would do by hand.

Next, hanging. A health check that never returns, a deploy that never
completes — a case can wedge, and one wedged case must not take the run with it.
Every case gets one absolute deadline. Polls, API calls and assertions inherit
the remaining budget; they don't each start a fresh two-minute timeout:

```rust
match deadline.run("case", body).await {
    Ok(Ok(Ok(())))      => TestOutcome::Pass,
    Ok(Ok(Err(reason))) => TestOutcome::Fail { reason },
    Ok(Err(panic))      => TestOutcome::Unknown {
        kind: UnknownKind::Panicked,
        reason: panic.to_string(),
    },
    Err(_)              => TestOutcome::Unknown {
        kind: UnknownKind::TimedOut,
        reason: "case exceeded its deadline".into(),
    },
}
```

The case body runs in a nested Tokio task. That detail is easy to miss. If the
outer task owns both the body and cleanup, a panic kills the owner before it
can clean anything. The nested task turns the panic into evidence and leaves
the owner alive.

Then teardown. The runner attempts it after every case and records a separate
cleanup outcome:

```rust
let cleanup = context.teardown(cleanup_deadline).await;
```

Note "after every case" — pass, fail *or* timeout. It's tempting to only clean
up after a pass, but that's exactly backwards: the case that failed halfway is
the one that left a workload running. Teardown is the runner's job precisely so
a case body can `return Err(...)` the moment something's wrong without a pile of
cleanup code first. Teardown reverses exactly the faults it injected, releases the
server-owned lease and checks runtime absence. Timeout or unreachable peers
mean unknown cleanup; they do not prove the resources are gone. The server's
expiry reaper can still finish later. We record timeout, API failure and a
workload which remains present as cleanup evidence. Discarding the result with `let _ =` would make
the happy path shorter and the report less true.

Two smaller decisions round it out. Cases finish whenever they finish — a
250-millisecond case beats a 30-second one to the join — but a report where the
rows jump around between runs is a report nobody trusts. So each case carries
its catalogue index, and the results are sorted back into order at the end.
There are two panic boundaries. The nested body catches a case panic while the
owner still has its context for cleanup. The outer join set keeps a second
identity map in case the runner itself panics:

```rust
let mut identities: HashMap<tokio::task::Id, (usize, String, TestGroup)> = ...;
```

An outer task which panics can't return its name and index, so we record them
out here, keyed by task id, and look them up when the join comes back as an
`Err`. One mishandled case shouldn't blank a forty-case run.

One thing the runner deliberately does *not* do is pause the clock. Elsewhere in
this book we drove time with `tokio::test(start_paused = true)` to make a
health-check test instant. The runner spawns tasks, and a spawned task can
advance the virtual clock out from under the code driving it — a trap we've hit
before in this codebase. So the runner is timed against the real clock, and its
own tests use small real durations: a 50-millisecond timeout against a case that
sleeps for 30 seconds proves the timeout fires without making anyone wait.

## A green result needs a profile

Should a missing eBPF capability fail the run? On a developer's Mac, no. On the
rootful-runc acceptance job which promised to test the Linux data plane, yes.
The result alone can't answer that question, so the report records one of four
profiles: `development`, `full-runc`, `full-apple` or `process-grill`.

The development profile may accept a typed skip for a facility the node proved
absent. A full profile marks the cases it requires. A required skip, any
`Unknown`, missing observed evidence, or failed/unknown cleanup makes the run
non-zero. We keep the skipped row as `Skipped`; we don't rewrite history as
`Fail` just because the profile rejects the run.

Safety has a similar split. The old proposal used a free-form
`[cluster].environment` and let `--override` weaken a production check from the
client. A typo such as `prodution` was enough to make the cluster look safe.
Now `node.toml` owns a typed policy:

```toml
[testing]
safety_class = "development"
allowed_operations = [
  "read_diagnostics",
  "provision_isolated_workloads",
]
max_lease_seconds = 900
```

The default safety class is `unknown`, and unknown is protected. The server
checks the authenticated role, the operation allowlist, protected-cluster
policy and explicit acknowledgement. Acknowledgement records consent; it
doesn't grant permission. There is deliberately no `relish test --override`.

## The exit code is the message

`relish test` is the operator's door into all of this. It builds a client, asks
the node `/v1/capabilities`, selects the cases that fit, runs them, and prints a
report. The interesting design decision is what it *returns*.

Every other Relish command returns `Result<(), RelishError>`, and the binary
maps it the obvious way: `Ok` is exit 0, `Err` prints to stderr and exits 1.
That's fine for `apply` or `stop` — either it worked or it didn't. But a test
run has a third state. "The suite ran and everything passed" and "the suite ran
and two cases failed" are *both* `Ok` as far as the tool is concerned: nothing
went wrong with `relish test` itself. Yet CI has to tell them apart, because the
whole point of running the suite in a pipeline is to fail the pipeline when a
case fails.

So the diagnostic commands return a small enum instead:

```rust
pub enum CommandOutcome {
    Clean,     // ran fine, nothing wrong — exit 0
    Problems,  // ran fine, found failures — exit 1
    Warnings,  // ran fine, only warnings — exit 3
    Exited(u8), // `relish exec`: the remote command's own exit code
}
```

`Warnings` exited 2 until the 0.2.2 CLI review (#522) noticed that clap
already exits 2 for a usage error, so `relish wtf --aap web` (a typo) and a
degraded cluster looked the same to a script. One of them had to move, and
clap's 2 is the Unix convention scripts already expect, so warnings took 3.
`Exited` came in the same review: `relish exec` used to turn every failure into
an HTTP 404 and every success into exit 0, whatever the command did. Now the
API answers `{"output", "exit_code"}` and the binary exits with that code,
through the same `finish_outcome`. A `u8` payload is all a process exit code
can carry; a code outside 0 to 255 maps to `Problems`, so it can never read as
success.

`relish test` maps a report rejected by its profile to `Problems` and a clean
one to `Clean`. That includes assertion failures, unknown evidence, required
skips and unconfirmed cleanup. (`Warnings` is for `wtf`, later — a cluster
that's degraded but not broken.) The binary keeps a second little function
next to the original `finish`:

```rust
fn finish_outcome(result: Result<CommandOutcome, RelishError>) -> ExitCode {
    match result {
        Ok(outcome) => ExitCode::from(outcome.exit_code()),
        Err(e) => { eprintln!("error: {e}"); ExitCode::FAILURE }
    }
}
```

Read the two arms carefully, because they encode the distinction. An `Err` is
still a *tool* failure — the agent was unreachable, a flag was malformed — and
exits 1 with a message. An `Ok(Problems)` is the tool succeeding and reporting
bad news, and *also* exits 1, but silently, because the report already said
everything. Same exit code, two very different events, and the code says which
is which. This is the sort of thing Rust's enums make pleasant: the states are
named, the `match` is exhaustive, and there's no magic integer floating around
that a reader has to decode.

The same review looked at `--output`. It's a *global* flag (`global = true` in
clap), so clap accepts it after any command, and that's the trap: `relish -o
json inspect web` parsed, ran, and printed the human table, because `inspect`
never looked at the flag. A script asking for JSON got text and broke on its
first parse. So `main` now asks before dispatching:

```rust
fn output_refusal(command: &Command, output: OutputFormat) -> Option<String> {
    let format = match output {
        OutputFormat::Human => return None,
        OutputFormat::Json => "json",
        OutputFormat::Yaml => "yaml",
    };
    match output_support(command) {
        OutputSupport::Structured => None,
        OutputSupport::Interactive => Some(format!(
            "this command is interactive, so it has no {format} output; drop --output (or -o)"
        )),
    }
}
```

`output_support` is one `match` over every `Command` variant, with no `_`
arm. That's deliberate: add a command and the compiler refuses to build until
you've said whether it prints JSON. A refusal exits 2, the usage-error code,
since asking a command for output it doesn't have is a usage error. The flag
also gained the short form the manual had been documenting all along, `-o`.

The first version of that `match` returned a `bool`, and `false` covered two
different things: `relish tui`, which takes over the terminal and has nothing
to print as data, and some sixty commands, `inspect`, `logs`, `stop`, `token
create` and the rest, that just hadn't been given a shape. For 0.2.7, the
release that makes `relish` friendly to LLM agents, the maintainer's call was
`-o json` for every command (#1566). So the answer became an enum with two
honest answers, `Structured` and `Interactive`, and only six commands give the
second: `tui`, `dashboard`, `manual`'s reader, `source`, `setup` and `dev
shell`. 0.3.0 added two more, `machines claim`, which waits for a person to
compare claim keys, and `netboot`, which serves installs until it's stopped.
0.3.2 added a ninth, `machines logs`, which listens for a machine's boot logs
until you stop it.

Every other command follows the pattern `status` and `events` already used: a
small struct that derives `Serialize` for the data and implements `Display`
for the table, handed to the one shared `format_output`. A helper,
`print_output`, prints either and ends JSON with one newline, so a command's
last line is usually `print_output(&report, output)`. A command that changes
something reports what it did: `relish stop` prints `{"action":
"stop_requested", "app": "web", ...}`, not `{"ok": true}`. One that narrates
as it goes, `build`, `dev create`, `upgrade start`, sends the narration to
stderr when stdout carries JSON, through a second helper, `progress`, and
prints one report at the end.

Two commands hand over a secret by design. `token create` prints the new
token on stdout and nothing else, so `TOKEN=$(relish token create ...)` works,
and the cluster keeps only its hash. The JSON carries the same token, once, in
a `token` field beside its name, role and expiry. Leaving it out would make
`-o json` useless for the one thing the command is for. Everything else that
touches a secret names where it is (`init`'s `master_key` path) and never the
secret itself. Where the data already
existed, the struct is a *newtype*, a one-field tuple struct like
`struct RouteTable(Vec<RouteInfo>)`. In Rust you can't implement a trait you
didn't define (`Display`) for a type you didn't define (`Vec`): that's the
*orphan rule*, which stops two crates giving the same type two conflicting
implementations. Wrapping the `Vec` in a local type gets round it at no
runtime cost, and `#[serde(transparent)]` makes the wrapper serialise as
whatever it wraps, so the JSON is a plain list.

`relish inspect` needed more thought. Its `Inspection` holds
`desired: Result<Vec<DesiredAppEvidence>, String>`, and serde's default
encoding of a `Result` is `{"Ok": [...]}` or `{"Err": "..."}`, which is
Rust leaking into a wire format. So `Inspection` implements `Serialize` by
hand, building a borrowed view on the fly:

```rust
#[derive(serde::Serialize)]
#[serde(tag = "answer", rename_all = "snake_case")]
enum NodeJson<'a> {
    Answered { node: &'a str, instances: Vec<&'a InstanceStatus> },
    Silent { node: &'a str, reason: &'a str },
    Down { node: &'a str, state: &'a str },
}
```

The `'a` is a *lifetime parameter*: it says every `&str` in a `NodeJson`
borrows from something that lives at least as long as the view does, here the
`Inspection` being serialised. Nothing is copied, and the compiler checks
that the view can't outlive the data it points into. `tag = "answer"` makes
serde write the variant's name as a field, `{"answer": "silent", "node":
"node-2", "reason": "..."}`, which is the shape a reader in any language
expects.

`relish logs -o json` is JSON Lines, one object per log line with `at`,
`node`, `instance`, `stream` and `text`, so an agent can filter on fields
instead of on the `[instance]` labels people see. `text` is an `untrusted`
object, because the app wrote the line ([Chapter
19](19-built-for-agents.md#their-words-not-ours)). The client used to turn the
store's entries into text before anyone could ask for anything else; it now
returns a `LogLines` enum, `Stored` entries with their metadata or `Captured`
plain lines from the agent's own fallback, and rendering happens last. A
captured line's `at`, `node` and `stream` are `null`, because the capture
never recorded them, and making them up would be worse than saying so. A
followed stream (`-f`) refuses `-o json` for the same reason: each line
arrives as text prefixed with `[node instance]` and nothing else.

A `match` that the compiler checks stops a new command forgetting to decide,
but not from deciding "interactive" without anyone noticing. So a test walks
clap's own command tree, every subcommand down to the leaves, invents values
for the arguments each one requires, parses the line, and asks
`output_support`. Every command that answers anything but `Structured` has to
appear in a written list, `NO_JSON`, with a comment saying why. Adding a
command that refuses JSON means editing that list in the same change, where a
reviewer sees it. Each shape has an `insta` snapshot beside it, so changing
what a script parses shows up as a diff in review.

`exec` was the borderline case. It sounds interactive, but it runs a command
once with no stdin and no terminal, so it has a result: the exit code and what
the command printed. It got JSON. `dev test` streams `cargo test` to the
terminal; with `-o json` the stream goes to stderr and stdout gets
`{"passed": true}`. Bare `relish` is `relish tui`, and the TUI fails fast
without a terminal (#1569); `main` now treats a missing subcommand as `tui`
before checking `--output`, so `relish -o json` gets the interactive refusal
rather than the less useful no-terminal one.

Adding `relish events` and one flag broke every parser test on Linux CI with
a stack overflow, while macOS passed. Clap's derive writes one function,
`augment_subcommands`, that builds every subcommand of `Command` and every
argument declared inline in a variant. In a debug build each builder call
keeps its own copy of the `Arg` on the stack, about 8 KiB per argument, so that
one function's frame had reached a megabyte, plus another half for the `fault`
subcommands it calls. Linux gives test threads 2 MiB; macOS gives more. The
fix moves the biggest variants' arguments into their own `#[derive(Args)]`
structs and boxes them, `Run(Box<RunOptions>)`, so each struct gets its own
small function, called one after another rather than all in one frame. The
real binary was never at risk: `main` parses on the process's main thread,
which has 8 MiB, before the runtime starts any other thread. The tests now pass
with a 1.5 MiB stack.

Two smaller choices round out the command. Selection: `--filter
scheduling,firewall` picks those groups, and an entry that names an exact case,
such as `process_job_with_exit_zero_succeeds`, picks just that case; no filter
runs everything. Case names came later, when a qualification test had to run a
group's two job cases without its app case, which needs a `bun` the fixture
doesn't install and spent its whole budget waiting for it (#742). And the human report renders as plain aligned text with word labels
rather than colour:

```
running 4 tests against a 3-node cluster

scheduling
  PASS  schedule_fixed_replicas_across_nodes  (120 ms)
  SKIP  schedule_respects_required_placement_label  (0 ms)  requires multi_node
service-discovery
  FAIL  resolve_returns_vip_and_healthy_backends  (80 ms)  expected 2 backends, saw 1
health-checks
  UNKN  hanging_health_check_marks_instance_unhealthy  (120000 ms)  case exceeded its deadline

4 tests: 1 passed, 1 failed, 1 skipped, 1 unknown  (120.0s)
```

No colour crate, no terminal detection — a report that reads identically in a
terminal and in a CI log is one fewer thing to reason about, and `--output json`
is there for anything that wants to parse rather than read. The renderer is a
pure `&TestReport -> String`, so it snapshot-tests against a fixed report
without a cluster anywhere in sight.

## What the tests actually deploy

An empty runner runs cleanly and proves nothing. Now it needs cases, and a case
needs a workload to deploy. That workload turned out to be the most interesting
decision in the whole chapter, because it forced a question we'd been able to
dodge: *where does `relish test` actually run, and what can it run there?*

The obvious answer was the `testapp` binary we've used in unit tests all along —
a tiny server with modes (`healthy`, `unhealthy-after`, `hang`, `slow`) that let
a case provoke exactly the behaviour it wants to observe. But `relish dev`
creates a cluster running the **runc** container runtime, and runc wants an OCI
image. Handing it `testapp` as a loose binary doesn't work. Packaging `testapp`
as an image is a real project of its own: the dev nodes have no image builder,
their registry is bound to loopback, and `testapp` is dynamically linked, so a
one-binary scratch image won't even start under runc.

The way out was already sitting on every node. `testapp` is a subcommand of
`bun` (`bun testapp --mode healthy --port 8080` runs the identical server), and
`bun` is installed at `/usr/local/bin/bun` on every dev node. So instead of an
image, the harness deploys a **process workload** — a host binary named by
`exec`, with `command` as its arguments — and lets the node run its own `bun`:

```toml
[app.web]
exec = "/usr/local/bin/bun"
command = ["testapp", "--mode", "healthy", "--port", "3825"]
```

(A `command` with no `exec`, `script` or `image` has nothing to run it in, and
since 0.3.0 `relish lint` refuses it.)

That needs the cluster to run the *process* runtime rather than runc, so
`relish dev create` grew a `--runtime` flag (`runc` still the default). This is
the honest engineering trade: a process-runtime cluster isn't bit-for-bit what
production runs, but it exercises the scheduler, health checks, deploys, service
discovery and jobs — all the things the suite is actually testing — without a
container-image supply chain the harness has no business owning. `testapp_spec`
builds that TOML, deriving a per-app port (an FNV hash of the name) so two apps
in one case don't fight over a socket.

Where that hash lands mattered more than we thought. A process app binds its
port on the node's own host, beside everything else there, and for its first
year the range was 40000 to 59999, with a comment saying that was "below the OS
ephemeral range". On macOS it mostly was. On Linux the ephemeral range, the
pool the kernel draws source ports from for outbound connections, runs from
32768 to 60999 by default, so every test app's port was one any outgoing
connection on the node could be holding. An app that lost that race exited as
it started, with nothing in the report to say why
([#3165](https://github.com/reliaburger/reliaburger/issues/3165)). Moving
above 32767 wasn't the answer either: below it sits the node's own
`[network] port_range`, 10000 to 32766, where Bun publishes containers' ports,
and inside that the test harness's leases and fixed ports. So `TESTAPP_PORTS`
is now 2000 to 4999, below all of them and clear of Bun's own ports, and a
unit test, `testapp_ports_avoid_ephemeral_node_and_test_harness_ports`, checks
the range against each of those, reading the node defaults from the config
types so a changed default breaks the test rather than a run. Cases run
concurrently, so a second test pins every case's app name to a port no other
name gets: with a few dozen names and a few thousand ports, a collision is
likelier than it sounds (the birthday problem), and a range of 900 already had
one.

We'd rather the node had picked the port, the way it publishes a container's.
It can't, here: `testapp` takes its port on the command line and the health
check names it, both written into the spec before anything is placed, so
there's no node yet to ask. The process-runtime lane now also keeps each
node's workload output, read from the node's log store before its Bun stops,
because the runtime removes a dead workload's directory, capture files and
all, and that output was the only place the reason was.

### One way to skip

A case that needs the process runtime shouldn't *fail* on a runc cluster — it
should skip, the same way a case needing eBPF skips where eBPF is off. That's the
`requires` list from earlier, and every `testapp` case lists
`Capability::ProcessRuntime`. The runner checks it before the case runs.

The first implementation also let a case skip itself after it started. That
was convenient and ambiguous, so the current helper names the state honestly:

```rust
let Some((node, key, value)) = labelled_node else {
    return unknown("no node advertises a label to target");
};
```

Was the label genuinely absent, was the collector stale, or did the API fail?
A string can't prove which. The runner records
`Unknown(MissingEvidence)`. If a case needs a dynamic prerequisite, the
capability API must report it with fresh evidence before the case starts.

### Status is node-local

One assumption in the cases bit back immediately. `/v1/status` reports the
instances *this node* runs, not the cluster's. Deploy an app with three replicas
across three nodes and ask any one node — it sees one. There's no cluster-wide
instance list endpoint; the reporting tree aggregates to the leader internally
but doesn't expose the raw list.

So a case that reasons about placement fans out itself. `node_clients()` builds a
`BunClient` for every node — each node's API address is its gossip IP with the
entry node's API port, since every `bun` serves its API on the same port — and
`cluster_instances(app)` gathers the app's instances from all of them. The
"three replicas on at least two nodes" case counts how many nodes report a
running replica; the health-check cases, whose single replica could be anywhere,
wait on the cluster-wide view rather than the local one. It's more code than a
single GET, but it matches reality: a distributed system's state is distributed,
and a test that forgets that is testing one node while claiming to test a
cluster.

### The cases are the tests

The ordinary catalogue is now 43 cases across 13 groups: scheduling, service
discovery, deployments, health checks, secrets and config, firewall, workload
identity, ingress, volumes, process workloads, jobs, image registry and cluster
coordination. Each name is a behaviour sentence
(`rolling_deploy_keeps_the_app_running`, `failing_job_retries_then_fails`).
They run against a live cluster, so they can't run in `make ci`; what `make ci`
checks is the scaffolding around them — unique names, group coverage, typed
requirements, valid generated TOML, verdict aggregation and cleanup behaviour.
The cases themselves earn their keep at the acceptance milestone, on a real
cluster. That split — unit-test the harness, acceptance-test the cluster — is
the same honesty this chapter opened with: a green check should mean something
specific, and never more than it can back up.

## The line the workload draws

Part A was scheduling, deploys, health and jobs — all of which a *process*
workload exercises perfectly well. Part B is the rest of the catalogue, and here
the choice we made in Part A shows its edge.

Some part-B groups are about the **control plane**, and the control plane doesn't
care what runtime it's on. Service discovery is a good example: deploy two
replicas, ask `/v1/resolve/{app}`, and check the VIP has two healthy backends;
scale to three and watch the backend list grow; stop the app and watch it leave.
That's the userspace service map answering questions about registrations — no
container required. Cluster-coordination is the same shape: every node reports
alive, the council has a leader, every member answers `/v1/health` directly.
And workload identity is API-level auth: the JWKS endpoint serves a well-formed
signing key, and a token scoped to one namespace is refused when it tries to
read another namespace's logs. Mint a leased token, point a second client at it,
and watch the read bounce with the scope gate's own 403. None of that needs a container either.

But the other part-B groups — firewall, ingress, volumes, mounted secrets,
image-registry deploys — are exactly the ones that *do*. Firewall enforcement
lives in eBPF, which needs a container network namespace. A managed volume is a
bind mount into a container's root; a process workload has no mount namespace to
bind into, so it just writes to the host. Ingress needs the proxy bound and a
real listener behind it. These aren't test-harness problems; they're the honest
consequence of running workloads as host processes. The same decision that let
Part A run cleanly is the one that keeps these particular cases from running on a
process cluster.

So the catalogue gates them the way it gates everything else — on capabilities —
and they'll skip where the capability is absent, ready to run the day a
container-workload path exists. It would have been easy to write them anyway and
let them quietly pass against a process runtime that isn't actually enforcing
anything. That's the failure mode this whole chapter is about: a green that
didn't test what it claims. Better a labelled skip and a note in the plan than a
check that lies.

## The flags that were already wired

Before we can build a chaos *suite*, the `relish fault` command it drives has to
actually be honest, and it wasn't quite. This is a different flavour of the same
problem: not a test that lies, but a CLI that quietly does less than it says.

The clearest case: `FaultRequest` — the struct sent to the agent — has carried
`target_instance`, `target_node`, `reason` and `override_safety` fields for a
long time, and the agent honours them. But every one of the fifteen CLI handlers
built the request with those fields hardcoded to `None`/`false`. The plumbing ran
from the agent all the way up to one layer below the command line, and stopped.
So `relish fault kill redis --instance redis-1` didn't exist; you could kill the
service but not one instance of it, even though the agent knew how.

Wiring them through is the kind of change that's easy to do badly — four extra
parameters on fifteen functions, sixty chances to fat-finger a `None`. So instead
of threading four arguments everywhere, the flags became one struct that clap
*flattens* into each subcommand:

```rust
#[derive(clap::Args, Clone, Default)]
pub struct FaultTargeting {
    #[arg(long)] pub instance: Option<String>,
    #[arg(long)] pub node: Option<String>,
    #[arg(long)] pub reason: Option<String>,
    #[arg(long)] pub override_safety: bool,
}
```

`#[command(flatten)]` splices those four flags into every fault subcommand as if
they'd been declared inline, and one `make_request` helper reads them into the
request. Add a flag once, get it on all fifteen commands, and the handlers shrink
to almost nothing.

A few smaller honesty fixes rode along. `relish fault dns redis banana` used to
inject NXDOMAIN regardless of what you typed after the service name — the
positional was read into a variable named `_fault_type` and thrown away. Now an
unknown type is rejected before anything is sent. `relish fault clear` learned to
take a service name as well as a numeric id (a bare number is an id, anything
else is a service), which finally gave the registry's `clear_by_service` — dead
code waiting for a caller — its first one, via a new `?service=` query on the
clear endpoint. `fault run` became an alias for `fault scenario`, because the
docs called it `run` and the binary shipped `scenario`. And `fault resume` got a
CLI path at last: the `Resume` fault type existed and the agent implemented it,
but nothing on the command line could construct it, so a paused service could
only be un-paused by clearing the fault, not by resuming it.

Last, a rounding bug that made a diagnostic lie. The bandwidth parser correctly
reads `1mbps` as one megabit per second — 125,000 bytes/s. But the `Display` that
echoes a fault back divided bytes/s by 1024², so it printed `bandwidth 0mbps` for
exactly the throttle you'd just set. The number was right on the wire and wrong
on the screen, which is the worst place for it, because the screen is how you
check your work. Inverting the parser's own arithmetic — `bytes_per_sec * 8 /
1_000_000` — makes the echo match the input. None of these are big changes. They
just move the tool a little closer to meaning what it says, which is the whole
job before we start breaking things on purpose.

## The last fault that lied

The service partition arm was the last obvious silent success. Ask Bun to block
`web` from `payments` on a node without eBPF and it added a registry row,
returned `200 OK`, and changed no connection. The excuse was a test: the
three-node quorum test used that same `Partition` value as shorthand for a Raft
transport partition. Tightening the service path would break the test.

That's not a reason to keep the lie. It's evidence that we'd put two different
operations in one enum variant.

A control-plane partition blocks gossip and Raft addresses between nodes. It
can remove a council voter, so the quorum rail must count it. A service
partition blocks `connect()` from a workload cgroup to a service VIP. It can't
remove a Raft voter and should never consume the quorum budget. The fix starts
by naming them separately:

```rust
pub enum FaultType {
    Partition { source_app: Option<String> },
    CouncilPartition { peers: Vec<String> },
    // ...
}
```

Where did the source cgroup id go? An earlier version carried a
`source_cgroup_id` on the wire and refused any non-zero value. Nothing had
shipped, so we deleted the field instead: a client can't name a cgroup at all.
That's a question of trust. The kernel compares the key against
`bpf_get_current_cgroup_id()`, and only Bun can reliably tie that number to the
instances it supervises. Trusting an arbitrary integer from a caller would let
the caller fault some other cgroup or create a convincing no-op with a made-up
one.

For a named source app, Bun finds every running local instance, asks the runtime
for its PID, resolves `/proc/<pid>/cgroup` to the cgroup-v2 inode id, and writes
one key per instance. The important bit isn't the loop. It's the ownership
record:

```rust
pub enum FaultReversal {
    BpfConnectKeys(Vec<(u32, u16, u64)>),
    // ...
}
```

That `Vec` (Rust's growable array) is the exact set this fault installed:
network-order VIP, network-order port and source cgroup id. If the third map
write fails, Bun deletes the first two before it reports the injection failure.
If activation succeeds, clear and expiry delete those same keys rather than
trying to reconstruct them from whatever the service map looks like later. The
service may have been redeployed or removed by then. Cleanup must own facts,
not guesses.

The Linux acceptance test loads the real cgroup connect program, publishes a
VIP backed by a local listener, and resolves the test process's own cgroup id.
The control connection succeeds. After inserting the source-scoped partition
key, the kernel returns `EPERM` and the backend sees no connection. Delete the
key and the connection succeeds again. The three-node quorum test now drives
the actual `CouncilPartition` transport operation, so neither mechanism
borrows credibility from the other.

That pass uncovered two more lies hiding behind the phrase "requires eBPF".
Delay wrote an action that the connect program explicitly ignores: a cgroup
socket-address hook can't sleep. Bandwidth wrote a map no loaded program
defines or reads, and discarded the resulting `MapNotFound`. Both commands now
return an error even on an eBPF-capable node. They need a TC packet hook,
lifecycle ownership and effect tests before they can claim success. Parsing a
future contract is fine. Pretending it ran isn't.

Memory pressure follows the same rule from the other direction. An OOM kill
can't be reversed, so there's no `oom` form at all. A Kill fault is the honest
way to test restart after abrupt termination.

## Every fault must expire

There's one rail that matters more than the rest: a fault has to end. A chaos
experiment that outlives the person who started it isn't chaos engineering, it's
just a broken cluster. The code already had a backstop — `FaultRule::new` clamps
any duration to a hard 24-hour ceiling — but 24 hours is a safety net, not a
policy. The real limit an operator wants is "faults auto-expire in ten minutes
unless I say otherwise, and nobody gets to inject a day-long one by accident."

That's two numbers, and they belong in config:

```toml
[smoker]
default_duration_secs = 600   # applied when a fault names no duration
max_duration_secs = 3600      # a fault asking for longer is rejected
```

Two numbers can disagree, though. Set `max_duration_secs = 300` and leave the
default alone, and every fault without `--duration` is refused, because the
600 s default is over the limit. Set the maximum to two days, and the 24-hour
backstop quietly cuts every fault to one day anyway. So Bun checks
`0 < default <= max <= 86400` at startup and refuses the node config with the
field named, instead of leaving you to find out at the first injection.

The decision worth dwelling on is *where* to enforce them. The CLI already
defaulted a missing `--duration` to ten minutes, so it would have been easy to
call it done there. But the CLI is one client among possible many — a script
that POSTs straight to `/v1/fault` skips it entirely. A limit that only the
friendly front door respects isn't a limit. So the enforcement lives in the
agent, in the inject handler, where every fault converges regardless of how it
arrived:

```rust
match effective_duration(request.duration, request.fault_type.is_instantaneous(), &self.smoker_config) {
    Ok(effective) => request.duration = effective,
    Err(reason)   => { respond(FaultRejected { reason }); return; }
}
```

`effective_duration` is a pure function — requested duration in, effective
duration or a rejection out — so it unit-tests without an agent at all. Three
rules: an instantaneous fault (a kill, a resume) has no duration to bound and
passes through; a zero duration means "unspecified" and becomes the configured
default; anything over the maximum is rejected with *both* numbers in the
message, because "too long" without saying "the limit is 3600s" just makes the
operator go read the config. And underneath it, the 24-hour clamp still stands
as the backstop for an absurd config — a maximum of 48 hours is still an
experiment that ends within a day. Layered limits: a policy you set, and a floor
you can't remove.

## The other half of the catalogue

Part B's control-plane groups ran on a process cluster because they don't touch
a container. The rest — firewall, ingress, volumes, mounted config — do, and we
left them deferred with a note. Now we come back for them, and the question is
the same one that shaped Part A: what workload, and where does it come from?

The Part A answer (run `testapp` as a host process via the node's `bun`) is no
help here, because the whole point of these cases is the container: a volume is a
mount into a container's root, `allow_from` is enforced by eBPF in a container's
network namespace, ingress routes to a container listening behind the proxy. A
process has none of that. So these cases need a *real* image on a runc cluster.

Building one turned out to be a rabbit hole — the dev nodes have no image
builder, their registry is loopback-only, and our own binaries are dynamically
linked, so a hand-rolled image is a project in itself. The way out was to stop
building anything. `busybox` is a two-megabyte public image that every container
runtime can pull, and it carries `sh`, `httpd` and `wget` — exactly the three
tools these cases need. A volume case runs `busybox sleep infinity` and `exec`s a
shell into it to write and read a file. A firewall case runs `busybox httpd` as
the target and `wget`s it from another container. An ingress case puts `httpd`
behind the proxy and sends it an HTTP request with the right `Host` header.

There's a catch with running `sleep` or `httpd` as a container's first
process. PID 1 is special: the kernel drops any signal it has no handler for,
and neither command installs one for SIGTERM. So every stop sat out bun's full
ten-second grace before the SIGKILL. Bun stops workloads on its single command
loop, so a node retiring several test apps couldn't even answer `/v1/status`,
and the V02 soak's catalogue pulse reported six passing cases with cleanup
"not confirmed within 30 s". The fixtures now run under a shell that traps the
signal:

```sh
trap 'kill $! 2>/dev/null; exit 0' TERM; /bin/busybox sleep infinity & wait
```

The command runs in the background because a trapped signal interrupts `wait`
but not a foreground child. `$!` is the background job's PID, so the trap takes
it down too.

A tag isn't an identity, though. `busybox:latest` can point at different bytes
between two runs, which makes a failure impossible to reproduce and lets the
runtime architectures drift apart. The catalogue uses BusyBox 1.37.0's OCI
index digest instead. An OCI index maps one immutable name to platform-specific
manifests, so runc selects `linux/amd64` and Apple Container selects
`linux/arm64` without changing the test configuration. The runtime gates do
more than pull it: they create, start and execute the workload, and any failure
fails the test. No image to build, no registry to push to, and no moving tag.
The capability gate stays explicit:

```rust
Capability::ContainerRuntime => self.container_runtime != "process",
```

That gate is the mirror of `ProcessRuntime` from Part A, and together they draw
the honest line: the `testapp` cases run on a process cluster and skip on runc;
the pinned BusyBox cases run on runc or Apple Container and skip on a process
cluster. Full coverage means separate acceptance runs for ProcessGrill, runc
and Apple Container. That's exactly right. The runtimes really are different
environments, and a test suite that pretended otherwise would hide the seam,
not test it.

Some cases still skip even on runc, and they say so honestly. Firewall
enforcement needs eBPF, off by default on a dev cluster, so those cases require
`Capability::Ebpf` and skip without it. Two of the three secrets cases need to
*encrypt* a value with the cluster's age public key — and there's no API that
hands it out, so they `skip` from inside their bodies with that exact reason
rather than pretend. The config-file case, which only needs to mount a file and
read it back, runs. One group is still missing entirely: image-registry, whose
cases push a synthetic OCI image to the node's loopback registry, needs the
harness to speak the raw `/v2` protocol from *on* a node — a genuinely different
piece of plumbing, left for its own day. Twelve of thirteen groups, and the
thirteenth's absence is written down rather than papered over.

The firewall cases waited a long time for a cluster that could run them, and
when one did, they failed. In November 2026 the Wyse 3040 lab gave the
catalogue three real machines with eBPF on (#286), and all three firewall cases
came back red: an unlisted app reached the target, and a listed one couldn't.
That reads like a firewall that doesn't work. It wasn't. Since 0.2.0, namespaces
are the isolation boundary, and `allow_from` only opens paths *into* a
namespace from another one; it never restricts callers in the target's own
namespace. The connect hook says so in its first line: a source in the
target's namespace is let through before `firewall_map` is even consulted. The
cases still put every app in the case's single namespace, as they had before
0.2.0, so they were testing a rule the product no longer has. Nothing had run
them against eBPF since, so nothing had noticed (#2206).

The fix is a second namespace. A case's resources live under a server-owned
lease, and a lease covers exactly one namespace, so a case that needs callers
somewhere else needs a second lease. That lease has to belong to the runner,
not the case, for the same reason the first one does: the runner is what
proves cleanup after a pass, a failure, a timeout or a panic. So `TestCase`
gained a `peer_namespace: bool`, and for a case that sets it the runner leases
`<namespace>-peer` alongside the case's own, releases both at teardown, and
reports `Unknown`, after releasing the first, if the second is refused. The
case asks its context for the peer:

```rust
pub fn peer(&self) -> Option<TestContext> {
    let peer = self.peer.as_ref()?;
    Some(TestContext {
        namespace: peer.namespace.clone(),
        lease_id: peer.lease_id.clone(),
        peer: None,
        ..self.clone()
    })
}
```

`..self.clone()` is Chapter 1's struct update syntax: every field not named
comes from a clone of this context, so the peer shares the connection, the
deadline and the fault guard, and only its namespace and lease differ. The
`?` after `as_ref()` works on `Option` as it does on `Result`: no peer, and the
function returns `None` at once.

We didn't add a variant to `LeaseScope`, though it looked like the natural
home. `LeaseScope` is the server's type: it crosses the wire and sits in the
council's state, so a new variant would have been a protocol change for the
sake of a test. The flag lives on `TestCase`, which only the client sees.

The rewritten cases name their callers as `namespace/app`, wait for the target
to have a healthy backend rather than just a running instance (on the Atom x5
the service map lagged the instance), and put the probe's source, address and
`wget` output in any failure. A fourth case pins the rule the old ones got
wrong: an unlisted app in the target's own namespace still connects.

On the Wyses three of the four passed at once. The fourth, which adds a
caller to `allow_from` and redeploys, still saw the connection refused. Probing
by hand found the change did arrive, up to about 40 seconds after the apply.
The new rule comes with the target's new instance, and until the rollout
replaces the old one, the old instance and its old rule keep the VIP healthy.
Waiting for a healthy backend therefore proves nothing here. So the case now
probes every two seconds until the caller gets through or the deadline ends,
and a failure still shows the last probe.

The same probing found something worse. The scheduler had put every app on
one node, so the callers always shared the target's node. With callers forced
onto the other two, a listed caller was refused for good: the grant existed
only on the target's node (#2216). These cases can't see that while the
scheduler packs them together, which is why #2216 adds one that places its
callers elsewhere.

### Whose node decides

We first read that 40 seconds as propagation: a slow catalogue carrying the
new rule to the other nodes. We wrote it up that way (#2216) and went to
measure the other direction, a caller *removed* from the list, on a
three-node Lima cluster with one copy of each caller on every node.

The first probe made the question moot. The listed caller on the target's own
node connected. The same caller on the other two nodes got `Operation not
permitted` and kept getting it, minutes later, whatever we applied. `bpftool
map dump name firewall_map` on one of those nodes printed `[]`: no grant at
all. The Wyse lab confirmed it within the hour. With callers forced apart by a
CPU request, the one beside the target got through every round and the ones on
the other two Wyses never did.

Here's why. The connect hook runs in the *caller's* kernel: it decides before
the packet leaves, which is the point of doing it in `connect()`. So the
caller's node has to know the target's `allow_from`. Each node builds its
`firewall_map` from its merged service view: its own services, plus everyone
else's from the leader's service catalogue. But `allow_from` reached that view
only through `register_service_app`, which runs on the node that deploys the
target. The catalogue had a VIP, a port and backends per service, and nothing
else, so the merge filled in `firewall_allow_from: None` for every remote
service, and `None` means "same namespace only". A listed caller was admitted
on the target's node and refused everywhere else. The 40 seconds on the Wyses
was the rollout, the redeployed target registering its new list on the one
node that read it, with the caller that happened to share it.

Why did nothing catch it? Every firewall case let the scheduler place its
apps, and the scheduler packs apps with no CPU request onto one node. The
cases were single-node tests running on a three-node cluster.

The fix puts the list where every node already looks. `CatalogService` gains
a field:

```rust
#[serde(default)]
pub allow_from: Option<Vec<String>>,
```

`#[serde(default)]` lets a catalogue written before the field existed
deserialise, with `None`. That isn't a compatibility promise (0.3.2 already
moved the wire protocol to 61), just the cheapest way to keep old test
fixtures loading. The leader's `build_endpoint_catalog` fills the field from
each service's committed spec, after it has allocated the VIPs:

```rust
for (qualified, service) in &mut catalog.services {
    service.allow_from = ServiceId::parse(qualified)
        .and_then(|id| {
            desired
                .apps
                .get(&crate::meat::types::AppId::new(&id.name, &id.namespace))
        })
        .and_then(|spec| spec.firewall.as_ref())
        .filter(|firewall| !firewall.allow_from.is_empty())
        .map(|firewall| firewall.allow_from.clone());
}
```

That's one chain of `Option` steps. `and_then` runs the next step only if the
last one found something, `filter` turns a `Some` into `None` when the
predicate says no (an empty list asks for nothing, so it becomes `None`), and
`map` transforms whatever is left. A Go programmer would write four `if`
statements with early `continue`s; here a missing app, a spec with no
`[firewall]` table and an empty list all land on `None` without a branch in
sight. `&mut catalog.services` iterates the map by mutable reference, so we
change each entry in place, and the borrow checker makes sure nothing else
reads the map while we do.

The merge on each node then copies the field into the service view instead of
writing `None`. Since the field is part of `CatalogService`'s `PartialEq`, a
changed list makes the freshly built catalogue differ from the committed one,
so the leader publishes a new generation without any extra trigger. Each node
fetches it with its next placement poll, every two seconds, and reconciles its
`firewall_map`.

So a changed list now reaches the caller's node from the *spec*, not from the
rollout. The node running the target was still the exception: its own entry
for the service won over the catalogue's, so it switched only when the new
instance registered. That's the rollout time again, and the next section
deals with it.

We measured both directions on the same three-node Lima cluster before and
after, probing from a copy of the caller on every node about once a second,
three runs each, timed from `relish apply`:

| Change | Node | 0.3.1 | With the fix |
|--------|------|-------|--------------|
| Add a caller | the target's | 6–8 s | 6–9 s |
| Add a caller | the other two | never | 1–3 s |
| Remove a caller | the target's | 2–5 s | 2–3 s |
| Remove a caller | the other two | refused anyway | 1–4 s |

On the Wyses, where only the target's node ever enforced the change, an add
took 10 to 42 s and a removal 7 to 41 s: a rollout on an Atom x5 is that much
slower. The probes turned up something else, too. While a one-replica target
rolls, even a caller that was listed all along gets `Operation not permitted`
for a few seconds, because the connect hook refuses a VIP with no backend in
exactly the way it refuses a forbidden caller. Read a firewall probe with that
in mind.

The fifth firewall case, `allow_from_reaches_callers_on_other_nodes`, closes
the hole that let this through. It runs both callers with one replica per
node, finds a node that runs both and not the target, and probes from there
through that node's own API, since `exec` runs in an instance on the node it's
asked. If no such node exists it fails and says where everything landed,
rather than quietly testing one node again. A single-node cluster gets
`unknown`: there's nowhere else to put a caller.

Two details came from running it. The callers serve HTTP, though nothing
calls them, because a node whose containers publish no port has no masquerade
rule yet, and its containers can't reach another node at all (#2219, its own
fix). And the listed caller probes until it gets through, the same loop as
the case above: the target is healthy on the node we asked, but the caller's
node learns its backend from the next catalogue, and until then the hook
refuses a VIP with no backend.

### Two copies of one list

On the target's own node the merge kept the local entry whole and took only
backends from the catalogue (#2223). The obvious fix is to let the
catalogue's `allow_from` win there too: the leader builds it from the
committed spec, so surely it's at least as new as the spec the node deployed.

It isn't always. The catalogue and the placements reach a node by different
roads. The leader publishes a catalogue only when the withdrawal ledger has
room for it: while consumers still owe confirmations for old publications,
`plan_publication` answers `CapacityReached` and the leader skips the write,
tick after tick. The placements keep flowing. So a node can deploy a spec
that *removes* a caller while its catalogue still carries the old list. Let
the catalogue win and the caller the spec just removed gets back in on the
target's own node, for as long as the ledger stays full. Before the fix that
node at least enforced the new list once the rollout finished.

Neither copy carries anything that says which is newer, so the merge doesn't
guess. While they differ it admits only the callers both lists admit:

```rust
fn stricter_allow_from(
    namespace: &str,
    name: &str,
    local: Option<&[String]>,
    catalogue: Option<&[String]>,
) -> Option<Vec<String>> {
    let callers = |list: &[String]| -> BTreeSet<(String, String)> {
        list.iter()
            .map(|caller| {
                let (ns, app) = caller.split_once('/').unwrap_or((namespace, caller));
                (ns.to_string(), app.to_string())
            })
            .collect()
    };
    let admitted: BTreeSet<_> = match (local, catalogue) {
        (None, None) => return None,
        (Some(local), Some(catalogue)) => {
            let (ours, theirs) = (callers(local), callers(catalogue));
            if ours == theirs {
                return Some(local.to_vec());
            }
            ours.intersection(&theirs).cloned().collect()
        }
        // `None` admits the target's own namespace, so the stricter list
        // keeps only the named callers from there.
        (Some(list), None) | (None, Some(list)) => callers(list)
            .into_iter()
            .filter(|(ns, app)| ns == namespace && app != name)
            .collect(),
    };
    Some(
        admitted
            .into_iter()
            .map(|(ns, app)| format!("{ns}/{app}"))
            .collect(),
    )
}
```

The `match` on a tuple of two `Option`s is Rust's way of writing a truth
table: the compiler checks that the four cases are all covered, and the last
arm uses `|` to bind `list` from whichever side holds it. `as_deref()` at the
call site turns an `Option<Vec<String>>` into an `Option<&[String]>`, a
borrowed view of the same list, so nothing is copied unless the lists differ.
Two lists that name the same callers, one as `worker` and the other as
`backend/worker`, compare equal as sets of `(namespace, app)` pairs, and the
local spelling stays.

An empty `Some(vec![])` comes out of two disjoint lists, and it means "nobody",
not the namespace default. The kernel never sees the difference for callers in
the target's own namespace, which the connect hook admits before it looks at
`firewall_map`; for everyone else, nobody is the right answer while the two
copies disagree.

What this buys is asymmetric, on purpose. A caller removed from the list is
refused on the target's node as soon as the catalogue arrives, like everywhere
else: a removal is in the stricter list from the moment either copy has it. A
caller *added* to the list waits on that node until its own spec agrees,
which is still the rollout. That's the direction where being late is merely
annoying, and the other direction is the one an operator is counting on when
they narrow a list after an incident.

## The thirteenth group

That last group — image-registry — is the one we said needed its own day. The
day came. Its cases push an image to the cluster's Pickle registry and check it
comes back, and the reason it was awkward is worth stating plainly: the harness
has no image to push and no push method to call. `BunClient` can *list* images
but not upload one. Originally the dev registry was reachable only from its
node; declared endpoints and managed forwards now remove that assumption. The
harness still has to become, briefly, a registry client.

Building the image is the interesting half. An OCI image is not a magic format;
it's three blobs and a bit of JSON. A **config** blob describing the platform, a
**layer** — a gzipped tar of a filesystem, here a single marker file — and a
**manifest** that names the other two by their SHA-256 digests and sizes. The
digest *is* the identity: content-addressed, so the same bytes always produce
the same `sha256:...` name, which is exactly what lets a round-trip test assert
"what I pulled is what I pushed" by comparing one string. Constructing all this
is pure code with no cluster in sight, so it unit-tests directly — the digests
are well-formed, the manifest references the blobs, the same salt gives the same
digest and a different salt a different one.

Pushing it is the raw `/v2` dance the OCI distribution spec defines and buildah
speaks: POST to open an upload and read back a `Location`, PATCH the bytes to
that location, PUT with `?digest=` to seal it — once per blob — then PUT the
manifest under a tag. Reliaburger's own registry answers this protocol (that's
how `buildah push` works against it), so the harness just plays the client side
over `reqwest`. The first version ran two of the three cases: push-and-pull-back
by digest, and "does it show up in `relish images`". The synthetic image contains
one marker file and no executable, so it couldn't prove deployment. The third
case now copies the digest-pinned BusyBox image, verified blob by blob, into
Pickle under the lease's namespace, deploys it by digest and checks that its
HTTP server answers from inside the container. A successful upload alone can't
pass it.

That completes the catalogue: thirteen groups, thirty-nine cases (forty-one since #2206 and #2216, below, forty-two since #634 added `a_failing_check_withdraws_without_a_restart`, and forty-three with its `an_exec_check_decides_readiness`, the exec check the process-runtime lane runs). Not all of
them run everywhere — the process-runtime cases skip on runc and the container
cases skip on a process cluster; firewall wants eBPF, ingress wants the proxy,
the registry cases need a declared reachable endpoint. But every skip names its reason, every
group that can be exercised is, and the shape of what the cluster promises is now
written down as tests that either hold it to that promise or say, out loud, why
they couldn't. Which was the whole point of the chapter.

## Ask each node what it can prove

A test runner shouldn't infer the data plane from a config file.
`ebpf.enabled = true` says what the operator wanted. It doesn't prove that the
hooks attached, that the workload entered its cgroup before it started, or that
the observation is still current.

Bun now exposes an authenticated `/v1/capabilities` snapshot which combines
startup facts with live readiness and placement evidence. Each capability has
one of three states: `Available`, `Unavailable` or `Unknown`. The snapshot
expires after 15 seconds.

Why three? Imagine that Bun opened its metrics store but doesn't publish the
latest sample time. Calling metrics unavailable throws away a useful fact.
Calling them fresh turns hope into evidence. `Unknown` says exactly what we
know: the store exists, but we can't prove freshness yet. The future `wtf`
check needs that timestamp before it earns a green result.

This changes how the runner gates a case. A known absent capability can become
a typed skip when the selected profile allows it. Unknown or expired evidence
becomes `Unknown`, which fails acceptance. Silence isn't evidence of absence.

The snapshot also fingerprints the build target and profile, runtime and
version, rootless mode, kernel, architecture and cluster identity. It publishes
the server's operation policy separately from the caller's role. These facts
let us decide whether two reports describe comparable systems before we
compare their outcomes.

Cluster collection has another tempting trap: only returning nodes which
answered. `/v1/capabilities/cluster` instead creates one future per expected
peer and awaits them concurrently with `join_all`. A future represents work
which may not have completed yet; `join_all` polls all of them rather than
waiting for one slow peer before contacting the next. Every request shares one
absolute five-second deadline.

Peer calls present the internal service token through the same cluster HTTP
client as the control plane, including mTLS where configured. There is no
anonymous retry. Responses have a 1 MiB limit and must carry the expected
schema, node id and an unexpired observation. Any failure creates an explicit
`Unknown` entry for that node. Missing evidence stays visible. That's the
point.

## Make the server own the mess

Suppose the test runner creates an app, loses its network connection and gets killed by CI.
Who deletes the app? If the answer is "the runner's `finally` block", nobody does. The code
which should clean up is already dead.

Bun now gives Phase 15 apps a server-owned lease. A Deployer asks for a
lifetime and receives a random identifier plus an `rbtest-*` namespace. The
lease records both the readable token name and a fingerprint of the exact
credential, because two credentials may share a name. The server policy must
permit isolated workloads, and the requested lifetime can't exceed the
operator's configured maximum or the hard one-day ceiling. Bun also stops one
caller filling the control plane with polite-looking garbage: at most 64 leases
may exist, and each owns at most 128 resources.

A leased apply sends the identifier in an HTTP header. In standalone mode Bun writes the app
identity to `test-leases.json`, calls `sync_all`, and only then starts deployment. In cluster
mode one Raft entry inserts both the desired app and its lease resource. There's no gap where
the app exists but ownership doesn't. An ordinary apply can't use the reserved prefix, even
when no matching lease exists, so two concurrent requests can't sneak through opposite sides
of an ownership check.

The resource collection is a `BTreeSet<LeasedResource>`. We met `BTreeSet` earlier for the
safety allow-list. Here its second useful property matters: inserting the same app twice is
idempotent. The enum owns apps and the matching namespace quota declaration:

```rust
pub enum LeasedResource {
    App { app_id: AppId },
    Job { job_id: AppId },
    Namespace { name: String },
    ApiToken { name: String, fingerprint: [u8; 32] },
}
```

A derived ordering follows declaration order, so apps and jobs sort before
namespaces and cleanup removes every workload before its quota record.
`[u8; 32]` is a fixed-size array of 32 bytes, stored inline: a SHA-256
fingerprint of the exact token, because a name alone could point at a
replacement credential. Each kind of resource needs its own cleanup
operation. Pretending a namespace owned them all would produce green reports
and leaked state, which is quite an achievement for a test system.

Expiry moves a lease to `Cleaning`. Standalone cleanup waits for the agent to confirm the app
stopped. Cluster cleanup removes each owned app from replicated desired state and lets the
ordinary reconciler converge the runtimes. The record disappears only after those control
plane operations succeed. Every cleanup step has a ten-second limit; a failure leaves the
resource list and attempt count on disk or in Raft. A reaper checks once per second, so a Bun
restart or Raft leadership change resumes the same cleanup instead of inventing a fresh one.

That reaper has a side effect: two cleanups of one lease can run at once. A
client's `DELETE` cleans its lease while the reaper, seeing `Cleaning`, picks
up the same lease. For a leased job each built its writes from its own
snapshot of the task arrays, so both sent "stop and forget this job's
definition", and the second found nothing to forget. The job was retired,
but the `DELETE` answered 500 ([#3117](https://github.com/reliaburger/reliaburger/issues/3117)).
A prune that drops a one-off definition between the snapshot and the stop
did the same. Making the state machine accept a stop for a definition it
doesn't know would hide real mistakes from every other caller, so the fix
lives in the cleanup: after a failed write, read the state again and fail
only if that write is still needed.

```rust
async fn retire_job<E, Read, ReadFuture, Write, WriteFuture>(
    job_id: &AppId,
    read: Read,
    write: Write,
) -> Result<(), E>
where
    Read: Fn() -> ReadFuture,
    ReadFuture: Future<Output = Shared<TaskArrays>>,
    Write: Fn(TaskArrayWrite) -> WriteFuture,
    WriteFuture: Future<Output = Result<(), E>>,
{
    let now = epoch_now_secs();
    let arrays = read().await;
    for step in job_retirement_writes(&arrays, job_id, now) {
        if let Err(error) = write(step.clone()).await {
            let fresh = read().await;
            if job_retirement_writes(&fresh, job_id, now).contains(&step) {
                return Err(error);
            }
        }
    }
    Ok(())
}
```

Where Go would take a `func() T`, this takes "a function that returns
something to await", spelled the long way as two type parameters: `Read` is
any closure callable with no arguments (`Fn()`), and `ReadFuture` is whatever
that closure returns, as long as awaiting it gives the task arrays. (Rust
1.85 added a shorter `AsyncFn()` bound; the long form works the same and
names each piece.) The compiler makes one copy of `retire_job` for each caller:
the cluster passes closures that read Raft's desired state and propose a
Raft entry, the standalone node passes closures over its local store, and
the unit tests pass closures that yield first, so two retirements interleave
exactly as the `DELETE` and the reaper did.

Followers forward create, renew, release and leased apply requests to the
leader. They preserve the user's credential, and the leader authenticates it
again. Using the cluster service token here would be convenient, but it would
also turn any compromised follower into the owner of every test lease.
Convenience doesn't get a vote on authority.

A forwarded create has one more wrinkle. The leader answers once a quorum
has committed the lease, and that quorum doesn't have to include the follower
that forwarded it. The caller's very next request is an apply under the new
lease, usually sent to the same follower, which checks the lease against its
own replica before forwarding. A multi-node CI run caught it answering "lease
not found" for a lease it had handed out a millisecond earlier. So the
follower now holds the `201 Created` until its own replica has applied the
lease, for up to five seconds: read-your-writes for anyone who stays on the
same node.

The runner now creates one lease after capability gating and before it runs a
case. It asks for the case budget plus the fixed cleanup budget; if the server's
maximum can't cover both, the case becomes `Unknown` without touching the
cluster. Every app or namespace-quota apply carries the lease id. Pass,
failure, panic and timeout all reach the same release path, and killing Relish
merely leaves the server reaper to do the same job. `--namespace` is a readable
base now, with a per-case suffix, because sharing one namespace between
concurrent cases was never isolation. After release, Relish polls every node
using the original authenticated and CA-pinned client. A missing Raft record
isn't proof that a runtime has stopped.

Container cases now use BusyBox 1.37.0 by immutable OCI index digest. The
provisioned runc gate resolves and executes the `linux/amd64` manifest; the
Apple Container gate does the same with `linux/arm64`. The Apple proof caught a
nice final trap: its `container exec` command doesn't accept Docker's `--`
separator, so our old adapter asked the runtime to execute a programme
literally named `--`. A test which merely logged that error had been green.
The new test fails on create, start, state or exec, and the adapter now emits
the command shape Apple's CLI actually accepts.

### Every owner, not just the latest one

The lease above answered "who deletes the app?". It took a surprising amount of work to answer "and how do we know it's gone?"

Move a test app from worker A to worker B while A is disconnected. Deleting the app from Raft removes the *desired* state; it tells us nothing about the process still running on A. If we also dropped the lease at that point, we'd have lost our only reminder to go back and check. So the lease remembers every node that has ever been assigned its apps, and every node that accepted an upload into one of its registry repositories:

```rust
pub struct TestLease {
    // ...
    /// Resources atomically associated with this lease.
    pub resources: BTreeSet<LeasedResource>,
    /// All possible runtime owners, removed only by confirmed retirement.
    pub placements: BTreeSet<LeasedPlacement>,
    /// Repositories and every node that may hold uploads or metadata for them.
    pub repositories: BTreeMap<String, BTreeSet<u64>>,
    /// Confirmed workload retirement, required before repository deletion.
    pub workloads_retired: bool,
}
```

`LeasedPlacement` is a small struct of an `AppId` and a `NodeId` that derives `Ord`, so a `BTreeSet` can hold each pair once, in a deterministic order. The scheduler adds a pair in the same Raft entry that publishes the placement, and rescheduling adds a new owner rather than replacing the old one. `BTreeMap<String, BTreeSet<u64>>` nests one collection in another: each repository name maps to the set of node numbers that might hold its bytes.

Cleanup then waits for each of those owners to say, in so many words, that it's done. A worker acknowledges retirement only after it has observed the runtime exit, removed the instance's identity directory and adoption record, unmounted and deleted any test volume, and saved its own checkpoint. The acknowledgement carries the lease's ID, so a late reply can't release a replacement lease's resources. Registry uploads wait behind the `workloads_retired` flag: there's no point deleting an image that a still-running container might need. The HTTP API tells the caller where it stands. `202 Accepted` means cleanup is under way; `204 No Content` means every recorded owner has confirmed. Relish polls on 202, retries a 503 from a follower that has briefly lost its leader, and puts one deadline around the whole lot, so a retry never quietly earns a fresh one.

How long should that deadline be? We first picked 30 seconds, and the V02 soak showed why a round number was the wrong answer. A chaos case killed a worker, watched its replicas move, healed the node and passed. Then the release sat at 202 for the full 30 seconds and the report said cleanup was `unknown`. Nothing was stuck. The owner, the leader, was still rolling out the frontend replicas it had inherited from the dead node, and a node's reconcile tick finishes its deploys before it starts retirements. The test instances vanished within 55 seconds of the release. Meanwhile the product's own deadline for a *single* retirement was already 60 seconds: ten for queueing behind other agent commands, plus `stop_completion_bound`, the longest a stop may take when a workload ignores SIGTERM. The runner was giving up on the server sooner than the server gives up on itself.

So the number is no longer ours to pick. `lease_retirement_bound` in `src/cluster/orchestrate.rs` adds up what an owner does after a release (wait for its next placement poll, retire, acknowledge to the leader) from the same constants the reconciler uses. Relish's `lease_release_budget` is that bound with the default runtime configuration, and the case runner's teardown is that budget plus 30 seconds for reversing faults and checking the runtime independently. `pub fn` rather than `const` here isn't a style choice: `RuntimeSection::default()` builds a struct at run time, and Rust only lets a `const` call functions marked `const fn`, which `Default::default` isn't. If someone later lengthens the stop grace, the runner's patience grows with it instead of silently turning green runs into `unknown` ones.

That bound still had a hole: it assumed nothing else held the owner's reconcile cycle, and a deploy did. So the reconciler now retires before it deploys, and keeps retiring while it waits on one (Chapter 7, "Retire first, deploy second"). The report changed too. It used to say "within 30 s" whatever the budget was; it now prints the budget it actually had.

What if a worker will never come back? Waiting forever keeps the record honest but leaves the operator stuck. `relish decommission-node worker-a --workloads-stopped --reason "powered off"` is the escape hatch, and it's deliberately a *different* kind of evidence. Only an unscoped Admin can submit it. Raft records who said it, why and when, releases that node's outstanding placements, and permanently retires the node identity, so an old disk can't come back with an old certificate and resume work the cluster has already forgotten. Bun observing a process exit and an operator promising they've pulled the plug are both valid reasons to finish cleanup. They're not the same reason, and the audit record says which one it was.

Tokens, jobs and faults needed their own owners too. A test token is minted inside the lease, scoped to its namespace, never Admin, and it expires no later than the lease does. Jobs in 0.1 ran on the node that received them, so their leases lived on that node (`scope = "node_jobs"`) and a local reaper retired both running jobs and cron registrations that hadn't fired yet. In 0.2.0 every job takes the common job lifecycle, so a job lease lives in Raft with a council and its cleanup cancels the jobs' runs and forgets their definitions (Chapter 12). Chaos faults get a receipt *before* the request goes out, because the server may accept a fault whose response never reaches us; an unresolved receipt makes cleanup `Unknown` rather than `NotRequired`.

One last trap. The reaper used to wait on each lease's operation lock in turn, so a single lease still being deployed stopped every other expired lease from being cleaned. It now asks without queueing:

```rust
let operation_guard = operation_lock
    .try_lock_owned()
    .map_err(|_| LeaseError::Busy)?;
```

`try_lock_owned` returns immediately, with either a guard or an error, where `lock_owned().await` would wait its turn. The "owned" part means the guard holds its own `Arc` reference to the mutex rather than borrowing it, so it can be stored in a struct or moved to another task. A busy lease becomes `LeaseError::Busy` (HTTP 409 to an explicit caller), the reaper moves on to the next one, and it comes back on its next tick.

## Who may break production

Before this tranche, `/v1/fault` checked only that the caller was a Deployer.
Relish also copied `$USER` into `injected_by`. That environment variable tells
you which local account launched the client. It says nothing about the bearer
token Bun authenticated, and a raw HTTP caller could put any name in the JSON
body. Useful display hint, terrible audit trail.

The corrected decision has independent gates:

```text
authenticated role
  + server operation allowlist
  + protected-cluster policy
  + explicit acknowledgement
  = permission to inject
```

For ordinary workload faults the minimum role is Deployer and the operation is
`inject_workload_faults`. An Admin still needs the operation grant. Otherwise
changing a role would silently enable an operation which the server owner
disabled. Unknown and production clusters also require the server's
`allow_protected_mutation` switch. Finally, `--acknowledge` records the
operator's intent. It grants nothing by itself.

Node drain, node kill and council partitions remain
stricter: Admin plus `alter_node_state`. Node pressure uses Admin plus
`saturate_capacity`. The target node repeats these checks after forwarding, so
a permissive source can't confer authority on a stricter target.

Reversal has a deliberately different method:

```rust
policy.authorise_reversal(operation, &caller)?;
```

It still checks the operation's minimum role and server grant. It doesn't
require acknowledgement or the protected-cluster mutation switch. Those
checks stop escalation. Requiring either before removing an active fault could
trap the cluster in the dangerous state after an operator tightened policy.
The agent receives separate booleans for workload, node and pressure reversal,
then checks the actual stored fault type. Authority to remove one class never
leaks into another.

Bun now replaces the compatibility `injected_by` field with the authenticated
token's readable name. Audit events use the credential's stable principal id
instead. `ClusterEvent` gained three backwards-compatible fields:

```rust
pub action: Option<String>,
pub principal: Option<String>,
pub details: BTreeMap<String, String>,
```

`Option<String>` lets old non-audit events omit the two scalar fields.
`BTreeMap` keeps action-specific facts deterministic when serialised. Serde
defaults all three while deserialising older events and skips empty values
while serialising, so existing consumers keep working. A successful injection
records `fault.injected` with fault id, type, duration and target. Every
specific, service-wide, all-workload and council clear path records its own
stable action. The human message remains for people; automation reads the
fields.

For a while faults were the only thing audited, which is backwards: the
actions that most need a name on them are the ones that change who can do
anything at all. Minting or revoking an API token, creating a join token, and
rotating or finalising the secret key now record `token.created`,
`token.revoked`, `join_token.created`, `secret.rotated` and
`secret.rotation_finalised` through one helper, `record_caller_audit`, which
takes the principal from the request's `AuthContext` so a handler can't
attribute an action to anyone but its caller. The token's name goes in the
details for people. The secret a route hands back never does:
`trust_changing_routes_record_who_called_them` serialises every event it
recorded and checks that none of the returned tokens appears in it. A source
check, `trust_changing_routes_record_an_audit_event`, keeps those four
handlers honest. The new event kinds change what a peer's `/v1/events` answer
can carry, so the protocol moved to 34. These events still live in each node's
bounded memory, which makes them a recent record, not an audit log you'd
take to a regulator. Where a durable one should live is an open question in
the F05 plan.

## Make a node disappear without killing Bun

What does a node failure mean in an in-process test? Killing Bun would
certainly look realistic, but the process which owns the timer and cleanup
would be gone too. It also makes a portable acceptance test responsible for
restarting an external service manager. That's a different test.

The node-kill primitive instead closes the three channels which make a Bun
process part of a cluster: gossip, Raft and the reporting tree. The local
management API stays open. Peers stop receiving SWIM acknowledgements, Raft
traffic fails, reports stop, and the normal failure machinery reacts. From the
cluster's point of view the node has gone. From the test runner's point of view
there is still a narrow recovery path.

All three transports share a `NodeTransportGate`. It uses an `AtomicUsize`,
which is Rust's lock-free integer for state touched by several tasks. Each
fault increments the count and each reversal decrements it. The transports
open only when the count reaches zero, so clearing one of two overlapping
faults can't accidentally heal the other one. A three-node acceptance sends
the request through one node, watches another disappear from SWIM, clears it
through the target's management API, and watches it rejoin. Before healing, it
also tries to fail a second voter and proves the quorum rail says no.

Drain is gentler. It adds a critical degraded entry to the node's live
readiness report but keeps every transport open. The leader sees the node as
alive but ineligible, re-plans placements elsewhere, and admits it again when
the final overlapping drain reverses.

These are deliberately privileged operations. The JSON field
`acknowledged: true` records intent, but it grants nothing. Bun also requires
an authenticated Admin and the server-owned `alter_node_state` permission.
When one node forwards a request, it preserves the user's credential; the
target authenticates and authorises it again. It also replaces the
client-supplied `injected_by` value with the authenticated token name before
recording the fault; the event uses the stable credential principal.

Every node fault needs a non-zero TTL. Clearing one manually uses:

```sh
relish fault clear 7 --node worker-2
```

Reversal still needs Admin plus `alter_node_state`, but it needs neither
destructive acknowledgement nor the protected-cluster mutation switch. A
Deployer with `inject_workload_faults` may clear workload faults and leaves
node faults alone. Fault IDs and timers still live in the target process,
though. A node that gossip has marked suspect or dead is still reachable
this way: forwarded reversals (and the node relay) look it up among every
member gossip still knows, not just the live ones. Only once gossip has
forgotten the node entirely must the operator point Relish at its still-open
API to clear it; expiry needs no route and will restore it automatically. Durable lease ownership for node state remains
unfinished. The chaos catalogue must account for that rather than turning
cleanup uncertainty into a cheerful skip.

## Pressuring a node without pressuring Bun

A workload CPU fault edits that workload's cgroup. Useful, but it doesn't test
what happens when one whole node runs short of capacity. C4 in the chaos
catalogue needs the latter: consume a bounded share of one worker's CPU, bring
the node towards a memory-usage target, and check that the rest of the cluster
stays healthy.

The tempting implementation is to start a burn loop inside Bun. That would put
the control plane in the experiment's blast radius and make the process
responsible for cleaning up the resource starvation it is suffering. A fine
way to create a memorable afternoon, but not a useful primitive.

Bun now owns `/sys/fs/cgroup/reliaburger-chaos` instead. Each pressure fault
gets one child cgroup and one hidden helper process. Bun stays in its original
cgroup. The child writes its PID to `cgroup.procs`, allocates the required
resident memory and starts one burn thread per available core. The cgroup's
`cpu.max` limits those threads to the requested percentage of total machine
capacity:

```text
quota = period × cores × percentage / 100
```

One ordering detail earned its comment the hard way. Our first version wrote
`cpu.max` before spawning the helper. Sensible-looking, and wrong: the helper
faults hundreds of megabytes of ballast into residency *inside* that cgroup,
so a 5% quota turned a sub-second startup into a crawl on shared CI hardware
and tripped the four-second readiness timeout. The parent now writes `cpu.max`
only after the helper prints `ready`. The burn threads run unthrottled for one
pipe round-trip, which is bounded and harmless. The memory ceiling still goes
in before spawn, because it is the safety bound on the allocation itself.

Memory needs a more careful definition. `--memory 90%` means "bring total node
usage to 90%", not "allocate another 90%". The helper reads Linux `MemTotal`
and `MemAvailable` *after* joining its cgroup, then allocates only the
difference. The kernel-enforced `memory.max` is the requested percentage of
physical memory. That ceiling doesn't depend on a momentary usage reading, so
the parent's setup and the child's later calculation can't race into an
accidental OOM. `memory.swap.max = 0` also keeps the evidence about resident
pressure rather than swap throughput.

The helper sizes its ballast once. It doesn't chase the target afterwards: if
other processes free memory, node usage drifts below 90%, and if they grow, it
drifts above. We considered a loop that tops the ballast up and gives it back,
and said no. A ballast that shrinks whenever the workload grows hands the
workload the very memory the experiment was meant to take away, and a control
loop fighting the kernel's reclaim is a new source of flakiness rather than a
fault. The acceptance test learned this the hard way. It used to assert the
node-wide `MemTotal - MemAvailable` after apply, and on a CI runner still
reclaiming the previous suite that figure came in 100 MB short of a target the
helper had hit exactly. It now checks what the controller promises: the
helper cgroup's `memory.current` holds the delta measured just before apply,
and stays under `memory.max`.

This helper runs before Bun constructs Tokio's runtime. We replaced
`#[tokio::main]` with an ordinary `main` which handles the hidden synchronous
subcommand first and explicitly builds the normal multi-thread runtime for the
agent path. Otherwise Tokio's worker threads would exist before the helper
joined its cgroup, muddying process ownership and wasting memory in a programme
which only needs to park.

Linux gives us one more safety net: `prctl(PR_SET_PDEATHSIG, SIGKILL)` asks the
kernel to kill the helper when the thread which created it exits. Note *thread*,
not process: that thread can be a Tokio worker, and Linux doesn't wait for the
whole of Bun to die. `prctl` is a C system call, so Rust requires an `unsafe`
block, whose safety comment explains the invariant: the call changes process
metadata and doesn't dereference Rust memory. Bun records the kernel thread ID
immediately before spawning, with no `.await` in between (an await could resume
the task on a different worker thread), and the helper refuses to start unless
that thread still exists inside its parent. A fresh Bun sweeps any `fault-*`
cgroups left by a hard crash.

The storage helpers use the same trick through `Command::pre_exec`, a closure
that runs in the child after `fork` and before `exec`. In a multi-threaded
program, that window is hostile: another thread may have held the allocator's
lock at the moment of the fork, and the child inherits the locked lock with no
thread left to release it. So the closure may only make async-signal-safe
calls, and allocating memory isn't one. Our closure broke that rule on its
error path: `std::io::Error::other("…")` boxes a string. It now returns
`std::io::Error::from_raw_os_error(ESRCH)`, which stores the error code inline,
and the parent turns that code back into a readable message after `spawn`
returns. The `// SAFETY:` comment now says so, because the comment is the part
a reviewer actually checks.

None of this is enabled by merely running as root. The server policy needs the
independent `saturate_capacity` operation plus non-zero CPU or memory ceilings;
both ceilings have a hard 90% maximum. The caller needs an authenticated Admin
role and explicit acknowledgement, and the target repeats those checks after
cross-node forwarding. Only one helper may run on a node, so two individually
safe requests can't add up past the configured bound.

Clearing pressure is deliberately easier than creating it, but not a role
shortcut. It still needs Admin plus `saturate_capacity`; it doesn't need
acknowledgement or the protected-cluster mutation switch. That operation
doesn't let the same caller reverse a drain or node kill. Clear, expiry and
graceful shutdown kill the child and remove its cgroup. Parent death and
startup sweep cover the paths where normal cleanup code never gets a turn.

The privileged acceptance test checks the real hierarchy rather than a mock.
It verifies `cpu.max`, observes the helper PID inside the fault cgroup and the
test/Bun process outside it, confirms the total-memory target, clears the
fault, then drops the controller and proves a restarted owner removes the
stale cgroup. On macOS, rootless Linux or a cgroup hierarchy without both
controllers, capability evidence says `Unavailable`. Honest again.

Honest, but for a while not *current*. The Wyse lab in 0.3.2 refused the
chaos suite on all three nodes with `node_pressure (unavailable)`, although
every node ran rootful with both ceilings at 80% (#2242). A cgroup only offers
the controllers its parent switched on in the parent's
`cgroup.subtree_control`, and systemd switches cpu and memory on at the root
lazily, when a unit or container first asks. Bun started first, found an empty
`cgroup.controllers` in `reliaburger-chaos`, and recorded `false` once, at
startup. Nothing asked again, and nothing said why. Restarting Bun after the
containers were up "fixed" it, which is the kind of fix you don't want an
operator to need.

So preparation stopped being a startup event. `ensure_controllers` makes the
cgroup ready and is cheap to repeat: two reads when it's already right, and
it writes only the controllers that are missing, so it never touches a control
a live helper relies on. If the parent offers cpu and memory but hasn't
delegated them, it enables them there itself, which is what runc does for every
container's ancestors anyway. `NodePressureController::apply` calls it (on the
blocking pool, through the public `prepare`) before each fault.
`/v1/capabilities` asks too, before it reports `node_pressure`, but through
`probe`, which only reads. The first version had the capability report call
the preparing function, and the review of the 0.3.3 train noticed what that
meant: any token, even a read-only one, could make Bun create
`reliaburger-chaos` and write `+cpu +memory` into the host's root
`cgroup.subtree_control`, just by asking what the node could do. A GET should
never change the host. So `check_controllers` reads the same two
`cgroup.controllers` files and gives the same answer `ensure_controllers`
would, and the writes stay in `apply`, which only an authorised fault request
reaches. Its test snapshots every file in the fake hierarchy before and after the
probe and wants them equal, with the pressure cgroup still absent. The startup
result is now only a fallback for a report built without a fresh probe. Startup keeps the
one job that must happen once: sweeping `fault-*` cgroups a crashed Bun left
behind. A probe can't sweep, because a sweep would kill a running helper.

The failure now says what's missing, in the capability's details and in the
refusal: `cgroup v2 cpu controller is unavailable: /sys/fs/cgroup doesn't offer
it`. The tests drive `ensure_controllers` against a fake hierarchy in a
temporary directory: one starts with nothing delegated, fails, gains the
controllers and then succeeds with `+cpu +memory` written; another checks that
the parent's `cgroup.subtree_control` gets the delegation; a third proves a
ready cgroup isn't rewritten. Because the function is plain `std::fs`, it's
compiled for tests on macOS too (`#[cfg(any(target_os = "linux", test))]`), so
the logic is checked on every laptop and not only under `make test-linux`.

## Chaos with a safety catch

We had five recovery scenarios on paper. Running them wasn't the difficult
part. The difficult part was making sure a failed test didn't leave the
cluster in a worse state than the failure it had found.

`relish test --chaos` now checks these five claims, in this order:

1. another council member becomes leader after the leader fails;
2. three live replicas recover after their worker fails;
3. the council majority keeps serving while its minority is isolated;
4. the cluster stays observable under bounded whole-node pressure; and
5. a rolling deployment reaches a real terminal outcome when a node dies
   during an observed active operation.

Each case also reverses its fault and proves the affected node rejoins or the
expected replicas return. The fifth case is worth spelling out. If the deploy
finishes before the runner observes an active operation, we haven't tested
"node death during a deploy". The result is `Unknown`, not an optimistic pass.

Could we run the five in parallel to save time? Individually acceptable blast
radii don't compose. Failing one worker while another case isolates a council
minority can turn two tidy experiments into one accidental outage. The chaos
suite therefore ignores the ordinary parallel width and uses one permit.
After a case gets that permit, it fetches capability evidence again. The
evidence expires after 15 seconds; checking it before waiting in the queue
would let a destructive decision outlive the facts behind it.

The preflight requires at least three nodes, an available container runtime,
and the union of capabilities and server operations used by the selected cases.
With no filter, all five run and require node kill, node pressure,
`provision_isolated_workloads`, `alter_node_state` and `saturate_capacity`.
Protected clusters need their server-owned mutation gate.
The interactive command asks the operator to type exactly `yes`; automation
uses `--yes`. This records consent. It doesn't invent authority, and there is
no `--override`.

Why fail an unfiltered invocation instead of skipping the pressure case on a
rootless machine? Because "five chaos tests passed" must mean we ran five chaos
tests. Select a supported subset explicitly with exact scenario names, for
example `relish test --chaos --filter dead_worker_node_has_workloads_rescheduled`.
This needs node kill and `alter_node_state`, but neither node pressure nor
`saturate_capacity`. Selecting the pressure case still requires its capability
and grant. Unknown names and empty comma-separated selections are errors.
The report names the cases that actually ran; a subset is not a full run.
ProcessGrill stays separate for the same reason: fixed host ports can't restore three replicas onto two surviving
nodes. The catalogue uses the digest-pinned BusyBox OCI workload which runs
under both runc and Apple Container, although the full pressure scenario still
needs rootful Linux cgroup v2.

Now, cleanup. A `TestContext` is cloned into the case task. When that task
times out, the runner aborts it before cleanup; when it panics, Tokio returns a
`JoinError`. In both cases the outer context must still know which faults the
inner task created. The guard holds:

```rust
Arc<Mutex<Vec<OwnedFault>>>
```

`Arc<T>` is an atomically reference-counted shared owner. Unlike an ordinary
borrow, it can cross a spawned task boundary and outlive the stack frame which
created it. `Mutex<T>` permits one task at a time to mutate the vector. We use
Tokio's asynchronous mutex because waiting for it must not block a runtime
thread. Cloning the guard clones the `Arc`, not the vector, so the runner and
case always see the same ownership ledger.

Every ledger entry contains the target-local fault id, owning node and the
direct client which created it. Teardown removes entries newest first and
calls the specific delete endpoint. If a delete fails, the entry stays in the
ledger for a retry and cleanup becomes `Unknown`. We never call blanket
`fault clear`: it could reverse an operator's unrelated experiment. A council
partition is an ordinary node fault on `POST /v1/fault`, so it hands back the
same fault summary as every other injection. It used to have its own
`/v1/chaos/partition` endpoint with a `chaos heal` that cleared everything.
Nothing had shipped, so we deleted both rather than keep a second path.

The regression tests drive that guard through both timeout and panic, observe
two exact injections and two exact reversals, and require confirmed cleanup.
Another test starts with deliberately expired evidence, serves a fresh
snapshot from Bun, and proves a chaos case receives the fresh one. These are
small tests for an unpleasant class of failure. That's exactly why they're
there.

## When faster is worse

Suppose one benchmark falls from 100 ms to 80 ms and another falls from 100
requests per second to 80. The arithmetic is identical. The verdict isn't.

Every benchmark metric therefore carries `higher_is_better`. Comparison uses
that field rather than guessing from the unit. Latency rising by more than 10%
is a regression; throughput falling by more than 10% is a regression. Exactly
10% is the boundary, not a failure. Metrics missing from either report get
listed separately because absence isn't performance data.

The value alone still isn't enough. Fifty resolver requests and two hundred
resolver requests don't describe the same experiment, even if both results say
`ms`. Each metric carries a sorted map of parameters such as request count and
payload bytes. Rust's `BTreeMap` keeps keys ordered, which makes JSON output
and compatibility diagnostics deterministic. Different units, direction or
parameters refuse comparison.

The report also fingerprints the environment:

- cluster node and council-member counts;
- every node's compilation target and profile;
- runtime name, version and rootless mode; and
- kernel and architecture.

What isn't a compatibility check? The binary version and Git SHA. Comparing
two different builds is the point. We record both, then permit them to differ.
Node names and cluster identity may differ too; two otherwise identical
clusters can provide a useful comparison.

Hosted workers are a special case. Their neighbours, CPU allocation and noisy
storage can change underneath a run. If either report says it came from a
hosted environment, we still calculate and show regressions, but mark the
whole comparison informational. A shared CI worker shouldn't veto a release
because somebody else's job woke up at the wrong moment.

The JSON parser is deliberately strict. `schema_version` is 2 and every report
type rejects unknown fields. An additive change therefore needs a schema bump
instead of being silently ignored by an older Relish. Duplicate metric names,
zero samples, negative or non-finite values and unknown node fingerprints also
refuse a verdict.

One small Rust detail prevents a surprisingly awkward bug. Percentage change
usually looks like this:

```text
(current - baseline) / abs(baseline) × 100
```

A zero baseline makes that percentage undefined. JSON has no portable
representation for infinity, so `change_percent` is `Option<f64>`: `Some(x)`
for a finite percentage and `None` (JSON `null`) for a zero baseline. The
directional result still works from the raw values. We keep the evidence
without producing invalid JSON. Tiny type, useful constraint.

## Measure the journey, not the shortcut

Our first benchmark sketch timed service discovery with the resolve API. It
timed an HTTP handler and a map lookup. Useful perhaps, but it didn't answer
the question an application cares about: how long does a DNS query from my
container take?

The same shortcut appeared in the network test. Fetching a backend's published
host port bypasses the service name, VIP and packet redirection. A wonderfully
fast result would merely prove that we hadn't measured Reliaburger.

The implemented paths are more prosaic:

1. deploy a source BusyBox container under a server-owned lease;
2. execute `nslookup target.namespace.internal` inside it for discovery;
3. execute `wget` against that name for throughput; and
4. let the request cross Onion's service VIP before it reaches a backend.

The number includes process-exec overhead. That's deliberate and recorded in
the metric's `parameters` map, so it can't be compared with a future raw-socket
method by accident. If exec overhead dominates the result, the next honest
step is a small benchmark client inside the pinned image. Switching back to
the control API isn't.

Every suite has a 60-second quick deadline or a five-minute full deadline. The
runner starts the suite with `tokio::spawn`, then waits with
`tokio::time::timeout`. A `JoinHandle<T>` is Tokio's owned reference to a
spawned task. Awaiting it produces either the task's value or a `JoinError`
(for example, when the task panics).

Dropping a `JoinHandle` does not cancel its task. That catches people coming
from ordinary scoped threads, and it would be dangerous here: a timed-out
capacity probe could keep creating workloads in the background. The runner
calls `abort()` and then awaits the handle so cancellation has actually
settled.

Now, the awkward bit. Aborting the suite also prevents its local cleanup code
from running. We keep lease IDs and chaos fault IDs in cloned guards outside
the task. The server persists each lease, while the client guard uses an
`Arc<Mutex<Vec<_>>>` for IDs added during the run. After success, error, panic
or timeout, the runner reverses exact owned faults and asks Bun to release
every lease. It accepts a metric only after both cleanup paths are confirmed.

This is why schema 2 has both `skipped` and `failed`. A missing optional
capability discovered before provisioning is a skip. Once a suite starts, a
timeout, API error, panic or uncertain cleanup is a failure. Calling the latter
a skip would make the report look healthier as the system became less
responsive. That's quite a trick, but not a useful one.

Two probes need another lock. State reconstruction really kills the observed
council leader, so it needs `--disruptive --yes`. Capacity deliberately fills
the scheduler with one-millicore, one-mebibyte workloads and needs
`--capacity --yes`. These flags record the operator's intent. The authenticated
role and server-owned operation policy still decide whether anything happens.
Relish adds a dedicated capacity-probe header to each saturating apply. Bun
accepts it only with a live lease, Admin role, `saturate_capacity` and the
protected-cluster mutation gate. The client isn't its own safety authority.

Image distribution has one remaining caveat. Pickle doesn't yet provide
lease-owned manifest deletion or deterministic cache eviction. Pushing a
fresh 16 MiB image per run would leave permanent catalogue entries. Instead,
the current metric deploys the pinned multi-architecture image once per node
and records `cache_state = uncontrolled`. That measures current image
availability, not a clean cold-cache replication experiment. The report says
so. We can build the stronger benchmark after we can clean up its evidence.

## Diagnosis starts with what we actually know

Imagine `relish wtf` says every certificate is healthy. Good news. Except it
never managed to read certificate metadata. That's not healthy. It's a blank
space wearing a green hat.

The diagnosis engine therefore accepts an evidence snapshot rather than a
pile of convenient values. Each source has one of four states:

```rust
enum Evidence<T> {
    Available { observed_at: u64, value: T },
    Degraded { observed_at: u64, value: T, reason: String },
    Unavailable { reason: String },
    Unsupported { reason: String },
}
```

The angle brackets make `Evidence` a generic enum: `T` stands for the type of
value a particular source returns. `Evidence<Vec<NodeObservation>>` and
`Evidence<CouncilObservation>` share the same availability rules without
turning their very different data into untyped JSON. The compiler still knows
which value belongs where.

`Degraded` carries facts we can still use, plus the reason the inventory isn't
complete. `Unavailable` means the source should work but didn't answer.
`Unsupported` means we don't yet expose the fact needed for an honest verdict.
All three produce an `Unknown` report entry. None produces OK. This sounds
fussy until a diagnostic command is the thing you reach for during an outage.
Then it's the whole point.

The snapshot also supplies `collected_at`. The pure function
`diagnose(&WtfInputs)` never reads the wall clock or makes a network request.
The same captured evidence always produces the same report, which makes every
time window deterministic in a unit test.

Take crashloops. A workload with a lifetime restart count of 30 may have run
perfectly for six months since its last failure. Calling that a current
crashloop is nonsense. We require three timestamped restart events of one
instance inside the last 15 minutes. When that pattern fires, the engine looks
for a deploy of the same application and namespace in the preceding 30
minutes, then attaches the first recent error log. One finding now answers three questions: what failed,
what changed, and what did the process say?

That rule is only as good as the events behind it, and in 0.2.7 the agent gym
(#1086) caught us short. An app that exited five seconds after each start
reached `restart_count` 5 with only two `restart` events, so `wtf` called it
`under-replicated`. An exited app has two ways into a restart. An exit the state
sweep sees goes through `observe_app_exit`, which restarted the instance at
once if its backoff was over and recorded nothing. An exit inside the backoff
waits for `retry_restart`, which recorded the event. Only the slow path wrote
history. The fix is to have one door: `observe_app_exit` now calls
`retry_restart` too, so whichever tick moves the instance back to Pending
records the event, exactly once, and an exhausted budget fails the instance
with the same `exhausted its restart budget` event either way (#1652).

"Of one instance" came later, from 0.3.1's soak (#2197). Until then the rule
counted an app's restarts together. The soak's chaos scenario restarted two of
a three-replica app's instances on purpose, and a moment later its pause froze
the third, whose health checks failed, so Bun restarted that one too. Three
restarts, one app, inside 15 minutes: `wtf` called it a crash loop and kept
saying so for the whole window. Each replica had restarted once, for its own
reason. A crash loop is one process that keeps dying, so the check now groups
restarts by instance, and each instance needs three of its own.

Grouping by instance turned up a second bug. Bun records the instance as the
restart decision's `instance` evidence, but the collector read a key called
`instance_id`, which no event has ever carried. Every restart reached
`diagnose` with no instance, and no unit test noticed, because the tests built
their `RestartObservation`s by hand. The new test records a real decision in an
`EventStore` and reads it back through the collector. Restarts that still name
no instance, such as a restart that failed before it got going, are counted
together, as the old rule counted all of them.

The grouping is a map of maps. Spelled out, its type is:

```rust
BTreeMap<(&str, &str), BTreeMap<Option<&str>, Vec<&RestartObservation>>>
```

The outer key is the app and namespace, borrowed from the observations as
`&str` rather than copied into new `String`s; the borrow checker makes sure
the map doesn't outlive the inputs it points into. The inner key is the
instance, `Option<&str>`, so "no instance" is a key of its own, `None`, rather
than an empty string that might collide with a real name. `BTreeMap` rather
than `HashMap` keeps the report's order the same on every run. Clippy calls
a type this deep "very complex", so the code names the inner map
`RestartsByInstance<'a>`, a `type` alias: a second name for the same type, as
`typedef` is in C, carrying the lifetime `'a` that ties its borrows to the
inputs.

The same rule keeps the other checks honest. Disk pressure needs used capacity
with a node and storage-domain attribution. CPU throttling needs an increase in
cgroup throttled time, not high CPU usage. Certificate expiry needs public
`not_after` and rotation state, never private key material. If Bun can't expose
one of those facts yet, `wtf` says so.

Output uses four separate lists: `critical`, `warnings`, `unknown`, and `ok`.
The report carries schema version 1 and rejects unknown top-level fields while
deserialising. This is less forgiving than Serde's default. That's useful for
an automation contract: adding a field requires us to decide whether an older
consumer can understand it, instead of silently pretending that it can.

Finally, application scope is structural. `relish wtf --app api` runs app
checks and filters alerts, restarts, services and deploys to `api`; it doesn't
manufacture `Unknown` rows for cluster evidence it deliberately didn't fetch.
Unknown means missing required evidence. It doesn't mean "we chose not to ask".

### Three ways to read one report

The first human report printed every result: each finding with its details
and `next:` step, and every OK row in full. On the three-node Wyse lab that
was seventeen OK lines to scroll past to learn that nothing was wrong. In
0.3.1 (#2180) `relish wtf` got three views instead. The default is a table,
one row per check with its status. `--short` prints the counts and only what
isn't OK. `--explain` prints every check with what it tests, the numbers that
decide it and where the manual covers it.

A table needs a row per *check*, and the report doesn't have checks. It has
three kinds of id. An OK row carries the check's id (`crashloops`), a finding
carries its own (`crashloop`), and an UNKNOWN carries the evidence source it
couldn't read (`restarts`). The council check alone can report nine different
findings. So a new module, `src/relish/wtf/checks.rs`, ties them together:

```rust
pub struct CheckKind {
    pub id: &'static str,
    pub findings: &'static [&'static str],
    pub sources: &'static [&'static str],
    pub tests: &'static str,
    pub docs: &'static str,
    pub manual: &'static str,
}

pub const CHECKS: &[CheckKind] = &[ /* one per check, in run order */ ];
```

`&'static str` is a borrowed string that lives for the whole program: a
literal compiled into the binary. A `const` table built from them costs
nothing at run time, and needs no allocation, no `lazy_static` and no
`String`. It's the same shape as the finding catalogue `relish agent
explain` reads (see "Built for Humans and Their Agents"), and the explanation of each
check sits right beside that catalogue's thresholds. `--explain` doesn't
repeat the numbers in prose. It prints them from the constants the checks
compare against, so the words can't say 15 minutes while the code says 10.

The `next:` steps needed the same treatment, and the November 2026 audit
showed why (#2468). Three of them named commands that couldn't run. The
disk-pressure finding said `relish pickle gc`, which has never existed. The
unreachable-node finding said `relish dev shell <node>`, which only works on a
developer Lima cluster, and `journalctl -u bun`, though the systemd unit is
`reliaburger`. The dead-node finding said "drain it", and there's no drain
command yet. `relish agent diagnose` hands the same strings to AI agents,
which will try to run them. The text is fixed, and a test now keeps it fixed:
`every_command_a_wtf_suggestion_names_exists`, in `src/bin/relish.rs` because
that's where the real clap tree is, reads the source of the wtf and diagnose
modules with `include_str!`, takes every backtick-quoted span that starts
with `relish `, and walks the words through `Command::find_subcommand` until
the first placeholder or flag. A suggestion naming a subcommand clap doesn't
know fails the build's tests. `include_str!` embeds a file's text into the
binary at compile time, so the test reads exactly the source it was built
from, with no path to get wrong at run time.

The renderer groups the report's four lists into rows, and the row type
borrows from the report rather than copying it:

```rust
struct CheckRow<'a> {
    name: &'a str,
    kind: Option<&'static CheckKind>,
    critical: Vec<&'a WtfFinding>,
    warnings: Vec<&'a WtfFinding>,
    unknown: Vec<&'a WtfUnknown>,
    ok: Vec<&'a WtfOk>,
    // ...
}
```

The `'a` is a lifetime parameter. It says every reference in a `CheckRow`
points into something that lives at least as long as `'a`, here the
`WtfReport`. In C you'd keep pointers into the report and promise yourself not
to free it first. In Go the garbage collector keeps it alive for you. Rust
makes the promise part of the type, so the compiler rejects any code that
drops the report while a row still points into it.

Sorting worst first falls out of one derive:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Status {
    Ok,
    Unknown,
    Warning,
    Critical,
}
```

A derived `Ord` on a fieldless enum orders the variants as they're declared,
so `Critical > Warning` holds and a row's status is just the worst thing in
it. The order of the lines in the source is the policy, which is a little
surprising the first time you see it, so the comment above the enum says so.

What does a check that the catalogue doesn't know about do? It still gets a
row, named after its own id, without the explanation. A result that vanished
from the table because nobody updated a list would be the green hat again.
Tests stop that from shipping, though: every finding id must belong to exactly
one check, every UNKNOWN source the engine can produce must too, and every
check's docs link must name a heading that exists in the manual chapter that
`relish manual <topic>` opens. A new check without an explanation fails CI.

The views change only the human report. `--short --output json` is refused
rather than quietly ignored, because the JSON contract above doesn't change:
the machine report always carries every finding. Exit codes don't change
either. The view is how much you read, not what `wtf` found.

## A small diagnostic surface

Mayo already records CPU usage. Could `wtf` call an application throttled when
that number reaches its configured limit? No. A busy process can use its full
entitlement without the kernel ever delaying it, while a bursty process can
accumulate throttled time between ordinary usage samples. They are different
facts.

Bun's authenticated `/v1/diagnostics` endpoint reads the cgroup v2 `cpu.stat`
counter twice. The window defaults to one second and the server clamps it to
ten. We subtract the first cumulative `throttled_usec` value from the second
and report seconds of actual throttling. If an instance appears, disappears or
resets its counter during the window, the source becomes degraded or
unavailable. Churn isn't zero throttling.

The endpoint also resolves each configured storage domain to its containing
filesystem. It returns the domain attribution with byte counts
and a percentage, but never the configured host path. The distinction matters:
"disk is full" is less useful than "the filesystem holding image layers is
full", and an API response doesn't need to publish the server's directory
layout to say either.

Certificates get the same treatment. The wire carries only the certificate
kind, identity, issuer, serial, expiry time and rotation state. It does not
carry DER, PEM or private keys. Right now Bun can safely expose its node leaf,
but it doesn't expose a complete workload inventory and it can't hot-reload a
new node leaf into every cluster transport. The source therefore says
`degraded`. `wtf` can still warn if that known leaf approaches expiry, but it
won't claim that certificate rotation is healthy.

Notice what the endpoint doesn't do. It doesn't diagnose anything. It records
local facts with a schema version and collection state. Relish will fan those
facts out across the cluster and the pure engine will decide what they mean.
Keeping observation and judgement separate lets us test both halves without
teaching the API handler a second, subtly different diagnostic catalogue.

## Asking the whole cluster

The pure function is useful, but operators can't diagnose a cluster by writing
a Rust value by hand. Relish now builds that value from live APIs.

It starts with the configured Bun node. That first health check is special: if
it fails, Relish stops. Without an entry node it can't know which peers should
exist, so a partial report would look more authoritative than it is. Once the
entry answers, Relish reads the membership view and fans requests out to every
expected node concurrently. Each peer gets the same transport, credentials and
certificate authority as the entry client, and every request has a ten-second
limit.

This introduces another useful Rust pattern. We can create a `Vec` of futures
and pass it to `join_all`. The futures run concurrently, but the returned
results retain their input order. Each result is a `Result`, so one dead node
doesn't cancel evidence from the healthy ones. The collector turns the failed
part into `Evidence::Unavailable` or `Evidence::Degraded` and carries on.

The collector asks a separate question for services: what *should* exist? Bun's
authenticated `/v1/diagnostics/apps` view supplies desired and scheduled
replica counts. Relish compares those with the live resolver table. If we only
walked the resolver, a service with no entry would vanish from the diagnosis.
That is precisely the broken service we wanted to find. Absence is evidence
only when you also have the intended state.

We put bounds on correlation too. Relish fetches recent logs only for
applications that already have enough timestamped restart events to be
crashloop candidates. It caps the number of candidates and lines, and accepts
stderr or structured error levels rather than matching an alarming word in a
perfectly ordinary sentence. The restart and terminal deploy stores remain
bounded and process-local, because restarting Bun can erase relevant history.
A clean collection therefore arrives as `AvailableWithCaveat`: the checks
still judge it, and the caveat says what the stores can't promise.

Bounded has a second edge. Relish asks each node for its newest 1,024 events,
which is all the ring holds, and a full answer means older events have gone.
At first `wtf` treated any full answer as possibly incomplete, so `restarts`
went unknown, and `crashloops` with it. On a node running one job a minute
that took about a day (#3004). But the crash-loop check only counts restarts
from the last 15 minutes. If the oldest event a full ring returns is older
than that, every event inside the window came back, and nothing the check
counts is missing. Only a ring that filled up inside the window may have
dropped a restart that matters, and only that one still makes `restarts`
unknown, keeping the restarts it did see. An oldest event exactly at the
window's start counts as inside: timestamps are whole seconds, so dropped
events could share that second.

We could have asked Bun for restart events only, or for events since the
window's start. `/v1/events` filters by app and severity, not by kind or
time, so that would have meant a new query on the agent, and a second request
per node, since the same list also feeds the replica check's "gave up on this
instance" decisions. The answer we already get says whether it reaches far
enough.

Finally, the shell contract is small enough to remember. `relish wtf` returns
0 only when every selected source was observed and healthy, 1 for a critical
finding, and 2 for warnings or unknown evidence. `--app` removes unrelated
cluster checks structurally. `--watch` repeats the human report every 30
seconds, while JSON and YAML remain one schema-versioned report per process.

One check arrived late, from the homepage tour. With one of three frontends
gone for five minutes, `wtf` reported that every service had a healthy
backend. Quite true: two healthy backends is still "a healthy backend". So
`wtf` now also compares each app's running replicas with its desired count,
using the placements the leader recorded and each node's own instance list,
and warns with the missing replicas' whereabouts: `1 replica placed on
rb-…-3 is not running (rb-…-3 is not a live member)`, or `1 replica has no
placement yet` when the scheduler hasn't found room.

### One door in

The first laptop cluster broke that fan-out without a single error message.
Each node advertises its API on its own guest address, say
`192.168.104.3:9117`. From inside the cluster that's fine. From a Mac, behind
Lima's user-mode network, only node 1's port is forwarded to `127.0.0.1`.
Every peer request timed out, and `wtf` dutifully reported two of three nodes
as unreachable on a perfectly healthy cluster. Honest about what it saw, and
wrong about the cluster.

We could have tried each advertised address first and fallen back when it
didn't answer. That means a ten-second wait per unreachable node on every run,
and two code paths whose difference only shows up on somebody's laptop. So
there's one path: every per-node request goes through the entry node. The
client builds a relayed client with `BunClient::via_node`, whose base URL is
`{entry}/v1/nodes/{node}/relay`, and every existing method (`health`,
`diagnostics`, `events`, `probe_path` and friends) just works, because each one
formats its path onto the base URL.

The relay on the server is deliberately not a proxy. It forwards a short list of `GET`
paths and two kinds of `POST` (`/v1/path`, and `/v1/exec/{app}/{namespace}`
since the V02 triage found `relish exec` could only reach instances on the
entry node), refuses everything else with a 404,
forwards the caller's own `Authorization` header and never the node's service
token. So a relayed request can't do anything the caller couldn't do by
dialling the node directly. A test proves it: a token scoped to one app asks a
peer's `/v1/status` through the relay and gets back only that app's
instances. If the relay had quietly used the node's identity, the peer would
have shown everything.

A short list has the opposite failure too: a new per-node read that nobody
adds to it. 0.2.1 gave `relish wtf` a GitOps check that asks every node,
because only a node knows whether its own `[gitops]` drifts from the
cluster's, but `GET /v1/gitops` never joined the list. On every cluster the
check came back UNKNOWN with "the node relay does not forward GET /v1/gitops"
(#1286). It's on the list now, with a test beside the other per-node reads;
`POST /v1/gitops/config`, which changes the configuration, stays off.

### The catalogue needed the same door

`wtf` got its door in; `relish test` didn't. The V02 soak ran
`relish test --profile full-runc --filter volumes,image-registry,workload-identity,ingress,deployments`
from the Mac against the quickstart cluster, every cycle for twelve hours, and
the same ten of fifteen cases failed every time. Two separate reachability
bugs, neither of them in the cases themselves.

The volume, ingress and identity cases timed out. Each waits for its app with
`wait_running_cluster`, which fans out to every node's `/v1/status` through
`TestContext::node_clients`, and `node_clients` dialled each node's advertised
API address. Including the entry node's own, which on a Lima guest is its
guest port and means nothing on the Mac. The poll loop treats an unreachable
node as "try again", so each case spun until its five-minute deadline, and
cleanup then couldn't confirm anything either ("could not inspect cleanup on
node rb-…-1"). The fix has two halves. The entry node is now the connection the
run already has, always. Peers go by a `PeerRoute`:

```rust
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PeerRoute {
    #[default]
    Direct,
    Relay,
}
```

`#[derive(Default)]` on an enum needs to be told which variant is the default,
and `#[default]` on `Direct` does that. It's what the bench suites and unit
fixtures get without having to say so.

Why not relay everything, as `wtf` does? Because inside the cluster network
the direct route is the one the chaos catalogue was designed around: it injects
a node fault through the target's own API and clears it the same way, which
keeps working even after every peer has forgotten the target. The relay
refuses fault `POST`s by design (there's a test that says so). So `relish test`
keeps the direct route wherever it works, and asks once per run. `PeerRoute::detect` tries each peer's `/v1/health` directly, and only if
one fails does it try the same peer through the relay. Direct everywhere means
`Direct`; a peer that answers only through the entry node means `Relay`; a peer
that answers neither way is simply down and decides nothing. That's one probe
per peer per run, and it only costs its five-second timeout when a peer really
is out of reach.

The chaos catalogue then needed three more things, because the soak's
`dead_worker_node_has_workloads_rescheduled` timed out from the Mac in exactly
the same way. First, a node fault can't go through the relay, but it doesn't
have to: Bun already routes a node fault, and its reversal, to the
`target_node` the request names. So `TestContext::fault_owner` hands the chaos
guard the target's own client on a direct route and the entry node's client on
a relayed one. Second, the observer that watches the target go `dead` and come
back may itself be a relayed peer, so `GET /v1/cluster/nodes` joined the relay's
reads. Third, and this one is on the server: a node-kill closes the target's
cluster transports but leaves its API open, and the relay only knew *live*
members. The moment gossip declared the target dead, every relayed status poll
and the fault reversal got "target node is not alive or is unknown". Bun now
keeps a second table, `KnownMembers`, with every member gossip still knows
(alive, suspect or dead, not left), and the relay and forwarded reversals fall
back to it. Injection still refuses a node the cluster has lost. The table
reaches the handlers as an axum `Extension` layer rather than another
parameter on a constructor that already takes about thirty, and a handler asks for
it as `Option<axum::Extension<KnownMembers>>`, so a router built without it
(most tests) behaves as before.

So the relay's allow-list grew by two reads: `GET /v1/cluster/nodes`, and
`GET /v1/deploys/history/{app}` because the deployment cases compare each
node's own history. One app segment, nothing nested, like the exec rule.

The next soak ran the case again with all of that in place. It timed out
again, at 600 s, and this time cleanup was confirmed. So was it the
rescheduler? Rescheduling after a node dies is about as core a promise as an
orchestrator makes, so we checked that first. A new cluster test,
`a_killed_worker_has_its_replica_rescheduled_on_the_survivors`, kills a
worker with the same fault the case uses (`NodeKill` with its containers) and
waits for three running replicas on the two survivors. It gets them in about
ten seconds.

The soak's own evidence said the same thing, if you knew where to look. The
status snapshots taken just before and just after the case show every
workload on every node with the same process id. A node-kill with
`kill_containers` would have changed all of them on its target. And the
leader, which logs "cannot place" every two seconds while a node holding a
pinned app is gone, logged nothing. The fault was never injected. The case
never got past its first line of real work: waiting for its three replicas to
run.

They never could. The chaos scenarios built their workload with
`httpd -f -p <port> -h /etc` and health-checked it on `/hostname`, expecting
`/etc/hostname`. The pinned BusyBox image has no `/etc/hostname` (Docker
bind-mounts one; we don't), and no `PATH` either. The ingress fixture learnt
exactly this on 17 September and was fixed then; the chaos module had its own
copy of the old spec and nobody ran it on a real runtime until the soak. The
script now lives in one place, `container_http_script`, which both fixtures
call: it writes its own `hostname` file, serves only that directory, and names
BusyBox by absolute path. A unit test parses each chaos spec and checks that
the file its health check asks for is one the script writes, and that every
external program is an absolute path.

Why did it take two soaks to see? Because the report said only "case
exceeded its 600000 ms deadline". The case's own wait knew precisely what it
was stuck on (three running replicas, and the states it last saw), but it
gives up on the same deadline the runner enforces, and the runner won the
race and cancelled it before the message came back. Now each poll helper also
leaves a note on the context as it goes. The note lives in a `CaseTrace`, a
newtype around `Arc<tokio::sync::Mutex<TraceState>>`, so every clone of the
context shares one trace. On a timeout the runner appends the note:

```rust
if let Some(note) = context.trace.take_wait().await {
    reason.push_str("; it was still ");
    reason.push_str(&note);
}
```

`reason` here was bound by an earlier `if let TestOutcome::Unknown { reason, .. }
= &mut outcome`. Matching on `&mut outcome` binds `reason` as a mutable
reference into the enum, so we can extend the string in place without
rebuilding the variant, and the `..` skips the fields we don't need. We didn't
give the body a grace period to return its own message instead: an existing
test insists that a timed-out body stops at its deadline, and a case that can
keep acting after it would be a worse bug than a terse report.

### Evidence before cleanup

The note helped only while a wait helper was running. In 0.3.0 candidate 4's
final soak, `deploy_from_cluster_registry` ran for five minutes and the report
said "case exceeded its 300000 ms deadline", full stop (#2128). The case had
four stretches where it could hang: staging the image into the registry, the
apply, the wait for a running instance and the `wget` inside the container.
Nothing said which. And by the time the soak harness bundled its evidence, the
runner had released the case's lease, which removed the app. The journals
showed it had been applied, and that was all. Was the instance never started,
or did the probe inside it hang? Nobody could tell, and a five-minute stall in
58 clean runs doesn't reproduce on demand.

So a case now names its steps. `TestContext::step` runs a future under the
case deadline, and puts its name in the trace while it runs:

```rust
pub async fn step<T, F>(&self, name: &str, future: F) -> Result<T, String>
where
    F: std::future::Future<Output = T>,
{
    let sequence = self.trace.begin_step(name).await;
    let output = self
        .deadline
        .run(name, future)
        .await
        .map_err(|error| error.to_string())?;
    self.trace.end_step(sequence).await;
    Ok(output)
}
```

`step` is generic over two types. `F` is whatever future the caller hands
over, and the `where` clause says it must be a `Future` whose output is `T`,
so `step` gives back exactly what the future produced, wrapped in a
`Result`. Rust compiles a separate copy of `step` for each `F` and `T` it's
called with (monomorphisation), so unlike a Go interface value there's no
boxing and no dynamic dispatch. The wait
helpers, `apply` and `exec_in_workload` open steps the same way, so most cases
get them without asking.

The interesting part is what *doesn't* happen. When the runner's deadline
fires, it drops the case's future, and Rust drops a future by simply never
polling it again. `end_step` never runs. That's exactly what we want: a step
with no end is the step the case was in when it was cancelled, and the runner
reads it from the trace and says so: `case exceeded its 300000 ms deadline
during step "exec in registry-web"`. The `?` on the deadline does the same
when the step runs out of time by itself. No guard object, no `Drop`
implementation. Cancellation leaving state behind is usually a bug; here it's
the evidence.

The trace keeps at most 16 steps in a `VecDeque` (a ring buffer from the
standard library, cheap to push at the back and pop at the front). When it's
full it drops the oldest *finished* step first. The workload-identity case
polls `exec_in_workload` every 100 ms inside its own "wait for workload
certificate" step, and a plain ring would push that enclosing step out after
a couple of seconds of polling.

Then the state. After a case fails or times out, and before teardown, the
runner calls `capture_failure_state`. It reads the case's instances on every
reachable node, the newest deployment of each app, recent events about them
and what the server says of the lease, and puts the lot in the case's report
entry as `failure_state`. So `relish test -o json` and every soak pulse
snapshot carry the app's state at the moment it failed. Three rules keep it
honest:

- **Bounded.** 16 steps, 8 apps, 32 instances, 20 events and 300 characters
  per text field. A pulse snapshot is kept for every hour of an 8-hour soak,
  and a capture mustn't turn one into a megabyte.
- **Missing isn't empty.** A read that fails goes into `errors`. An empty
  `instances` list then means the cluster said there were none, not that we
  couldn't ask. Each node's status is its own read, and they run together
  through `futures_util::future::join_all`, which polls a list of futures at
  once and returns their outputs in order. The first version asked the nodes
  one after another inside a single read, so one partitioned node cost the
  capture every node's instances. That's exactly when you want them.
- **App text stays marked.** An event's message can quote what an app said,
  so it's wrapped as untrusted text, the same wrapper `relish events -o json`
  uses, before it reaches a report an agent might read.
- **It can't wedge teardown.** Each read gets three seconds, the whole
  capture 15, and the case's lease is 15 seconds longer to cover it.

The soak harness had the mirror image of the problem. Its `record_failure`
already ran before its own cleanup for most checks, but `relish test` cleans
up inside the run, minutes before the harness gets to look. Now the pulse and
the chaos scenario hand their JSON report to `record_failure`, which copies
each failing case's capture into `failures/<n>/captured-state.json`, takes
the journals from a minute before the case started (or the last 15 minutes,
whichever reaches further back), and links the capture from the failure line, so the next reader
starts from it.

The registry cases failed faster: "blob upload POST failed … https://127.0.0.1:5050".
They push to `ctx.registry_base()`, the registry origin from the capability
report. A managed connection replaces the node's listener with the host
forward from the local context (quickstart writes `https://127.0.0.1:15050`
there). But the soak picks a live node for every call, so it passes
`--endpoint https://127.0.0.1:<that node's API forward>`, and an explicit
endpoint bypasses the context completely. What was left was the node's own
listener, `0.0.0.0:5050`, rewritten to the API host: a port nothing forwards.

The context's credentials should stay bypassed; that's the point of
`--endpoint`. Its forwards are a different kind of fact. They describe how this
host reaches that cluster's registry and ingress, and they stay true whichever
node's API you picked. The only question is whether it *is* that cluster. The
answer relish already has is the CA it pinned for the connection, so
`LocalContext::forwards_for_ca` hands the forwards over only when the
connection's CA is byte-for-byte the context's:

```rust
let connection_ca_pem = connection_ca_pem?;
let context_ca_pem = std::fs::read(&self.ca_cert).ok()?;
(context_ca_pem == connection_ca_pem).then(|| self.service_endpoints.clone())
```

`?` works on `Option` as well as `Result`: `None` returns `None` from the
function straight away. `.ok()` turns the read's `Result` into an `Option`,
dropping the error, which is right here: an unreadable CA file means "no
forwards", not a failed command. And `bool::then` runs the closure and wraps
its value in `Some` only when the bool is true. No CA, a different CA or a
missing file all mean no forwards, and relish behaves exactly as before.

The last change was a message. A lease release that got through but wasn't
confirmed within its 30-second budget used to say "could not reach the lease
owner", the same words as a connection refused. It now says the owner didn't
confirm cleanup in time, which points at the server rather than the network.

`testkit::context` has unit tests for both routes (entry node on its own
connection, peers at `{entry}/v1/nodes/{node}/relay`, a `/v1/status` answered
through a fake relay) and for detection (relay when a peer answers only that
way, direct when every peer answers, direct when a peer answers neither way).
`chaos::scenarios` checks that a relayed node-kill is injected and reversed
through the entry node, naming the target both times, and `bun::api` checks that
the relay reaches a member gossip no longer counts as alive.
`local_context` tests the CA match. The integration test
`registry_cases_push_through_the_contexts_forward_with_an_explicit_endpoint`
runs the real `relish test --filter image-registry` with `--endpoint` against
a secure single node, with a context whose registry forward is a counting TCP
proxy on a different port. Both registry cases must pass, and the proxy must
have seen them. What none of this proves is a three-node laptop run end to end;
that's the next V02 soak's job.

It was. The soak on candidate 1117dbb finally injected the node-kill: the
three replicas ran, the target went quiet, the survivors picked up its
replica. Then the case failed anyway, twice in five cycles, with a reason
that should have been impossible by now:

```text
owned fault cleanup failed: 2: API error (status 404):
target node rb-3fd6f1a419a3-2 is not alive or is unknown
```

That's the very message `KnownMembers` was meant to retire. The table's doc
comment promised "alive, suspect or dead". But Bun fills it from the gossip
membership watch, and gossip publishes `MembershipTable::snapshot()`, which is
`active_members()`: everything that isn't *down*. Dead counts as down. So a
node-killed peer sits in the table while it's suspect, and disappears from it
at the exact moment it's declared dead. And the case clears its fault only
after the survivors have rescheduled the replica, which the scheduler does
only once the node is dead. The fallback covered a window the case never
reached. The unit test hadn't noticed because it built the known table by
hand, with the dead node in it.

The cost was bigger than one failed case. The fault stayed in force until it
expired, and a chaos case sets expiry to its own timeout plus a 30-second
margin: 630 seconds. In the first cycle the node was still dead when the
soak's 300-second settle gave up (21:02:59 BST, six minutes after the kill)
and when the heavy check found it missing, along with the pinned
`soak-writer` it should have been running. Only the soak's next graceful stop
brought it back, by restarting Bun, which forgets in-memory faults. In the
fifth cycle the next fault's settle took 223 seconds instead of 18, ending
seconds after the 630-second expiry.

We could have made gossip publish dead members too. Half the cluster reads
that watch, though (the scheduler, the council, the upgrade orchestrator,
Pickle), and they all rely on "published" meaning "worth talking to". The
question here is narrower: where did this node last say it lives? That's
memory, and the table can keep it:

```rust
pub async fn refresh(&self, current: Vec<NodeMembershipInfo>) {
    let mut table = self.0.write().await;
    let remembered: Vec<_> = table
        .drain(..)
        .filter(|old| !current.iter().any(|member| member.node_id == old.node_id))
        .collect();
    *table = current;
    table.extend(remembered);
}
```

`drain(..)` empties the vector in place and hands its elements over one at a
time *by value*, so we can keep some of them without cloning. The `..` is a
range with no ends, meaning "all of it". `filter` keeps the members that
`current` doesn't mention (`any` stops at the first match), `*table = current`
moves the new list in, and `extend` appends the remembered ones behind it. A
member that comes back simply appears in `current` again and its fresh address
wins. A member that has really gone stays listed and fails to connect, which
is the honest answer for a reversal aimed at it.

Two tests pin it down. In `bun::api`,
`a_node_fault_clear_reaches_a_member_gossip_has_declared_dead` drops a node
from the live table *and* refreshes the known table without it, as gossip
does, then clears its fault through another node. Before the fix it failed
with the soak's own 404. The cluster test
`a_killed_worker_has_its_replica_rescheduled_on_the_survivors` now carries on
where it used to stop: it waits until the router node's gossip no longer
publishes the target, clears the fault through the router, and waits for
every survivor to see the target alive again. Against the old table it failed
with the same 404; with the new one the whole test, cluster start to rejoin, takes
about twenty seconds. The test harness now attaches a `KnownMembers` fed
from gossip the way Bun does, so that path is no longer something only a
laptop cluster exercises.

CI then found the next link in the chain on its first run. The clear reached
the dead node, the node reversed the fault, and then answered 504:

```text
fault 1 is reversed on this node, but the cluster has not yet released its
reservation; retry the clear before injecting again
```

A node fault holds a cluster-wide reservation (one experiment at a time), and
the leader releases it only once it sees the healed node alive again. The
node waits 4 s for that before answering; on a busy CI runner, gossip took
longer. The message says "retry", and a retry is safe: the node keeps the
reservation's sequence number until the leader fences it, so asking again just
waits again. But nothing retried. Not the test, and not the two real clients
either, `relish fault clear` and the chaos cleanup, which would have reported
the case as failed with a perfectly healthy cluster. So the retry went into
`BunClient::clear_fault` itself, where every caller gets it:

```rust
loop {
    match self.clear_fault_once(id, node, acknowledged).await {
        Err(RelishError::ApiError { status: 504, .. })
            if tokio::time::Instant::now() + FAULT_CLEAR_RETRY_PAUSE < deadline =>
        {
            tokio::time::sleep(FAULT_CLEAR_RETRY_PAUSE).await;
        }
        result => return result,
    }
}
```

The first arm is a *match guard*: the pattern matches only a 504, and the
`if` after it adds a condition the pattern can't express, here "and there's
still time for another go". Anything else, success included, falls through to
`result => return result`, which binds the whole value to a name and hands it
back unchanged. The budget is 30 seconds, after which the caller sees the 504
it would have seen before.

The next candidate, 77f366b, failed all three volume cases with a 404 that
looked like a product bug:

```text
exec in vol-persist failed: API error (status 404):
{"error":"app \"vol-persist\" not found in namespace \"rbtest-…-09\""}
```

Nothing between the two candidates touched exec, the scheduler or the
volume cases. The cases had always sent their exec to the entry node, and
the entry node only execs into instances it runs itself. Every earlier pass
was placement luck: the soak pins its own volume apps to nodes 2 and 3, so a
fresh one-replica app usually landed on node 1. `relish exec` already finds
the node running the app, and so did the other catalogue cases, through
`TestContext::exec_in_workload`. The volume cases were the last to call
`ctx.client.exec` directly. They now go through the same helper, and a unit
test serves a fake entry node that answers exec with the real 404 while the
app runs on a peer behind its relay. It failed with the soak's message before
the change.

They weren't the last. The firewall cases check a caller with a `wget` run
inside it, and that probe still went through `from.client.exec`, straight to
the entry node. It hid longer because of where the callers land. Bin-packing
is worth half of a node's score, so a fresh one-replica app goes to the
fullest node, and the soak always talks to node 1. Early in the 0.3.6
rehearsal node 1 was the fullest, with 23 running instances to node 2's 10.
The faults then moved the soak's own apps around, and nothing moves them back:
by the third pulse node 2 was the fullest (24, against node 1's 9), and by the
fourth, node 3 (26). From then on every pulse put its callers away from the
entry node, and all four firewall cases that probe through it failed the same
way ([#2755](https://github.com/reliaburger/reliaburger/issues/2755)):

```text
exec in rbtest-…-06-peer/fw-allowed failed: API error (status 404):
{"error":"app \"fw-allowed\" not found in namespace \"rbtest-…-06-peer\""}
```

(A note from 9 December 2026: that packing is no longer the default. 0.3.6
places a new app on the emptiest node and lets an app opt into packing with
`strategy = "pack"`, after a benchmark against k3s found the same pile-up on
one node ([#2859](https://github.com/reliaburger/reliaburger/issues/2859);
chapter 2 has the story). Callers now land on any node; the
fix below never depended on where.)

It looked like read-your-writes: the wait for `fw-allowed` had seen it
running cluster-wide 210 ms earlier, and then a node claimed not to know it.
But the wait reads every node's `/v1/status`, and the exec asked one. The
same-namespace case's captured state settles it: its caller, `fw-neighbour`,
was running on node 2, and the exec went to node 1. No spec was lagging. The
node answered truthfully about itself, in words that sound like they're about
the cluster.

So the words changed too
([#2764](https://github.com/reliaburger/reliaburger/issues/2764)). The agent's
lookup now returns `BunError::NotRunningHere` instead of `AppNotFound`, and the
API, which knows the node's name and holds the council's copy of the desired
state, finishes the sentence:

```text
no running instance of app "fw-allowed" in namespace "rbtest-…-06-peer" on node "node-1"; it's placed on node-2 (relish exec finds the node for you)
```

An app placed on this node that isn't running says so, and so does one
`relish stop` stopped. The placements come from the node's own replica (`read_desired`, which
borrows the state rather than cloning it), so the 404 costs no extra round
trip. They're the desired state, not a census of running processes, so the
message says "placed", not "runs". The status stays `404`, which keeps the
agent envelope's `error.code` at `not_found`. One Rust detail made the
variant cheap to add: `thiserror`'s `#[error("{}", no_running_instance(...))]`
takes any expression after the format string, with a leading dot
(`.app_name`) naming the variant's own fields, so the plain message and the API's longer one share a
function instead of two copies of a format string.

The probe now asks `TestContext::node_running` for the node that runs the
caller and execs there with `exec_on_node`, the same bounded exec
`exec_in_workload` uses. The cross-node case, which picks its caller's node on
purpose, passes that node in. A unit test like the volume one serves an entry
node that runs nothing, and checks the probe reaches the caller behind the
relay. And because "the last one" turned out not to be, there's a blunter
check too: a test in the catalogue module reads each case file's source with
`include_str!` and fails if any of it calls `.client.exec(`. Like the route
scan in [Chapter 10](10-locking-it-down.md), it reads text, not types, so it
only catches the spelling we know about. That's the one we keep writing.

With the probe on the right node, the 8 h final for the next candidate showed
what it had hidden. The same-namespace case failed with "an app in the
target's namespace was blocked by allow_from", and failure 12 had the listed
caller "could not reach the target". Both printed `wget: can't connect to
remote host (…): Connection refused`. That isn't the firewall. The connect
hook in `ebpf/onion_connect.bpf.c` answers a policy refusal with EPERM
("Operation not permitted") and a VIP with no healthy backend routed yet with
ECONNREFUSED (#2570). The case waited until the entry node's `resolve` called
the target healthy, then probed once, 0.6 s later, while the caller's node
was still installing the route
([#2886](https://github.com/reliaburger/reliaburger/issues/2886)).

BusyBox `wget` exits 1 for every failure, so the probe can't read its exit
status. It reads the message instead: the errno's text follows `can't connect
to remote host (VIP):`. `Outcome::of` sorts a probe's output into `Reached`,
`Denied` (EPERM), `Refused` (ECONNREFUSED) and `Other`, and every probe now
goes through `probe_until` with what it expects. A probe that expects to
reach the target retries anything else until the case's deadline, denials
included, because the hook also denies a namespaced caller a VIP its node
hasn't heard of yet. A probe that expects a denial passes only on EPERM, and
stops early only if it reaches the target. A refusal that lasts until the
deadline fails with "was never denied with EPERM, so the firewall wasn't
tested", and every failure message names the outcome it saw. Unit tests feed
the classifier BusyBox's words for each errno and serve canned exec answers
to check the retries.

Reading the restart case closely turned up a second problem. Since stop
became asynchronous, `stop` returns while the instance is still `stopping`.
The case redeployed straight away, which Bun refuses for a workload that's
still stopping, and if the redeploy had got through, the "running" instance it
waited for could have been the old one (the replacement reuses its id), so
the marker check would have passed without a restart at all. It now waits
until every instance is `stopped` or `failed` before redeploying.

With the exec going to the right node, the next candidate's fast tier failed
the restart case for real: the marker was gone. The case was right and the
product was wrong. A stopped app forgot which node held its volume, so the
redeploy could start it on another node with an empty one. Chapter 7 has the
fix.

The candidate after that, 0eb6071, failed the dead-worker case again, and the
504 was back with different words:

```text
owned fault cleanup failed: 2: API error (status 504):
node fault reversal request to rb-…-2 timed out
```

This time it wasn't the reservation. That message comes from the entry node,
which gives the owning node five seconds to answer a forwarded clear. Node 2
did reverse the fault (its journal says so at 21:15:12 BST), but it never
answered anyone in time again: seven minutes later `relish wtf` still reported
"rb-…-2 did not answer", and every agent query to it timed out. Its journal
showed why. The fault had killed all six of its containers, so every replica
was a pending restart, and every restart was stuck waiting for the cluster to
confirm its old endpoint was withdrawn. Each health tick walked all six, and
each one spent about 400 ms on runtime cleanup it couldn't finish yet. A tick
took two and a half seconds, and the tick interval is one.

The agent loop is one `tokio::select!` over the command channel, a few other
queues and that one-second tick. By default `select!` polls its branches in a
random order, which is fair when every branch is cheap. Here the tick was
always due, because ticks that fall behind fire at once, so every queued
command had to win a coin toss against a two-and-a-half-second tick, and lost
about half the time. The fault clear, the leader's fence and, worst of all,
the consumer-view update that would have let the restarts finish all queued
behind ticks and timed out. The node had talked itself into a corner: the
restarts kept the loop busy, and the busy loop kept the restarts from ever
finishing.

The fix is one word:

```rust
tokio::select! {
    biased;
    _ = self.shutdown.cancelled() => { /* ... */ }
    Some(req) = Self::recv_snapshot(&mut self.cluster) => { /* ... */ }
    Some(cmd) = self.command_rx.recv() => { /* ... */ }
    // stop completions, deploy operations ...
    _ = health_interval.tick() => { /* the periodic work */ }
}
```

`biased;` is a directive to the macro, not a branch: it tells `select!` to
poll the branches top to bottom every time. Shutdown wins over everything, a
waiting command over any background work, and the tick runs only when nothing
else is waiting. A command now waits for at most the tick already running.
The obvious risk is starvation, a branch near the top that's always ready and
never lets the tick run. Commands are requests with replies, so each caller
waits for its answer before sending the next; nothing floods the channel.

The test builds exactly that node: three replicas in pending restart, a mock
runtime that takes 400 ms to fail each cleanup, so every tick lasts 1.2 s. It
waits for a tick to start, queues eight status commands, and counts the
cleanups that run before all eight are answered. At most the rest of the
running tick is allowed. Before `biased;` it counted 57, nineteen whole ticks
for eight commands, and took 23 s; now it takes about three.

The same failure also showed a budget that didn't add up. The owning node's
clear handler waited for its agent without any deadline, then waited up to
4 s for the reservation release, while the forwarder gave it 5 s in total.
Any agent delay over a second meant the forwarder's timeout, not the owning
node's own answer. Both numbers now come from one constant:

```rust
const NODE_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const NODE_FAULT_CLEAR_BUDGET: Duration =
    NODE_REQUEST_TIMEOUT.saturating_sub(Duration::from_secs(1));
```

`saturating_sub` is a `const fn`, so the compiler works out the budget and a
change to the forwarding timeout carries the clear's budget with it. The
handler sets one deadline on arrival, and both waits share it:

```rust
let deadline = tokio::time::Instant::now() + NODE_FAULT_CLEAR_BUDGET;
let Ok(cleared) = tokio::time::timeout_at(deadline, cleared).await else {
    return (StatusCode::GATEWAY_TIMEOUT, /* "...; retry the clear" */)
        .into_response();
};
```

`let ... else` is a refutable `let`: if the pattern (`Ok(cleared)`) matches,
the binding lives on in the rest of the function; if it doesn't, the `else`
block runs, and it must leave the function (`return`, `break` or a panic).
It's the early-return guard from Go, minus the separate `if err != nil`. A
busy agent now gets the client a 504 that says "retry", which `clear_fault`
already retries, and the clear that was queued still runs. The API test
stalls the agent completely and checks that the clear answers inside
`NODE_REQUEST_TIMEOUT`. Before, it never answered at all.

The budget holds only if every wait in the handler sits under that one
deadline. In 0.3.6 a clear learned to clear the fault's copies on the other
nodes too ([#2876](https://github.com/reliaburger/reliaburger/issues/2876)).
To find them, it first asks the agent which injection the fault belongs to.
One draft asked before the deadline started, and waited for the answer with
no limit. The same test caught it at once ("the clear never answered"), and
the failure got filed as a flake on a loaded host
([#2902](https://github.com/reliaburger/reliaburger/issues/2902)). It
wasn't one. The test runs with `start_paused = true`, so Tokio's clock moves
only when every task is waiting, and then it jumps straight to the next
timer. Host load can't stretch a paused clock: the unbounded lookup failed
every run, and the bounded one passes every run. The lookup now waits under
the same deadline, with `tokio::time::timeout_at(deadline, ...)`, and the
test checks the elapsed time against `NODE_FAULT_CLEAR_BUDGET` itself rather
than the forwarder's looser 5 s. Any work outside the budget fails it.

Was it the new connection timeouts in 0eb6071? No. The forwarded clear
reached node 2 and ran there; the request was slow on the far side, not lost
on a dead pooled connection. The earlier candidates were lucky: the loop was
as unfair then, and the case passes whenever the coin tosses go its way.

### An exec that ate the case

A 0.3.0 soak pulse failed `deploy_from_cluster_registry` with nothing but
"case exceeded its deadline" after 300 s ([#2128](https://github.com/reliaburger/reliaburger/issues/2128)).
The app had been committed, Bun answered status reads within 5 s, and the
reason carried no note from a wait that was still polling. What was left
was the step after them: a `busybox wget` run inside the container through
`exec_in_workload`. Forty attempts to reproduce it passed, so we still don't
know that the exec hung. We do know that if it had, nobody could have said
so, because every layer an exec crosses allowed exactly 300 s: the `relish`
client, the agent, Bun's wait on the process owner's socket, and the owner's
own deadline. The case's budget was 300 s too. A wedged exec spent all of
it, and whichever timer fired first threw away the others' explanations.

Two timeouts that are equal aren't nested; they race. The fix gives each
layer a different length, in the order the error should come out:

| Layer | Limit | Why that length |
|-------|-------|-----------------|
| agent (`exec_deadline.rs`) | the request's `timeout_seconds`, at most 300 s | the one that answers `504` naming the app |
| Bun's owner-socket wait | 310 s | a backstop in the same future; mustn't beat the agent |
| the exec owner | 320 s | retires a command whose caller stopped asking |
| `relish` client | requested + 30 s (330 s by default) | hears the agent's answer instead of timing out blind |

`relish exec` sends no timeout, so a person waiting on a long command keeps
the five minutes they always had. The test kit asks for less. It waits at
most 60 s, never past a second before the case's own deadline, and asks the
agent for 5 s less than that, so the agent's `504` arrives while the test kit
is still listening:

```rust
let wait = WORKLOAD_EXEC_BOUND.min(
    self.deadline
        .remaining()
        .saturating_sub(EXEC_DEADLINE_RESERVE),
);
let asked = wait
    .saturating_sub(EXEC_ANSWER_MARGIN)
    .max(Duration::from_secs(1));
```

`saturating_sub` stops at zero instead of wrapping round or panicking, as
`Duration` subtraction would with plain `-` when the right side is larger.
Either way the case fails with `inspect workload contents: exec in
rbtest-…/registry-web timed out on node rb-…-1`, followed by the agent's
answer or "no answer within 60 s", with most of its budget unspent. If the
wedge happens again, that line confirms or rules out the exec reading.

One layer sits outside the table. When the test kit can't reach a peer
directly it goes through the entry node's relay, and the relay gives any
forwarded request 30 s. A relayed exec that wedges gets the relay's `504`,
"node … did not answer within 30s", under the same heading. That's still a
named timeout, so we left the relay alone.

The request field is optional, `#[serde(default)] timeout_seconds:
Option<u64>`, and the handler holds it between 1 s and the cap, so a caller
can't ask an agent to keep a command running for a day. Old clients send no
field and get the cap, so nothing about the cluster's wire format changed and
`CURRENT` keeps its numbers.

The tests check each piece. `a_hanging_exec_fails_with_a_named_timeout` runs
`run_exec_within` on a future that never finishes, under Tokio's paused clock,
and checks the error names the app and fires at exactly 60 s;
`exec_deadlines_nest_inside_the_clients_wait` checks the table's order, so a
later edit to one constant can't make two layers race again. In the test kit,
`a_wedged_exec_fails_naming_the_app_node_and_timeout` serves a node whose exec
never answers and a case with 3 s left, and checks the named error comes back
before the case deadline; `an_exec_the_agent_timed_out_names_the_app_and_node`
answers `504` and checks the timeout the test kit asked for. All four failed
before the change: the first two because every layer was 300 s, the test kit
pair because the case deadline fired first with nothing to say.

### What the port forwarder saw

The bounded exec makes the next occurrence say where it was. We went back
to the first one anyway, because one witness had been there all along. The
soak keeps each VM's Lima host-agent log, and at debug level that log
records every forwarded TCP connection as it closes. It writes "closing
write" first when the client on the Mac hangs up, and "closing read" first
when Bun inside the VM does.

The pulse's connections to node 1's API port tell the story. The ones the
test kit had pooled and finished with closed from the Bun side 75 to 120 s
after their last use: that's the `request_head` idle limit, doing its job.
One, opened at 04:17:20 as the pulse started, stayed open until 04:22:43,
the case's deadline to the second, and the Mac's side closed it. So a
request was in flight on it for minutes. Bun had the whole request head,
or its 75 s head timer would have closed the connection first, and Bun
never answered.

That rules out more than it rules in:

- **Not the test kit's wait.** It would have left its note.
- **Not a lost connection in the forwarder.** Bun held its end open.
- **Not the apply.** A later apply through node 1 committed and its case
  passed at 04:18:08.
- **Not the instance's lifecycle lock or its runtime claim.** The teardown
  had to stop this same container, confirm it had exited and release its
  address, and node 1 logged that last step at 04:22:55, twelve seconds
  after the deadline. A queue in front of the exec 270 s long would have
  held the stop too.

What's left is `POST /v1/exec` itself, past the point where it takes those
locks: the process owner running `runc exec`, `runc init` and `busybox wget`
through an exec helper, all of which the teardown's kill released. There is
a less likely reading too. If the forwarder delivered the request head but
sat on the body, Bun would wait for the body for ever, because nothing in
Hyper bounds a request body that stops arriving. The 504 and "no answer"
messages tell those two apart.

They don't say what the exec helper was doing, though, so Bun now writes
that down. When an exec has had no answer from its owner for 30 s, Bun logs
every exec helper under that owner: its phase, its command, and on Linux
each process under it with its scheduler state and the kernel function it
sleeps in, read from `/proc/<pid>/stat` and `/proc/<pid>/wchan`. A line
looks something like this (shortened by hand):

```text
bun: exec through owner command-3f… has had no answer for 30 s:
exec-Xk2b: running `runc --root … exec -- … /bin/busybox wget …` (gate handed over):
pid 4121 (runc) S do_wait, pid 4127 (runc:[2:INIT]) S pipe_read
```

The wait that does this is a small generic function:

```rust
async fn report_if_slow<T, R>(
    work: impl std::future::Future<Output = T>,
    after: Duration,
    report: impl FnOnce() -> R,
) -> T
where
    R: std::future::Future<Output = ()>,
{
    tokio::pin!(work);
    tokio::select! {
        output = &mut work => return output,
        () = tokio::time::sleep(after) => {}
    }
    let report = report();
    tokio::pin!(report);
    let mut reporting = true;
    loop {
        tokio::select! {
            output = &mut work => return output,
            () = &mut report, if reporting => reporting = false,
        }
    }
}
```

`select!` polls several futures and runs the branch of whichever finishes
first, dropping the rest. That's a problem when the one you want to keep is
in the losing branch, so we poll `&mut work`, a borrow, instead of `work`
itself: the timer's branch wins, and `work` is still there, half done, for
the loop. Borrowing a future to poll it needs it pinned, which is what
`tokio::pin!` does. It fixes the future at one place on the stack, because a
future that's been polled may hold pointers into itself and mustn't move.
The `if reporting` guard switches a branch off once its future has
finished, as polling a finished future again would panic. The report reads
procfs and the helpers' records off the runtime, on a blocking thread, and
the answer never waits for it: an exec stuck on a slow disk shouldn't be
held up by a report stuck on the same disk.

The tests run under Tokio's paused clock. An exec answered at 15 s is never
reported; one answered at 90 s is reported exactly once, at 30 s, and still
answered; and a report that never finishes doesn't delay an answer at 31 s.
`a_report_names_each_helper_its_phase_command_and_process` writes helper
records the way `Execution::launch` does, around a real `sleep`, and checks
the line names the phase, the command and, on Linux, `(sleep) S`; a second
Linux test checks it follows a shell's child as well, since `runc exec` runs
its command as a grandchild. We still can't make an exec wedge on purpose,
so the exec reading stays a reading until the next one tells us where.

### The zombie under runc

The next one did tell us. Four soaks in December logged this line, each
with a different command ([#2881](https://github.com/reliaburger/reliaburger/issues/2881)):

```text
exec-w6MlrT: running `runc … exec -- … sh -c wget …` (gate handed over):
pid 43601 (runc) S futex_do_wait, pid 43756 (sh) Z
```

`Z` is a zombie: a process that has exited and waits for its parent to
collect its exit status. The command had finished. Its parent, `runc exec`,
just never collected it, so it never returned either, and 30 s later the
node relay told `relish test` that the *node* hadn't answered.

`runc exec` reaps its command when `SIGCHLD` arrives. Since 1.3.0 runc
registers for its signals on a background goroutine, to save a few
milliseconds of start-up, and a command that exits before that registration
lands loses its `SIGCHLD` for good. runc then waits for a signal that has
already come and gone ([runc#5208](https://github.com/opencontainers/runc/issues/5208),
fixed in 1.3.6 and 1.4.2). Ubuntu 24.04 ships runc 1.3.4, and a command
that answers in a millisecond, `redis-cli` or `wget` against a closed port,
is the one that wins the race. That's why it was about one exec in
thousands, and why it never happened on demand.

We can't fix runc, and we shouldn't make every node install its own. What
the exec helper can do is notice. It's runc's parent, so it can list runc's
children in `/proc/<pid>/task/*/children`, and a direct child that's still a
zombie two seconds later is a missed exit, since runc reaps at once when it
hears. The kernel even keeps the zombie's wait status in field 52 of
`/proc/<pid>/stat`, so the helper knows how the command ended without being
its parent. It kills runc and records that status instead of runc's own
death by `SIGKILL`. The output was already through: runc's copying runs
apart from its signal loop. The helper only does this when its command is
a foreground `runc exec`, since any other program may leave a child
unreaped on purpose. While it watches, it looks every 250 ms, because the
command's exit wakes runc, not the helper.

The relay got a better message too. An exec's node answers once the
command ends, so a relayed exec that runs out of time now says "exec in
peer__fw-second-0 on node rb-3 didn't finish within 30 s", not that the
node didn't answer.

`an_exec_whose_runc_misses_the_commands_exit_answers_with_that_exit` stands
in a shell script called `runc` that never reaps: it backgrounds a command
that exits with 3 and then becomes `sleep 60`, which never calls `wait`.
The exec answers in a few seconds with exit 3 and the command's output.
`runc_exec_of_commands_that_exit_at_once_never_hangs` (`make test-linux`)
runs `true` and `sh -c 'exit 0'` 200 times through real runc, each bounded
well under the relay's 30 s.

### Saying so

A workaround nobody can see is a workaround nobody upgrades away from. The
helper did print a line when it killed runc, but it printed it into its own
`owner.log`, and that file lives in the helper's directory, which the
workload's owner deletes the moment the exec has answered. So the line went
the same way as the zombie. We wanted three things instead
([#2897](https://github.com/reliaburger/reliaburger/issues/2897)): a line in
Bun's log each time it happens, a note when a node starts on a runc that
does it, and a word from `relish wtf`.

The per-exec line goes the long way round. When the helper kills runc it
also drops an empty `runc-missed-exit` file next to its log. The owner
looks for it as it retires the helper, and adds `"runc_missed_exit": true`
to the exec's answer. Bun reads that answer anyway, so it's Bun that logs
"runc missed the exit of an exec in default__redis-0" through `diag!`, its
non-blocking `eprintln!`. Now `journalctl` shows how often it fires, and a
fleet that never prints it can stop worrying.

Knowing the version needed nothing new on the node. Bun already runs
`runc --version` once at start-up for `/v1/capabilities`; it now also hands
that first line out on `/v1/version`, and logs a note if the version falls
in the bad range. `src/grill/runc_version.rs` is plain parsing, so `relish`
on a Mac runs it too:

```rust
pub fn misses_fast_exec_exits(self) -> bool {
    match (self.major, self.minor) {
        (1, 3) => self.patch <= 5,
        (1, 4) => self.patch <= 1,
        _ => false,
    }
}
```

Matching on a tuple lets the code read like the release notes: 1.3 up to
.5, 1.4 up to .1, nothing else. The parser keeps only the leading digits of
the patch number, so Ubuntu's `1.3.4-0ubuntu1~24.04.1` and Debian's
`1.3.3+ds1-2ubuntu1` both come out as plain releases. Anything that doesn't
start with `runc version` is `None`, and `None` never warns.

`relish wtf` puts it on an OK row, not a warning. That's deliberate. A
warning means "something needs fixing", and here nothing does: every exec
still answers, with the right exit code, two seconds late at worst. A
warning would also fire on every Ubuntu 24.04 cluster until Canonical ships
1.3.6, and a check that's always red teaches people to skip it. So the row
reads "node-1, node-2: runc 1.3.4 can miss a fast exec's exit (runc#5208,
…); Reliaburger works around it; upgrade to runc 1.3.6 or 1.4.2 (or later)
when your distro ships it", and a node on a fixed runc, or none, adds
nothing at all.

The appliance doesn't escape either. It installs Ubuntu 26.04's `runc`,
which comes from the `runc-app` source at 1.4.0 as we write this, one of
the affected releases. We could build runc ourselves, but then the
appliance would carry a binary nobody patches for us, which is worse than a
known race we already handle. It takes the fix when Ubuntu does.

`only_1_3_0_to_1_3_5_and_1_4_0_to_1_4_1_miss_fast_exec_exits` pins both
edges of both ranges, and `parses_real_runc_version_output` reads upstream's
and Ubuntu's `runc --version` for 1.1.12, 1.3.4, 1.3.6, 1.4.1 and 1.4.2.
`an_answer_says_when_runc_missed_the_commands_exit` and
`a_missed_exit_in_an_exec_answer_is_logged` cover the two ends of the
marker, and `a_runc_that_misses_fast_exec_exits_is_noted_on_an_ok_row`
checks the `wtf` row word for word.

### The first round of a wait

For 0.3.4 we went over #2128 once more, this time asking whether the image
work had fixed it by accident. That release streams layers to disk, locks
each image generation on its own instead of the whole node, and queues
registry writers. A slow-fsync fault is exactly what makes a node-wide unpack
lock and its `syncfs` hurt, so it was worth asking. The answer is no, and
the reason is the same note we leaned on above. An instance stuck pulling or
unpacking shows up in `/v1/status` as `pending` or `preparing`, and Bun
answers that read within 5 s however busy its agent is. The wait would have
polled again and again and left a note saying so. There was no note, so the
case was past the pull, or stuck before the first poll came back.

That second half is where the earlier write-up was too generous. "The status
polls were bounded at 5 s each" was true of the server's own reads, not of
the test kit's requests. `nodes()` and `status()` used the `relish` client's
300 s request timeout, the same length as the case. A wait writes its note
after a round of reads finishes, so a first round that never finished left no
note either. The forwarder's one held request fits that reading as well as
it fits the exec. It's still a bug either way: one request that never answers,
on one pooled connection, could spend the whole case on a question that the
next request would have answered in milliseconds.

So each round of a wait's reads now gets a bound of its own:

```rust
async fn poll_round<T, F>(&self, round: F) -> Result<T, String>
where
    F: std::future::Future<Output = Result<T, String>>,
{
    let bound = POLL_ROUND_BOUND.min(self.deadline.remaining() / 4);
    tokio::time::timeout(bound, round)
        .await
        .unwrap_or_else(|_| {
            Err(format!(
                "a status read did not answer within {} ms",
                bound.as_millis()
            ))
        })
}
```

`POLL_ROUND_BOUND` is 10 s, or a quarter of what the case has left, so a
round that hangs always leaves time for more. `Duration` divides by an
integer with plain `/`. `tokio::time::timeout` gives back `Err(Elapsed)` when
the bound runs out, and `unwrap_or_else` turns that into the same kind of
error a failed read returns, so the wait's loop treats a hung round like any
other failed one: it records the note and asks again. Running out drops the
request's future, and with it the request's connection, so the next round
asks on a fresh one. A hang that was the connection's ends there. A hang that
was Bun's doesn't, but now the case's error reads "waiting for registry-web to
reach 1 running replica(s) cluster-wide; … a status read did not answer within
10000 ms" instead of "case exceeded its deadline". The wait also stops once
its sleep has used up what's left, instead of starting one more round: a
round with no time at all can only report the deadline, and that would
replace the note saying what the last real round saw. `wait_for`, the
single-node wait, takes the same bound.

`a_status_read_that_never_answers_is_retried_within_the_case` serves a node
whose first `/v1/status` never answers and whose second says `running`, and
checks the wait passes inside the case's 8 s. Before the change it ran into
the case deadline. `a_wait_whose_reads_never_answer_says_so` serves a node
list that never answers and checks the wait's own error, with the hung read
in it, comes back before the deadline does.

That leaves no step in `deploy_from_cluster_registry` that can stall without
naming itself: staging, the apply, every round of the wait and the exec each
have a bound shorter than the case and a message of their own. We still
haven't seen why the 0.3.0 pulse stalled, and we've stopped pretending a
fourth reading of the same logs will tell us. A repeat will.

### Busy isn't dead

`biased;` bought fairness for commands, and the final tier of the soak on
ff854cb found who paid for it. During the `relish test` pulse, node 3 logged
`report worker: snapshot collection failed or timed out` every five seconds
from 09:12:08 to 09:13:48 BST, and node 2 did the same in bursts until
09:15:46. After 30 s without a report the leader marked each node stale, the
scheduler called it not ready, and it moved apps off perfectly healthy nodes.
Apps pinned by label had nowhere to go: node 1 logged `cannot place
default/soak-redis: no eligible nodes` every two seconds for 46 s.

The report worker doesn't read agent state itself. Once per interval it sends
the agent loop a snapshot request and gives it two seconds to answer. In the
biased order that request sat *below* the command channel, and the pulse keeps
that channel busy: four test cases polling instance status, the placement
reconciler, deploys and retirements, and every status request asks the runtime
for each instance's pid and exit code. The earlier argument that "each caller
waits for its reply, so nothing floods the channel" holds for one caller. It
doesn't hold for a dozen of them taking turns. The channel was rarely empty,
so the one request that decides whether the node is alive waited behind all
of it, missed its deadline, and was answered later into a closed channel,
which cost another inventory read.

There were two fixes, one at each end of the channel. In the loop, the snapshot
branch moved up to sit straight under shutdown, and a request the worker has
already given up on is dropped unbuilt (`req.response.is_closed()`). A report
arrives once every five seconds and costs a bounded amount of work, so it
can't starve commands. It now waits for at most the one operation already
running.

That operation can still be long. Some of the loop's work awaits other
machines: signing a follower's workload certificate goes to the leader with a
ten-second limit. So the worker no longer treats a slow loop as a dead node. A
report says two things: "I'm alive" and "here's what I run". Only the second
needs the loop. When the loop misses the deadline, the worker re-sends the
last snapshot it *did* answer, stamped with the time it was taken, and reads
readiness straight from the node's `ReadinessTracker`, which never needed the
loop in the first place:

```rust
let (snapshot, observed_wall) = match self.collect_snapshot().await {
    Some(snapshot) => { /* remember it, with both clocks */ }
    None => match self.recent_observation() {
        Some(observed) => (observed.snapshot.clone(), observed.observed_wall),
        None => return, // nothing honest to send
    },
};
```

Is re-sending old state a lie? It tells the leader nothing it didn't already
hold: the aggregator keeps a stale node's last report either way. The only
thing that changes is the verdict. The loop is the only writer of the agent's
state, so while it's stuck nothing it knows has changed either. A loop that
*never* answers again is wedged rather than busy, and a wedged node should
still be fenced. So `recent_observation` only offers a snapshot younger than
four stale windows (two minutes by default). After that the worker goes
quiet and the leader does what it did before.

What it did before changed in 0.2.1 (#702). A stale node used to keep its
fixed replicas for good while losing its daemon copies at once. Now both hold
for `[reporting_tree] stale_node_grace_secs`, five minutes by default, and
then move, so a node whose worker wedged for good doesn't keep its replicas
off the cluster forever, and one that stalls for a minute moves nothing.
Chapter 2 has the details.

`recent_observation` returns `Option<&ObservedSnapshot>`, a reference into the
worker's own field. The `&` means the caller borrows the snapshot rather than
taking it. The report builder consumes its snapshot by value, so the call
site clones it and the cached copy stays put for the next busy interval.

The tests come in two halves. In the agent, twenty `Status` commands queue up
against a mock runtime that takes 100 ms per pid read, about six seconds of
loop work, and a snapshot request must still come back inside the worker's
two seconds. It didn't before. A second test queues three abandoned requests
ahead of a live one with a runtime inventory that always hits its one-second
limit. Before, the live one waited four seconds. In the worker, a test
answers one snapshot and then goes silent: eight intervals later the leader
is still getting the same `web` instance and readiness from the tracker. The
guard rails get tests too. After the two-minute grace the worker sends
nothing, a worker that has never had an answer sends nothing at all, and
neither does one whose agent loop has exited (its end of the channel is
closed, so it's gone, not busy).

### Remembering, with a limit

The `KnownMembers` fix earlier in this chapter had a quiet flaw: it never
forgot anything. Every node that ever joined kept its last address in the
table until Bun restarted. That's fine for a node-killed peer, which is the
whole point. It's less fine for a node that left on purpose, or one the
operator decommissioned last week. Neither holds a fault anyone could clear,
and a relay aimed at them just waits for a connection timeout.

So when should a remembered member go? There are three answers, and the
table needs all of them.

A node that *left* announced it. Gossip marks it `Left`, holds that entry for
a minute so everyone hears, then reaps it. But the refresher couldn't see any
of that. It read the same watch the scheduler reads, and that watch publishes
only members that aren't down. A member that left and a member that died
vanished from it in exactly the same way. Rather than change what that watch
means (the scheduler, the council and Pickle all treat "published" as "worth
talking to"), gossip got a second one. `MembershipTable::roster()` returns
every member, down ones included, until they're reaped, and
`MustardNode::set_roster_watch` publishes it next to the old view. The
refresher reads the roster. A `Left` entry was forgotten on sight.

That last rule didn't survive the Wyse lab. We rebooted one of three council
voters with Ctrl+Alt+Del, and `relish nodes` went straight from three rows to
two. A clean shutdown runs gossip's graceful leave, so the node was `Left`,
and the table forgot it. Yet `relish council status` still listed it as a
voter, still counted towards the quorum, and it came back two minutes later.
Pulling the cord on another voter had shown it as `dead`, which is the more
violent event and got the more honest answer. Leaving tells you the node
meant to go. It doesn't tell you it's gone for good.

So a `Left` member now stays in the table like a dead one, with the same
24-hour limit, and keeps its `Left` state when gossip reaps it, where a
reaped dead member stays `Dead`. `relish nodes` shows it as `left` with its
council seat, and `relish status` counts it on the nodes line (`1 left`)
without calling the cluster degraded. It drops off when it comes back, when
its identity is retired, or when a day passes. Retirement is the real "gone
for good", and the operator says so with `relish decommission-node`.

A node the operator *retired* is gone for good: its identity is on the CRL,
and Chapter 4's mTLS verifiers already refuse it. Every node keeps a
`CrlHandle` fresh from Raft, so the refresher asks it for
`retired_node_ids()` and drops those too.

Everything else gets a time limit, and the question is how long. The only
reason to keep a dead node's address is to clear a fault on it. A fault can
only be injected into a live node, and Smoker clamps every fault to 24 hours
(`MAX_FAULT_DURATION_NS`). So a node that nobody has heard from in 24 hours
can't be holding a fault anyone could still clear. That's the bound:

```rust
pub const KNOWN_MEMBER_RETENTION: std::time::Duration =
    std::time::Duration::from_nanos(crate::smoker::types::MAX_FAULT_DURATION_NS);
```

We could have typed `from_secs(24 * 3600)` and been right today. Deriving it
from Smoker's ceiling says *why* it's 24 hours, and if someone ever raises
that ceiling, the table follows. `from_nanos` is a `const fn`, which is what
lets it appear in a `const` at all: Rust evaluates constants at compile time,
so only functions marked `const fn` can be called there.

The clock the table measures from is "last heard alive or suspect", not "last
seen in the roster". A dead member sits in the roster for another minute
before gossip reaps it, and restarting the clock on every one of those
refreshes would quietly stretch the limit. Each entry carries a `last_heard:
Instant`, and `refresh` takes `now` as a parameter instead of calling
`Instant::now()` itself. That makes the 24-hour tests instant: they pass
`start + KNOWN_MEMBER_RETENTION` and one second past it, and check that the
entry survives the first and not the second. The comparison uses
`now.saturating_duration_since(last_heard)`, which returns zero rather than
panicking if the two instants arrive out of order.

One catch: a reaped member has already left the roster, so nothing gossip
publishes will ever change when its 24 hours run out, or when it's retired.
The refresher used to wake only on a new roster or directory. It now also
ticks once a minute, which is plenty for a one-day limit.

Five tests cover it: a dead member survives being reaped (the #244
behaviour), a returning member's new address replaces the old one, a `Left`
member is forgotten and doesn't come back as dead once gossip reaps it, a
retired one is forgotten whether gossip still lists it or not, and the
retention boundary itself. In gossip,
`roster_watch_reports_down_members_the_active_watch_drops` checks that the
old watch still hides Dead and Left members while the roster shows them, and
that both views lose them once they're reaped.

The same table fixed a smaller annoyance. `relish nodes` listed gossip's live
view, so a node that died didn't show up as `dead`. It just wasn't there, and
you had to notice the gap. The watch that hid it can't change, for the same
reason as before, but the known table already holds exactly the rows we
wanted. So `nodes_handler` asks it for its `down()` members and passes them
to the agent inside the `Nodes` command. The agent lists its live members
first, then any down member gossip doesn't list any more. It gives both the
same council and leader check against Raft, because a dead voter is still a
voter, and an operator staring at a dead node wants to know that first.

Handing the rows to the agent instead of appending them in the handler is
deliberate: the agent is where the Raft metrics live, so that's where the
council flags get decided, once, for every row. The destructuring in its
loop is worth a second look:

```rust
(node.is_council, node.is_leader) = roles(&node.node_id, false, false);
```

That's a *destructuring assignment*: a tuple pattern on the left of a plain
`=`, assigning both fields at once. Rust has had it since 1.59; before that
you needed a `let` and two more lines.

Showing dead nodes also meant finding who relied on them being hidden. Three
callers did. `relish upgrade` builds its rollout from the listing and would
have tried to upgrade a dead node (and refused the whole plan if it had no
address). The test harness's node inventory would have tried to inspect one.
Its route detection would have spent two timeouts probing one. Each now
skips members for which `NodeStatus::is_down()` is true, which keeps their
old behaviour exactly, and each has a test with a dead member in the listing.

### Everyone below the line

Moving the snapshot request up fixed the one branch we'd caught starving. It
didn't fix the order. Candidate 11's final tier showed what else lived under
the command channel.

At 19:49 UTC the harness SIGKILLed the leader's Bun on node 1. That restart
hung for eleven minutes (the capture-file replay from Chapter 6), and while
node 1 was gone the leader moved its soak apps elsewhere. Node 3 ended up
running ten of the fourteen. Nothing moved them back; nothing had to. Then
every `relish test` pulse for the next two hours failed the same way: eight of
fifteen cases timed out "still waiting for identity-app to reach 1 running
replica(s) cluster-wide; last saw 0 instance(s)". The apply had committed. The
leader had placed the apps. No instance ever appeared.

The placement part is ordinary. Our scheduler bin-packed then (it spreads by
default since 0.3.6, #2859), so every test workload went to the fullest node, which was now node 3 (node 2 during one pulse, after
a power-off shuffled things around). Node 3's journal (BST, an hour ahead of
the UTC above) had the rest:

```text
21:34:26 orchestrator: deploy of ing-web/rbtest-…-06 failed (attempt 1),
         retrying in 5s: the deploy did not reach a terminal event within 300s
21:34:28 orchestrator: deploy of ing-listed/rbtest-…-08 failed (attempt 1), …
21:39:40 orchestrator: deploy of vol-b/rbtest-…-10 failed (attempt 1),
         retrying in 5s: the deploy did not reach a terminal event within 300s
```

A deploy runs on its own task, and every step that touches the agent's state
(check the image signature, record the spec, create the instances) goes back to
the loop as a `DeployOp` and waits for the reply. Those ops sat below the
command channel in the `biased;` order. Four cases polled every node's status
without a pause, node 3 read the runtime of ten instances for each answer, and
the channel was never empty. Status kept answering, so the cases saw "0
instances" rather than an error, while the deploy's first step waited all 300 s
for a turn that never came. The tell is in the timestamps: the first wave of
cases hit its deadline and stopped polling at 21:34:22, and two seconds later
the next deploy on the same node had run every step up to publishing its
service. (It then failed for want of the service's cluster address, and the
reconciler retried it; that part is ordinary.) The health tick, at the very
bottom, starved too: during one
pulse `registry-web` did get an instance, and it sat in `health-wait` for the
whole five minutes, because health probes run from the tick.

Why did the pulses before 19:49 pass, and the one after 22:55 (a graceful
restart of the whole cluster put node 1's apps back)? Load. The
earlier pulses took 40 to 110 s per case, which already says the deploy steps
were fighting for turns; they just won often enough. Ten instances on the node
under test tipped them into never winning.

The fix changes the order, not the budget:

```rust
tokio::select! {
    biased;
    _ = self.shutdown.cancelled() => { /* ... */ }
    Some(req) = Self::recv_snapshot(&mut self.cluster) => { /* ... */ }
    Some(outcome) = self.stop_waits.join_next_with_id(),
        if !self.stop_waits.is_empty() => { /* ... */ }
    Some(op) = self.deploy_ops_rx.recv() => { /* ... */ }
    Some(cmd) = self.command_rx.recv() => { /* ... */ }
    _ = health_interval.tick() => { self.run_health_tick().await; }
}
```

The argument for putting a branch above commands is the one we got wrong the
first time, so it's worth spelling out. A branch may sit above another only if
it can't flood. Stop completions come from a `JoinSet` of stops already
started, one each. Every deploy op comes from a deploy task that sends one and
waits for its reply before sending the next, so there are never more of them
waiting than deploys (plus health probes) in flight, and a command waits for at
most that many short steps. Commands are the opposite: any number of API
callers, the reconciler and the reporting paths all send them, and a dozen
polite callers taking turns are a flood.

The tick can't move up like that. It's always due again after a slow round, and
that's exactly what #260 was about. So it gets a floor instead: if no tick has
run for `HEALTH_TICK_STARVATION_BOUND` (five seconds), the loop runs one before
it looks at the queues at all:

```rust
let starved = last_health_tick.elapsed() >= HEALTH_TICK_STARVATION_BOUND;
if starved {
    self.run_health_tick().await;
    last_health_tick = tokio::time::Instant::now();
    health_interval.reset();
} else {
    tokio::select! { /* as above */ }
}
```

`tokio::time::Instant` rather than `std::time::Instant`: the tokio one follows
tokio's clock, so a test that pauses time controls it too. `reset()` pushes the
interval's next tick a full period away, so the forced tick doesn't get a
second, back-to-back run from the interval. Commands still come before a tick
that is merely due; they just can't hold it off for more than five seconds.

Both tests start four callers that ask for status again the moment they get an
answer, against a mock runtime that takes 20 ms per pid read. That's the pulse
in miniature. In the first, a fresh deploy must complete within ten seconds; it
never did before. In the second, a replica dies and must be restarted, which
only the tick does; before, nothing happened for fifteen seconds. The #260 test
still passes: eight queued commands are answered with at most the running
tick's cleanups in between.

### Shorter turns

`biased;`, the re-sent snapshot and the tick's floor make a long turn of the
loop survivable. They don't make it short. Both investigations left a list of turns that could
still run for seconds, and the next release took them one at a time.

The first was the tick from #260 itself. `drive_pending_restarts` walked
*every* pending restart on every tick, and each one that couldn't clean up yet
cost about 400 ms. Three of them made a 1.2 s tick. Thirty would make a
twelve-second one, and a command queued behind it waits all twelve. So the
tick now has a budget:

```rust
const PENDING_RESTART_TICK_BUDGET: Duration = Duration::from_millis(500);

let deadline = tokio::time::Instant::now() + PENDING_RESTART_TICK_BUDGET;
for (index, (id, state)) in retrying.into_iter().enumerate() {
    if index > 0 && tokio::time::Instant::now() >= deadline {
        break;
    }
    self.restart_rotation.cleanup = Some(id.clone());
    // ...
}
```

`enumerate()` pairs each item with its position, like Python's `enumerate`.
The `index > 0` guard means a tick always makes progress on at least one
restart, however slow. A budget on its own would starve somebody, though.
Collect the pending restarts in the same order every tick, stop after two,
and the same two get retried forever while the rest wait. So the agent
remembers the last instance each phase touched, and the next tick starts just
after it:

```rust
fn rotate_after<T>(
    mut items: Vec<T>,
    last: Option<&InstanceId>,
    id: impl Fn(&T) -> &InstanceId,
) -> Vec<T> {
    items.sort_by(|a, b| id(a).0.cmp(&id(b).0));
    if let Some(last) = last {
        let start = items.partition_point(|item| id(item).0 <= last.0);
        items.rotate_left(start);
    }
    items
}
```

`id: impl Fn(&T) -> &InstanceId` takes any closure that can pull an instance
id out of an item, so both phases (which carry different tuples) share one
helper. It's still a generic function, compiled once per closure type, with
no function pointer or boxing involved. `partition_point` is a binary search
on a sorted slice: it returns the index of the first item for which the
predicate is false, here the first id after the one we stopped at.
`rotate_left` then moves everything before that index to the back, in place.
An instance that disappeared since the last tick doesn't matter: the search
finds where it *would* be, and the walk carries on from there.

Two tests pinned it down. One put eight replicas into pending restart, each
spending 400 ms and failing, and checked that a single tick finished well short
of the 3.2 s the old walk took, without trying all eight. The other ran six
ticks over six slow restarts and checked that each got its turn and that no
instance got more than one attempt more than any other. (Both changed again
when the restarts themselves left the loop; see "Three awaits leave the loop"
below.)

The second long turn was the one #270 named: signing a follower's workload
certificate. Only the leader holds the Workload CA, so a follower sends its
CSR over mTLS and waits up to ten seconds for the answer. That wait ran inline
twice over, from the deploy worker's `ProvisionIdentity` request and from the
rotation tick. A slow leader meant ten seconds of nobody else getting an
answer from the node.

We already had the shape of the fix. #237 moved stop waits off the loop by
splitting a stop into the part that must happen on the loop, the part that
only waits, and the part that records the result back on the loop. Signing
splits the same way. The loop generates the CSR (the private key never leaves
the node), then spawns the signing into a `JoinSet`:

```rust
let task = self
    .identity_signing_tasks
    .spawn(async move {
        let result = tokio::time::timeout(WORKLOAD_SIGNING_TIMEOUT, request.sign())
            .await
            .unwrap_or_else(|_| Err("workload signing timed out".to_string()));
        SignedIdentity { spiffe_uri, private_key_der, result }
    })
    .id();
```

`async move` makes the future take ownership of everything it uses: the
`Arc` to the council, a clone of the leader transport, the CSR bytes. That's
what lets it outlive the function that spawned it, and the compiler insists
on it, because `spawn` requires a `'static` future: one that borrows nothing
from the caller's stack. In Go you'd capture the variables and hope nobody
changes them underneath the goroutine. Here the borrow checker won't compile a
future that could see them change.

A new `select!` branch collects finished signings with `join_next_with_id`,
writes the certificate files and records the identity, all on the loop, as
before. It sits next to the stop completions, above commands, and passes the
same test: a signing is only in flight for a provision the loop already
started, at most one per instance, so finished ones can't flood the loop. The deploy worker's reply travels with the signing and is answered
only when it's done, so the worker still waits, just not *on* the loop. Two
details came out of the split. The rotation tick runs every second and a
signing can take ten, so a request for an instance that already has a signing
in flight joins it rather than sending a second CSR. And a signature can now
arrive after its instance has been retired; retirement deleted the identity
directory, so writing the files would recreate it with nobody left to delete
it. The loop checks the instance still exists before it writes anything.

The tests stand up a follower with a "leader" that accepts the TCP connection
and then says nothing. The deploy worker's identity request must return in
under a second, with its reply still pending (it took the full ten before);
the rotation tick likewise. A leader that hangs up at once checks the other
end: two requests for one instance share one signing, and both get answered
when it fails. The last test hands the loop two finished signatures, one for
a live instance and one for a retired one, and checks that only the live one
gets files.

The rotation tick had a hole of its own ([#2533](https://github.com/reliaburger/reliaburger/issues/2533)).
It renewed an identity past its rotation time, and every failed signing was
tried again on the next tick, until the certificate's hour ran out. From then
on the tick saw `Expired`, logged a warning and asked for nothing. A council
outage longer than the certificate's remaining life left the workload's mTLS
broken until the instance restarted, even after the council came back. The
`match` on the rotation state now has one arm that skips, `Valid`; every other
state, expired included, falls through to the same renewal request, and the
expired one still logs its warning. The test lets a certificate expire while
the "leader" hangs up on every CSR, checks that each tick tries again, then
hands the loop a signature and checks the identity is valid again, with no
restart.

The third was status itself. Every `Status` command asks the runtime for each
instance's pid and exit code, and runc answers both under the instance's
lifecycle lock. A create that's pulling a slow image, or a stop waiting out
its grace, holds that lock for seconds, and `get_status` waited on it with no
deadline, one instance after another. One slow instance stalled the answer
for all of them, and the loop with it.

What should status say about an instance the runtime won't talk about yet?
Not nothing: the agent still knows its app, state, port and restart count.
Not "no pid" either, because that means something (the process has gone).
So the answer carries what's known and says which part isn't:

```rust
/// Some of the runtime's evidence for this instance (its liveness, pid
/// or exit code) didn't arrive before the status deadline, so a `None`
/// `pid` or `exit_code` is unknown rather than absent.
#[serde(default, skip_serializing_if = "std::ops::Not::not")]
pub runtime_unknown: bool,
```

The serde attributes keep the wire form backward compatible in both
directions: an older peer's JSON without the field reads as `false`
(`default`), and an unmarked status serialises exactly as before
(`skip_serializing_if` takes a function path, and `std::ops::Not::not` is the
`!` operator as a function). The CLI prints `?` in the PID column for a marked
instance, next to the `-` that means "no process".

The reads now share one deadline for the whole answer. They run eight at a
time with `join_all`, which polls a batch of futures together and returns
their results in order, each under `tokio::time::timeout_at(deadline, ...)`.
`timeout_at` polls the inner future once before it checks the clock, so an
instance that answers at once is never marked unknown just because an earlier
batch used up the time.

We first wrote this as a stream, `stream::iter(&instances).map(...).buffered(8)`,
and got 380 errors saying ``implementation of `Send` is not general enough``.
The closure passed to `map` takes a reference, which makes it generic over
that reference's lifetime, and the compiler can't yet prove a future built
from such a closure is `Send` for *every* lifetime, which `tokio::spawn`
needs. Plain `for` loops that push futures into a `Vec` sidestep the question,
and read just as well.

Three tests cover it. One instance of three holds its lock for thirty seconds:
status comes back well inside two seconds, with that instance marked, still
`running`, and the other two with their pids. Six instances all holding their
locks cost one deadline, not six. And the field round-trips, and stays out of
the JSON when it's `false`.

### A rule you can test

Look back over this story. Ten incidents, and every fix that held made a turn
shorter; every reorder of the `select!` fixed one starvation and uncovered the
next. The review we wrote after 0.1.1
([`docs/plans/archive/2026-09-30-agent-loop-review.md`](../plans/archive/2026-09-30-agent-loop-review.md))
weighed splitting the loop into actors against giving each instance its own
task, and we chose neither, for now. The single owner is why "withdraw the
backend before the runtime can reuse its address" is one line of code rather
than a protocol between two tasks. What we needed wasn't a new shape. It was a
way to notice, before a soak did, that somebody had put a slow `await` in the
wrong place. So "every turn is short" became three things you can run (#351).

The first is a number. Every turn is timed from the moment its branch fires
until the consumer view it may have marked stale is republished, and lands in
a histogram labelled by branch:

```rust
struct BranchHistogram {
    buckets: [AtomicU64; BUCKET_BOUNDS.len() + 1],
    sum_nanos: AtomicU64,
}

impl BranchHistogram {
    const fn new() -> Self {
        Self {
            buckets: [const { AtomicU64::new(0) }; BUCKET_BOUNDS.len() + 1],
            // ...
        }
    }
}
```

`[x; N]` builds an array by copying `x` N times, which needs `x` to be
`Copy`, and an atomic isn't (two copies of one counter would defeat the
point). `const { ... }` is an *inline const*: a block the compiler evaluates at
build time, and an array can repeat a constant expression whether or not its
type is `Copy`. The extra bucket at the end counts turns past the last bound,
10 s. The loop increments with `Ordering::Relaxed`, as Wrapper's round-robin
counter does, because nobody needs the buckets to agree with each other to
the nanosecond, only to add up. (That turned out to be true only if every
number a scrape exports comes from the same reading; more on that below.)
The metrics collector holds the same
meter through an `Arc` and writes it into Mayo every interval as
`bun_agent_loop_turn_seconds_bucket{branch, le}`, plus `_sum` and `_count`,
the way Prometheus histograms look. Reading it is the usual game: the ratio
of `le="1"` to `le="+Inf"` for `branch="command"` is the share of command
turns that fit the 1 s budget. Any turn over 250 ms is also logged with the
command or deploy op that ran it, so the soak journal says `turn took 2514 ms
in command (inject_fault)` rather than "status timed out".

The second is a harness that provokes the slow turns on purpose. The review
listed every await the loop still made inline, and each gets a scenario:
make that one await slow, start the work that reaches it, queue a status
command, and require an answer within a second, with the meter's worst turn
under a second too. Three fakes make the awaits slow. `MockGrill` takes a
delay per kind of call (`set_call_delay(MockCall::State, ...)`); the council
gets a test hook whose writes never return, as they don't on a leader that
has lost its quorum; and a log follower gets a channel that nobody reads. The
disk and `nft` have no mock behind them, so the agent carries a test-only
`LoopStall` at those awaits:

```rust
#[cfg(test)]
self.loop_stalls.hold(LoopStall::Persist).await;
tokio::task::spawn_blocking(move || crate::grill::records::write_record(&dir, &record))
```

`#[cfg(test)]` works on a single statement, not just on items, so the stall
simply doesn't exist in a release build. A scenario whose await never
returns (a council without quorum) would never *finish* its turn, and a meter
that only records finished turns would call it a clean run. So under
`cfg(test)` the meter also remembers the turn in progress, and the worst turn
it reports counts that one's age so far.

Most scenarios fail today, which is the point: thirteen of the seventeen, from
`check_apps` reading ten instance states one at a time to a follow's tail
waiting on a client that stopped reading. They're `#[ignore]`d with the stage
of #351 that will fix them, and the fix un-ignores them. Four pass and stay
on: status with every pid read hung (the shared 500 ms deadline holds), a
council status over a busy desired state, a two-thousand-service catalogue,
and a slow disk. That last one mattered for a decision: we let fsync'd
persists stay inline rather than answer callers before their state is
durable, as long as a disk that takes 150 ms per write still leaves every
turn of a deploy, a job and a restart under the budget. It does, because no
turn persists more than once.

The third is a rule, and a test that reads the code for it. Clippy can't know
that `self.supervisor.grill().state(&id).await` might take seconds while
`self.routing_table.read().await` won't. So the loop's module doc states the
rule (no await on a turn without a deadline or a stated reason), and every
await that stays inline carries its reason where a reviewer will see it:

```rust
// LOOP-INLINE: stage 3 of #351: reading whole captures leaves the loop
let logs = self.supervisor.grill().logs(id).await.unwrap_or_default();
```

The test parses `agent.rs` and its submodules with `syn`, as the router
coverage test in Chapter 10 does. It starts at `run_loop`, follows every
`self.method(..).await` into that method's body, and treats any other await
as a leaf that needs either a `tokio::time::timeout` around it or a
`// LOOP-INLINE:` comment with something after the colon. `syn`'s `Visit`
trait has a default method for every kind of syntax node, each of which just
walks the children; the checker overrides the few it cares about. Overriding
`visit_expr_async` with an empty body is how it skips `async` blocks, whose
code runs wherever they're spawned, not on the loop. Except when a block is
awaited in place (`async { ... }.await`, a common way to scope `?`), which the
first version skipped too, and so missed the runtime read an execution fence
ran inside one. The test that checks the checker now has that case in it.

The first run found 125 awaits with neither. A third were in-memory locks and
now say so (`in-memory lock, no I/O`), seven are the persists we decided to
keep, a couple of dozen have one-line reasons of their own, and fifty name the
stage that moves them. Grep for `LOOP-INLINE: stage`
and you have the remaining work, in the code, next to the line it's about.

### Three awaits leave the loop

The harness handed us a to-do list with failing tests on it. Stage two of
#351 took the top of the list: the tick's state reads for apps and jobs, and a
restart's kill, create and start. All of them are runtime calls the loop made
while it held `&mut self`, so for as long as runc took, nothing else on the
node could change. And the most frequent caller of all, status, waited in the
queue behind them.

#### Status stops asking

Start with the caller. Why does `relish status` queue a command at all? The
loop knows the answer the moment a turn ends, so now it says so, every time:

```rust
// Status readers answer from this, not by queueing for a turn.
self.publish_status();
self.loop_meter.finish(turn);
```

`publish_status` builds one entry per instance (id, app, state, port, restart
count) and puts the lot in a `tokio::sync::watch` channel. We met `watch` in
Chapter 2 holding the membership table: one slot with the latest value in it,
which any number of receivers read without waiting for the sender.
`send_replace` swaps the new snapshot in. The snapshot sits behind an `Arc`, so
a reader that has started on one keeps it even after the loop publishes the
next; cloning an `Arc` copies a pointer and bumps a counter, not the entries.
The API holds a `StatusReader` with the receiving end, and `/v1/status` reads
the slot without sending the loop anything.

An answer from the loop came with two guarantees we got for free. An answer
from a snapshot has to earn them.

The first is freshness. A loop stuck in a 30-second turn used to make status
time out, which is the truth: this node isn't answering. A snapshot from 30
seconds ago would answer cheerfully and wrongly. So the reader refuses old
snapshots:

```rust
pub async fn read(&self) -> Result<Vec<InstanceStatus>, StatusUnavailable> {
    let deadline = tokio::time::Instant::now() + STATUS_FRESHNESS_WAIT;
    let mut snapshots = self.snapshots.clone();
    loop {
        let snapshot = Arc::clone(&snapshots.borrow_and_update());
        if snapshot.age() <= STATUS_SNAPSHOT_MAX_AGE {
            return Ok((self.read_evidence)(snapshot).await);
        }
        match tokio::time::timeout_at(deadline, snapshots.changed()).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(StatusUnavailable::AgentStopped),
            Err(_) => {
                return Err(StatusUnavailable::Stale {
                    age: snapshot.age(),
                });
            }
        }
    }
}
```

An idle loop still turns once a second for its health tick, so a live loop's
snapshot is never more than about a second old, plus whatever the current turn
takes. `STATUS_SNAPSHOT_MAX_AGE` is two seconds. Past that, the reader waits up
to four for the next publication (`changed()` resolves when the sender writes
again) and then gives up with the same 503 a timed-out status command used to
get. `borrow_and_update` marks the value as seen, so `changed()` only wakes for
a newer one. And Chapter 2's lesson about `changed()` comes back in our
favour: it returns `Err` once the sender has been dropped, which is how a
reader tells an agent that has stopped from one that is merely slow. Every
answer also carries `status_age_ms`, so you can see how old it was.

The second guarantee is about the dead. The loop learns that a container
crashed from `check_apps` on its tick, and status used to report the instance
`running` until then. A reader that trusted the snapshot would do the same, for
up to two seconds longer. So the reader keeps the runtime reads status already
made (pid and exit code, eight at a time, under one 500 ms deadline), now off
the loop, and for any instance the loop last saw alive it also asks the
runtime for its state. If the runtime says the process has exited, the answer
says `stopped`, even though the loop hasn't noticed yet. That's an improvement
on the old behaviour, not just parity.

The privileged CI run caught two mistakes in the first version. The state read
ran *before* the pid read, inside the same 500 ms, and rootless runc spends a
good part of that on each call. So an adopted container came back with its
pid marked unknown. The three reads now run side by side with `tokio::join!`,
which polls several futures together and waits for all of them. The second
mistake was quieter. The agent created its `watch` channel with an empty
snapshot stamped "now", before it had adopted anything, so a request that
arrived in that window got a fresh-looking "no instances". The placeholder
is now explicitly unpublished, with an infinite age, and readers wait for the
loop's first real publication.

Side by side wasn't the end of it. A week later the same rootless test came
back with `pid: None` after an upgrade walk, about one run in ten (#358). The
`join!` let three futures run together, but the runc grill doesn't. Every
call it makes for one instance takes that instance's lifecycle lock, so the
pid read still queued behind our own state read, and behind the health
sweep's, and each rootless state read is a `runc state` through the durable
command owner plus a probe of the network helper. On a busy runner two of
those in front of you are the whole 500 ms. Then `timeout_at` dropped the
joined future, and with it the pid that was only waiting its turn.

Two changes, one at each end. The runc grill remembers the launcher it last
saw running, with its intent generation and the process's start time. A
generation binds its launcher once, so that pid can't change while the
process lives, and `pid()` answers from memory, checking only that the
generation is still current and the process is the same one, without the
lock. Cleanup and a retired intent forget it. And the reader now gives each
read its own `timeout_at`, so a liveness check that misses the deadline
costs only the liveness verdict:

```rust
let (exited, pid, exit_code) = tokio::join!(exited, pid, exit_code);
status.runtime_unknown = exited.is_err() || pid.is_err() || exit_code.is_err();
let exited = exited.unwrap_or(false);
status.pid = pid.ok().flatten().filter(|_| !exited);
```

Each value is a `Result`: `Ok` with the answer, or `Err(Elapsed)` if the
deadline beat it. `pid.ok()` turns that into an `Option<Option<u32>>`,
`flatten` collapses the two layers into one, and `filter` keeps the pid only
if the instance hasn't exited, since a dead container has no process however
quickly its pid was read. `runtime_unknown` now means "some of the runtime's
evidence is missing", and a pid that arrived is reported beside it.

There was a quieter way to lose a pid, too. `Grill::pid` returned
`Option<u32>`, and both owned runtimes turned any failure into `None` with
`.ok()`: a process owner that didn't answer, a runc owner operation that
failed. `None` was supposed to mean "this instance has no process", so status
reported a live instance as process-less and didn't even mark it unknown. A
test now replaces a live owner's socket with a listener that never answers,
and the pid used to come back `None`. The trait now says what it means:

```rust
fn pid(
    &self,
    instance: &InstanceId,
) -> impl std::future::Future<Output = Result<Option<u32>, GrillError>> + Send
```

`Ok(None)` is "no process", `Err` is "couldn't tell", and the status reader
turns an `Err` into `runtime_unknown`. Callers that only ever wanted a pid
when there was one, such as the upgrade inventory, write `let Ok(Some(pid))
= ... else { continue };` and behave as before. This is what `Option` and
`Result` are for: once both outcomes have their own variant, the compiler
won't let a caller confuse them, where a Go function returning `(0, nil)` for
both would.

`Grill::exit_code` had the same habit, and its `None` did more damage,
because more callers act on it (#389). Startup recovery read a stopped job's
`None` as "it left no exit code" and recorded the job's outcome as unknown for
good, so it needed an explicit rerun. The state sweep reported such a job as
exited without a code. The same silent-owner test, asking for the exit code
this time, got `Ok(None)` back. Now `exit_code` returns
`Result<Option<i32>, GrillError>` too, and every caller decides what "couldn't
tell" means for it. Status sets `runtime_unknown`. The sweep reports the job
as `Observed::Unknown`, so the next sweep asks again rather than settling it.
Recovery, an init container's wait and a `run_before` job's wait already
propagated a failed `state()` read with `?`, and now they do the same for the
exit code. Changing the trait's return type was the whole fix in a sense: the
compiler then listed every call site that had been quietly treating an error
as an answer.

Making the exit code honest brought the rootless test back once more (#456),
this time with a pid but `runtime_unknown: true` for fifteen seconds
straight. The pid had escaped the lifecycle lock, but the exit code and the
liveness check hadn't, and they now counted. A throwaway CI loop that logged
every slow runtime call showed why both missed together: a single rootless
`state()` read sometimes held the lock for 1.3 to 2.8 seconds while it waited
for the network helper, and every poll's two reads queued behind it. The fix
is the pid's trick again. `runc run` lives exactly as long as its container,
so a remembered launcher that's still running answers both questions: no exit
code yet, and not exited. Only liveness needed a new trait method, because
`state()` does more than look. For runc it also supervises the network helper,
and that work must keep its lock:

```rust
fn has_exited(
    &self,
    instance: &InstanceId,
) -> impl std::future::Future<Output = Result<bool, GrillError>> + Send {
    async move { Ok(self.state(instance).await? == ContainerState::Stopped) }
}
```

A trait method with a body is a *default*. Every runtime gets it for free and
may override it, which a Go interface can't express. The process and Apple
runtimes keep the default; runc overrides it with the lock-free answer and
falls back to `state()` once its launcher is gone.

There was a type problem in the middle of this. The reads need the container
runtime, and `BunAgent<G: Grill>` is generic over it, but the API state isn't
generic and we didn't want it to become so. The reader stores the one
operation it needs as a boxed closure instead:

```rust
type EvidenceReader =
    Arc<dyn Fn(Arc<StatusSnapshot>) -> BoxFuture<'static, Vec<InstanceStatus>> + Send + Sync>;
```

`dyn Fn(...) -> ...` is a *trait object*: any closure with that signature,
whatever its concrete type, called through a pointer and a vtable. It's the
nearest Rust gets to a Go interface with one method, without declaring a
trait. `BoxFuture<'static, T>` is the `futures` crate's name for
`Pin<Box<dyn Future<Output = T> + Send + 'static>>`, a future on the heap that
borrows nothing, so it can be awaited anywhere. The agent builds the closure
around a clone of its grill:

```rust
let read_evidence: EvidenceReader = Arc::new(move |snapshot| {
    let grill = grill.clone();
    Box::pin(async move { read_status(&grill, &snapshot).await })
});
```

The generic type `G` is inside the closure, and nobody outside needs to know
it. The cost is one allocation per status request.

The `Status` command still exists, for the metrics collector and anything else
that only holds the command channel. The loop answers it by publishing a fresh
snapshot and spawning the runtime reads, so it costs a turn of microseconds,
not the old 500 ms.

The rootless test failed a fourth time, in a new way (#734): "owned runtime
never settled on v0.1.0", 45 seconds after a rollback, with nothing else to go
on. The settle loop only polled `upgrade_status`, so it couldn't tell a slow
node from a dead one. Now it also asks the Bun child whether it has exited
and, if so, fails at once with Bun's log. That log showed two different ways
an exec'd Bun can die before it answers again.

The first is in the test fixture. It chose Bun's fixed API port by binding
port 0 and closing the socket. Every exec closes Bun's sockets too, and in
that gap any other test on the runner can draw the same number from the
ephemeral range. The new Bun then exits with "Address already in use".
Chapter 14.7 tells that half; the fixtures now lease their ports.

The second is in the product. Bun runs each short `runc` command for a
container through an independent command owner, so a command outlives the
process that asked for it. Before admitting the next command, the generation
checks that every earlier one has retired, and it refused at once if one
hadn't. Normally that never happens inside one process, because a command
holds the generation's claim until it finishes. But an exec ends the old
process mid-command: the state sweep's `runc state` keeps running under its
owner, the new binary adopts its containers straight away, finds that command
still running, and fails adoption, which stops Bun from starting. The owner
retires the command a moment later by itself, so admission now waits up to
five seconds for an earlier command to finish:

```rust
let deadline = tokio::time::Instant::now() + EARLIER_COMMAND_RETIREMENT;
while !self.commands_terminal().await? {
    if tokio::time::Instant::now() >= deadline {
        return Err(earlier_command_running());
    }
    tokio::time::sleep(Duration::from_millis(20)).await;
}
```

The `?` sits inside the loop condition. A failed status read returns the
error from the whole function at once; only a clean "not yet" goes round the
loop again. A command still running after five seconds is treated as stuck,
and admission refuses as it always did, so a hung command still fences off
everything after it. A test kills a process mid-command, the way an exec
does, and claims the generation in a fresh one. That test failed with the
exact error from the CI run before the change.

Five seconds wasn't the whole story. The same test failed again a day later
(#812), this time after the rollback, with the same message. Waiting only
helps if somebody will finish the command, and there was a case where nobody
would. A short command takes three steps: `prepare` writes its record as
`Prepared`, `start` spawns the owner that flips it to `Running`, and the
owner marks it `Retired` once it exits. The state sweep runs on other tasks
while the agent's loop calls `execv`, so the exec can land between the first
two steps. Then the record says `Prepared` forever: the process that would
have started it no longer exists, and no owner was ever spawned. The new
binary waited its five seconds for a command that could never run, gave up,
and exited.

The refusal now names the command and its state (`command-… is Prepared`),
and admission cancels such a command instead of waiting for it:

```rust
if let (id, CommandState::Prepared) = &unretired
    && self
        .commands
        .cancel_unstarted(id)
        .await
        .map_err(io::Error::other)?
{
    continue;
}
```

That's a let chain again (Chapter 1): the cancel only runs when the pattern
matched, and it can use the `id` the pattern bound. Matching against
`&unretired`, a reference to the tuple, borrows `id` instead of moving it out,
so the tuple is still whole for the error message further down.

Why is cancelling safe? The generation's claim is exclusive, and every caller
holds it from `prepare` right through `start`. So a `Prepared` command that
admission finds has no caller left. The only thing that could still start it
is a bootstrapper the dead process spawned a moment before the exec, and
`cancel_unstarted` fences that: it takes the owner lock (which a live owner
holds for its whole life) before writing `Cancelled`, and a late owner that
then wakes up reloads the record, sees `Cancelled` and runs nothing. If the
owner lock is already taken, an owner is starting right now, so admission
leaves it alone and waits for it like any running command. It never sends a
signal. A command that is really running still gets its five seconds, and a
stuck one still fences everything after it.

The new test prepares a command in the old process's collection, drops the
claim the way an exec would, and admits a command in a fresh one. Before the
change it failed after five seconds with `command-… is Prepared`, the same
words a Lima loop of the rootless test printed three times in 29 rounds. With
it, Bun logs `cancelled runtime command …` and carries on; the same loop
passed every round, and caught the cancellation doing its job twice.

Short commands weren't the only thing an exec could catch halfway (#778).
A rootless container also has a long-lived network helper, `slirp4netns`,
and Bun replaces it when it dies. Replacing it takes the same steps as a short
command, with one more in the middle: prepare the new helper, bind it in the
generation's intent as the current helper, then start it. Two refusals were
still immediate. An exec between binding and starting left the new helper
bound and `Prepared`, and the next Bun's adoption failed with "prepared
rootless helper requires retirement", every time, because nothing would ever
start it. And replacing a helper whose owner still reported it running (it
can, for a moment, while it reaps the process) refused with "runtime network
helper is still running".

Both now get the treatment short commands got. Supervision asks
`settle_network_helper` instead of reading the helper's state: it cancels a
bound helper that nobody is starting, with the same `cancel_unstarted` fence,
and gives one whose owner holds the lock up to five seconds to come up.
Replacement waits up to the same five seconds for an earlier helper to retire:

```rust
CommandState::Running { .. } if tokio::time::Instant::now() < deadline => {
    tokio::time::sleep(Duration::from_millis(20)).await;
}
CommandState::Running { pid } => {
    return Err(io::Error::other(format!(
        "runtime network helper {} is still running (pid {pid})",
        id.as_str()
    )));
}
```

It's the match guard from Chapter 5 again: a running helper matches the
first arm only before the deadline, and after it falls through to the second,
which refuses.
A helper that keeps running is a live owner, and starting a second one would
put two `slirp4netns` processes on one container, so the bound matters as
much as the wait. Three tests in `tests/runc_roles.rs` cover it: one binds a
prepared helper by hand and drops the claim the way an exec would (it failed
with `Prepared` before the change), one releases a helper 300 ms after its
replacement is asked for (it failed with "still running"), and one checks
that a helper which never exits still refuses its replacement and keeps
running.

#### The tick reads in parallel

`check_apps` and `check_jobs` asked the runtime for every running instance's
state, one after another, inline. Ten instances behind a slow runc were a
2.5-second turn in the harness. Now the tick only plans the reads, and spawns
them:

```rust
pub(super) async fn sweep_states<G: Grill>(grill: G, reads: Vec<StateRead>) -> StateSweep {
    let deadline = tokio::time::Instant::now() + STATE_SWEEP_DEADLINE;
    let grill = &grill;
    let observations = futures_util::stream::iter(reads)
        .map(|read| async move {
            let observed = tokio::time::timeout_at(deadline, observe(grill, &read))
                .await
                .unwrap_or(Observed::Unknown);
            (read, observed)
        })
        .buffered(STATE_READ_CONCURRENCY)
        .collect()
        .await;
    StateSweep { observations }
}
```

`buffered(8)` turns a stream of futures into a pool of eight running at once
that still yields results in the original order. All of them share one
one-second deadline; a read that misses it comes back `Unknown`, and the next
sweep tries again. (How it tries again changed later, and the section after
next tells why.) The sweep goes into a `JoinSet`, at most one at a time, and a
new `select!` branch applies what it saw.

Earlier in this chapter a `buffered` stream gave us 380 errors about `Send`
not being general enough, and we went back to plain loops. Here it compiles,
because each `StateRead` is *moved* into its closure: there's no borrowed
argument for the compiler to be generic over. Where we do borrow, in the status
reader's walk over the snapshot's entries, we build the futures into a `Vec`
first and stream the `Vec`. Same idea, different place to put the borrow.

A result that comes back a turn later can be about a container that no longer
exists. Between the read and its result the instance may have been restarted
under the same id, and an "exited" meant for the old container would restart
the new one. So every read carries the instance's incarnation:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Incarnation {
    created_at: Instant,
    restart_count: u32,
}
```

A restart bumps `restart_count`; a fresh deploy under the same id gets a new
`created_at`. The loop applies an exit only to the same incarnation, still
`Running`. Deriving `PartialEq` is what lets `==` compare two of them field by
field, the way a C programmer would hope `memcmp` would. The cost of all this
is latency: a crash now restarts on the tick after the sweep reports, up to a
second later than before. The restart backoff is longer than that anyway.

#### A read that outlives its sweep

"The next sweep asks again" sounds harmless. On runc it wasn't, and it took
a flaky test to show us (#2085). `standalone_automatic_restart_replaces_the_original_address_owner`
kills a container and gives Bun 30 seconds to restart it. On a quiet VM the
restart takes two seconds. Now and then, on a busy one, it never happened at
all. We put the VM under disk load (a few `dd ... conv=fsync` loops beside
the test) and it failed five runs in six. The traces showed why: Bun never
noticed the container had died. Every sweep's read of it came back
`Unknown`.

Each runc read takes the instance's lifecycle lock, and the runtime runs it
in a task of its own, so a caller that gives up can't leave it half done.
Timing out the sweep's future stopped the *sweep* waiting. It didn't stop the
read. The read kept the lock, the next sweep's read queued behind it, and the
lock serves its waiters in order. Once one read takes longer than the
deadline, every read after it waits out its predecessor's leftover time and
then its own, so every read misses the deadline, every sweep says `Unknown`,
and the exit is never seen. The test made it likelier, because it polled the
same instance twenty times a second through the same lock, but a node on a
struggling disk would get there by itself.

So the sweep stops starting reads it can't finish. Each read now runs in a
spawned task, and one still running at the deadline goes back to the loop as
unfinished. The next sweep waits on that same task instead of asking the
runtime a second time:

```rust
let mut task = earlier.unwrap_or_else(|| {
    let id = read.id.clone();
    tokio::spawn(async move { observe(&grill, &id).await })
});
match tokio::time::timeout_at(deadline, &mut task).await {
    Ok(observed) => (read, observed.unwrap_or(Observed::Unknown), None),
    Err(_) => (read, Observed::Unknown, Some(task)),
}
```

`tokio::spawn` returns a `JoinHandle`, which is itself a future: awaiting it
gives you the task's result. We await `&mut task` rather than `task`, so the
timeout borrows the handle and we still own it when the deadline passes. A
`JoinHandle` is `Unpin` (moving it doesn't break anything that points into
it), and that's what lets a plain `&mut` reference be awaited. In C you'd keep
the `pthread_t` and `pthread_join` it later; in Go you'd keep the channel.
Here the handle *is* the channel. Dropping a `JoinHandle` doesn't stop its
task, so a handle the sweep no longer wants (the instance was retired, or has
restarted since) gets an explicit `abort()`.

The carried reads live on the agent as `unfinished_state_reads`, keyed by
instance and stamped with the incarnation they read, so a result from before
a restart still can't touch the replacement. The test that pins it,
`a_state_read_slower_than_the_sweep_deadline_is_collected_by_the_next_sweep`
in `src/bun/agent/tests/restart_ownership.rs`, gives the mock runtime a
crashed instance and one-and-a-half-second reads. Before the change three
sweeps came back `Unknown` and asked the runtime three times; now the second
sweep collects the first read and restarts the instance, and the runtime was
asked once. The flaky test also polls at 250 ms instead of 50, and it treats
`StateUnavailable` (a read racing the restart's create, which the runtime
says it can't answer yet) as "look again" rather than a failure, which was
the other way it failed.

That left the limit of eight leaking at the deadline (#2457). `buffered(8)`
caps how many of the mapped futures are pending, not how many tasks they
spawned. Once the deadline had passed, each new future spawned its read,
timed out on its first poll and finished, and `buffered` started the next
one at once: on a slow node with 200 instances, about 176 `runc state`
processes began together, just when the node could least afford them. A
future now checks the clock before it spawns anything:

```rust
let mut task = match earlier {
    Some(task) => task,
    None if tokio::time::Instant::now() >= deadline => {
        return (read, Observed::Unknown, Pending::NotStarted);
    }
    None => {
        let id = read.id.clone();
        tokio::spawn(async move { observe(&grill, &id).await })
    }
};
```

A `match` arm can carry a guard (`if ...`) like the ones we saw in Chapter 5;
the arm with the guard is tried first, and an unguarded `None` catches the
rest. The third value of the tuple, which used to be an `Option` of the
leftover task, is now a small enum, `Pending`, with a variant for each way a
read can end: `Done`, `Running(task)` for the next sweep to wait on, and
`NotStarted`. Those not started would always be the plan's tail, so the next
sweep sorts them to the front, after the reads still running.
`UnfinishedReads` carries both sets, and `sort_by_key` is stable, so within
each group the plan's order stays. `a_state_sweep_starts_no_more_than_its_limit_after_the_deadline`
gives the mock runtime forty instances and 30-second reads: it saw 40 reads
start before the change and 8 after. `every_instance_is_read_within_a_few_slow_sweeps`
checks that no instance is left out for good.

#### A restart, one step at a time

The restart was the longest turn of them all. It killed whatever was left of
the old container and waited for the runtime to confirm the exit (up to twice
the stop-confirmation timeout, twenty seconds by default), then created the
replacement and started it. Stops (#237) and identity signings had already
shown the way out: the loop does the bookkeeping, a task does the waiting, and
the result comes back through a branch.

A restart doesn't split into two halves, though. There's loop work *between*
the runtime calls: the job ledger and the old artifacts after the kill, the
replacement's egress before it starts. So each runtime call became a step of
its own:

```text
 tick              branch              branch               branch
 Pending ─Clear─▶ (Pending) ─Create─▶ (Preparing) ─Start─▶ (Starting) ─▶ HealthWait
                                        └─refused─Refuse─▶ Failed
 Stopping ─Cleanup─▶ Stopped ─▶ Pending (backoff permitting)
```

The loop spawns a step into `restart_steps`, a `JoinSet`, and records it in
`restarts`, a map from instance to the step in flight. One entry per instance
is the whole of the "no double restarts" rule: the tick skips any instance
already in the map, however slow its kill. When a step finishes, the loop
picks the next move by matching on three things at once:

```rust
match (step, result, launch) {
    (RestartStep::Clear, StepResult::Done { .. }, Some(launch)) => {
        self.restart_after_clear(id, launch, gate).await;
    }
    (RestartStep::Create | RestartStep::Start, StepResult::Failed(error), _) => {
        self.record_failed_restart(&id, &error.to_string()).await;
    }
    // ...
}
```

A tuple of enums in a `match` reads like a decision table, and the compiler
checks it like one: leave out a combination and it won't build. At most
`RESTARTS_IN_FLIGHT_LIMIT` (eight) restarts run at once, so a node that lost
every container asks runc for eight kills, not eighty.

The hard part was ownership. While the restart ran inline, nothing could
happen between its kill and its start, so a stop for the same app simply went
first or second. Now a stop can arrive while a create is running. Suppose the
stop's kill lands before the create finishes. It kills nothing, sees no
process, reports "stopped". Then the create finishes, the restart starts the
container, and a process is running that its operator has just been told is
gone. The rule we wanted: a stop wins over a restart, but it waits for the
step already talking to the runtime. Each restart carries a gate for that:

```rust
pub(super) struct RestartGate {
    cancelled: CancellationToken,
    lane: Arc<tokio::sync::Mutex<()>>,
}
```

A step task locks `lane` before it calls the runtime and checks `cancelled`
once it has it. A stop, on the loop, cancels the token first (synchronously,
so no new step can begin) and then hands the gate to its exit wait, which
locks the lane before it sends SIGTERM. Locking means waiting for the step in
flight, if any. After that, no step of the cancelled restart touches the
runtime again, and the loop drops whatever result the last one reports.

`Mutex<()>` guards no data. It guards time: holding it means "I'm talking to
the runtime about this instance". C and Go programmers know this as a plain
critical section. It's the tokio mutex, not `std::sync::Mutex`, because the
step holds the guard across `.await`, and a `std` guard held across an await
would block a runtime thread while it waits. A rolling deploy's retirement
takes the same gate: `BeginRetire` hands it to the deploy worker, which
settles it before it drains the old instance. So does shutdown. Settling is
bounded by the stop-confirmation timeout, and a step that outlasts it fails
the stop, which the caller can retry. That beats signalling a container a
step might be creating.

The step names are deliberate. They are the events a per-instance supervisor
would report, the option (b) the review deferred to 0.4.0's migration work,
so that work can absorb this rather than replace it.

#### What the tests say now

The four stage-two scenarios run without `#[ignore]` and pass: ten 250 ms
state reads, ten job reads, a restart whose kill takes 2.5 s, and one whose
create and start take 1.25 s each. Status answers each within the second, and
no turn reaches it. Eight of the seventeen scenarios now pass; the other nine
wait for stage three, and `grep -rn 'LOOP-INLINE: stage'` lists the awaits
behind them.

New tests pin the ownership rules. A stop and a retirement each arrive while a
restart's create is blocked in the mock; neither may signal the runtime until
the create returns, and the replacement must never be started afterwards. A
restart whose kill hangs must not be started again by the ticks that follow.
A retirement drops a cancelled restart's late result. A state read from
before a restart leaves the replacement alone. And for status: it answers
from the snapshot while the loop is in a 1.5-second turn, refuses a snapshot
older than its bound, waits for a fresh one when one is coming, reports an
agent that has gone, and calls an exited container `stopped` before the loop
has noticed.

The budget tests from "Shorter turns" changed too. Starting a restart now
costs the tick microseconds, so the first test asserts that a tick returns
before a single kill could, and stops at the in-flight limit. The second runs
three rounds over twelve slow restarts and checks that each got its turn, and
no instance more than one attempt more than any other.

One test changed its mind rather than its timing. A job lifecycle test waited
for status to say `running` after a retry. The mock runtime keeps reporting
the exit the test gave it, and status now believes the runtime over the loop,
so the started retry reads `stopped`. The test had been checking what the
loop believed; now it checks what the runtime says.

### The rest of the list

Nine scenarios were still ignored after stage two, and `grep -rn 'LOOP-INLINE:
stage'` listed forty-odd awaits behind them: log reads, two council writes,
the upgrade download, `nft`, DNS, the retirement cleanup, a dozen fault
operations and a handful of runtime reads scattered through deploys and
retirements. Stage three of #351 moved every one of them. There was no single
trick for it. There were five, and which one fits an await depends on a
question worth asking first: once the slow thing finishes, does the loop
still have to do something?

#### Nobody needs the answer but the caller

`relish logs` read every instance's capture into one `String`, inside a turn.
The loop didn't need the logs. It needed to know which instances to read,
which is a walk over its own map. So that's all the turn does now:

```rust
let grill = self.supervisor.grill().clone();
tokio::spawn(async move {
    let logs = read_captures(&grill, &instance_ids).await;
    let _ = response.send(Ok(logs));
});
```

The task owns everything it touches: a clone of the runtime handle (an `Arc`
inside, so cloning is cheap), the ids, and the `oneshot` sender the caller is
waiting on. `async move` moves those into the future, which is what lets
`tokio::spawn` accept it: a spawned task may outlive the turn that started
it, so it can't borrow anything from the loop. If you try, the compiler tells
you the future "may outlive borrowed value", which is Rust's way of saying
what a Go programmer finds out from a data race.

`relish logs -f --tail 200` was the nastier one. The tail went into the API's
64-slot channel from the loop, so a client piping into `less` that stopped
reading held every caller on the node the moment the channel filled. Now the
task sends the tail and then starts the per-instance follows, in that order,
so the tail still comes first.

The plain read had a quieter bug that moving it into a task kept (#2472). It
joined every instance's capture into one string, each under a `==> id <==`
header, and only then took the last `N` lines. With three replicas on a node,
`GET /v1/logs/web/default?tail=20` answered with the last twenty lines of
whichever replica came last, without its header, and nothing from the other
two, while the follow path and the manual both meant "the last 20 of each".
`read_captures` now takes the tail and cuts each capture before it writes the
header, and it sorts the ids first, because they come out of a `HashMap` and
the sections used to change order between calls. A single instance still
gets no header, so its answer is unchanged. `a_logs_tail_takes_the_last_lines_of_each_instance`
sends both commands the route uses with `tail: Some(1)` and expects `a3` and
`b3`, each under its own header.

A join and an image signature are the same shape with a council write in the
middle. Without quorum, openraft's `client_write` waits until the leader steps
down, or longer. The task now has a deadline the loop never had to have:

```rust
tokio::spawn(async move {
    let result = tokio::time::timeout(COUNCIL_ANSWER_TIMEOUT, request)
        .await
        .unwrap_or_else(|_| Err(security_error(late)));
    let _ = response.send(result);
});
```

The deadline isn't for the loop any more; it's so a caller hears something.
And it needed an honest message. A join's token is consumed by that write,
and a write that timed out may still commit afterwards, so the error says that
a retry might be refused and you'll want a fresh token.

#### The loop has to finish the job

An upgrade is the opposite case. The loop must stop taking new work before the
download, and it's the loop that execs the new binary afterwards. Only the
middle, fetching, checking the signature and staging (up to 75 seconds against
a struggling registry), can go elsewhere. Restart steps and state sweeps had
each grown their own `JoinSet` and `select!` branch for this. Rather than a
third and a fourth, we gave the rest one between them:

```rust
pub(super) enum FollowUp {
    UpgradePrepared(UpgradePreparation),
    FirewallApplied {
        cluster_nodes: crate::firewall::rules::ClusterNodes,
        result: Result<(), crate::firewall::rules::FirewallError>,
    },
    NodePressure(super::node_pressure_work::PressureDone),
    #[cfg(all(feature = "ebpf", target_os = "linux"))]
    EgressResolved(Vec<super::egress_resolution::Resolution>),
}
```

A turn spawns the slow middle into `follow_ups: JoinSet<FollowUp>`, the task
returns a variant, and a `follow_up` branch in the loop's `select!` matches on
it. `#[cfg(...)]` on one variant is the same conditional compilation we've
used on functions: on a build without eBPF the variant doesn't exist, and
neither does the match arm that handles it, so there's nothing to dead-code
warn about.

The upgrade answers its caller from that branch, sleeps the 200 ms that lets
the HTTP response flush, and execs. That sleep is the one await in the whole
upgrade still on the loop, and it carries a `LOOP-INLINE` tag saying it's
there on purpose. A second `UpgradeApply` for the same upgrade id while the
first is still downloading gets `Ok` (as a re-delivered directive always did
once the marker was on disk), and anything else gets "already in flight".

Two things bit us. First, a panicking task never returns its variant, so the
loop can't tell from the result which piece of work just died. `JoinSet`
helps: `join_next_with_id` yields each result with its task's id, and the
`JoinError` of a panicked task carries the id too. The agent remembers the id
of the upgrade it's preparing and the firewall apply it's running, so a panic
in either clears the right flag, and an upgrade that died mid-download stops
draining the node. Second, a result can describe a world that has moved on.
DNS re-resolution takes a snapshot of every owned egress binding, resolves the
lot in a task, and by the time the answers land an instance may have
restarted into a new cgroup or been redeployed with a different allowlist.
So the loop applies an answer only to a binding that is still the one it
asked about: same owner, same cgroup, same allowlist. It's the incarnation
check from the state sweep again, in a different costume.

#### Whoever drove the runtime asks it

The deploy worker had just created a container when it asked the loop to
program its network, and the first thing the loop did was ask the runtime to
retain the container's network reference, under the same lifecycle lock the
worker had just released. Then, after the start, the loop asked for the pid,
the log files, the rootless port forward and the address, to write the
adoption record. Every one of those is a runtime call the worker could have
made itself, off the loop, where waiting costs nobody anything.

So now it does. The worker retains the reference and passes the result (or
the error) in the `ApplyNetworkPreStart` op; the loop only checks that it
belongs to this instance's generation and journals it. After the start, the
worker reads everything the record needs into one struct:

```rust
#[derive(Debug, Clone, Default)]
pub(super) struct LaunchEvidence {
    pub(super) pid: Option<u32>,
    pub(super) log_stem: Option<PathBuf>,
    pub(super) rootless_network: Option<RootlessNetworkRecord>,
    pub(super) container_ip: Option<Ipv4Addr>,
}
```

and hands it over with the step that writes the record. A restart's steps do
the same: `Create` comes back as `StepResult::Created { retained }` and
`Start` as `StepResult::Started(Box<LaunchEvidence>)`. The `Box` is there for
size. An enum is as big as its largest variant, so one variant carrying four
fields would make every `Done` and `Cancelled` that big too; boxing it costs
an allocation per start and keeps the rest one pointer wide.

The refused-hold case needed a moment's thought. If the loop refuses a
reference the runtime has already retained, nothing will ever release it,
so it hands it back. Doing that inline would be another runtime call, so a
detached task does it instead. That's safe because a reference names its
generation, and releasing an old generation can't touch a later retain of the
same instance.

#### A budget per turn

Some reads the loop can't hand to anyone: the namespace firewall wants every
instance's cgroup id, a fault wants its targets' pids, retirement wanted the
runtime's view of a network reference (until it didn't; see below). Each is
usually milliseconds. Each can
take seconds behind a create holding the instance's lock. For these we
gave every turn a budget:

```rust
fn begin_turn(&mut self, branch: LoopBranch, detail: Option<&'static str>) -> Turn {
    self.turn_deadline = Some(tokio::time::Instant::now() + TURN_RUNTIME_BUDGET);
    self.loop_meter.begin(branch, detail)
}
```

`TURN_RUNTIME_BUDGET` is 500 ms, measured from the start of the turn, and
every such read in the turn waits until the same instant:

```rust
let deadline = self.turn_deadline();
let reads = ids.iter().map(|id| async move {
    tokio::time::timeout_at(deadline, grill.pid(id)).await.ok().flatten()
});
```

`timeout_at` takes an absolute deadline where `timeout` takes a duration,
and that's the point: ten reads in a row each get what's left of the same
half-second, not half a second each. One detail makes the shared deadline
safe to use: `timeout_at` polls the inner future before it looks at the
clock, so a read that's ready at the deadline still counts. What misses the
deadline fails its step the way a runtime error would, and something tries
again: the tick, every second, for most of them. The namespace firewall
needed a flag to make "something" true (a sync that gave up now marks the
maps stale, and the tick re-syncs until one completes), because a missed
mapping there means a cross-namespace connection the hook lets through.

A budget is a trade, so it's worth saying what it costs. A runtime that is
*always* slower than 500 ms for one of these reads would never get through.
The reads that stayed under a budget are cheap on every runtime we have
whenever nothing else holds the instance: a map lookup, or a small file read
under the instance's lock. Anything that forks a subprocess or waits for a
process to exit went to a task.

#### Start it now, collect it later

Retirement was the awkward one. A retired instance's identity directory has to
go (on Linux that's an `umount` subprocess first, then removing the files and
syncing the parent directory), and its adoption record with it, all *before*
the loop forgets the instance. That "before" is the invariant: an owner must
not disappear while its key material is still on disk. The cleanup sits in
the middle of a sequence the loop owns, and a dozen callers run that
sequence: stops, the tick's deferred retirements, rolling deploys, startup
recovery.

So the step starts the work in a task and waits for it, but only until the
turn's budget runs out:

```rust
let Some((task, started_now)) = self.off_loop_work.task(&key, incarnation, work) else {
    return Err(still_running());
};
let deadline = if started_now { turn_deadline } else { tokio::time::Instant::now() };
let joined = tokio::time::timeout_at(deadline, task)
    .await
    .map_err(|_| still_running())?;
```

On a healthy disk the cleanup finishes in a few milliseconds and the turn
carries on exactly as before. On a struggling one the step fails with
`BunError::StillRunning`, and the caller asks again later: a stop checks back
every 100 ms before it answers anyone, a deploy worker retries its op after a
short sleep, the tick retries a deferred retirement on its next pass. The
next attempt finds the same task in the map, so the work runs once however
many times someone asks, and the steps before it aren't repeated.

Here's the Rust detail that makes this work, and it surprises people coming
from Go's goroutines or Python's tasks alike. `task` is a `&mut JoinHandle`,
and awaiting a `&mut` to a future polls it without taking it. When
`timeout_at` gives up, it drops *its* future, which is the borrow, not the
handle. And even dropping a `JoinHandle` doesn't cancel the task it points to;
the task keeps running and its result waits to be collected. Dropping an
ordinary future cancels it on the spot. The two look identical at the call
site, so this is one of those places where the type tells you what you can't
see.

Each task belongs to the instance's incarnation, its `created_at`. A result
nobody collected (the owner went another way, say) is thrown away when a new
incarnation with the same id asks, and a new incarnation waits until an older
one's work has finished before it starts its own, so an old cleanup can never
delete a new instance's directory.

The same mechanism took two more awaits off the loop. Provisioning an app's
volumes became off-loop work keyed by the spec's volume list, and a snapshot
restore now waits while one is running. And the stage-two leftover: a job rerun
and an execution fence used to settle any in-flight restart step and confirm a
kill, up to twenty seconds, inside one turn. Both now kill through this path.
A rerun also fences the old run first (Stopping, no retries, no probes), so
nothing restarts it while the kill is in flight.

"The steps before it aren't repeated" held for retirement, because its caller
re-enters past the steps it already took. Provisioning broke that promise, and
we found out from a flake. The loop's half of a fresh launch moved the
instance from `Pending` to `Preparing` and *then* provisioned its volumes. On a
loaded machine provisioning outlasted the turn, the deploy worker asked again,
and the second ask tried to move a `Preparing` instance to `Preparing`. The
state machine refused, as it should, and the deploy failed. Two lease tests
caught it about one run in four under CPU load and never alone. The fix is one
guard: a step that can answer `StillRunning` has to be safe to run again from
the top, so the transition only happens when the instance isn't already
`Preparing`. The test that pins it doesn't need any load at all. Under
`#[tokio::test]` the runtime has one thread, so a task spawned during the call
can't have run by the time a turn with no budget left polls it, and the first
ask is `StillRunning` every time.

A day later the budget's cost came due, in exactly the place we'd said it
could (#387). The privileged CI run's OCI interruption qualification restarts
Bun, recovers its containers and stops them, and twice the stop came back as a
500: "the runtime did not answer for the network reference within the turn".
Retiring a stopped instance asks runc which network reference it holds and
then hands it back, and on runc both wait for the instance's lifecycle lock.
Just after recovery the health sweep's and the status reader's state reads
queue for that lock as well, each a `runc state` subprocess. A few of those
in front of you are the whole 500 ms. And the miss was fatal to the stop,
because a stop only waits and retries on `StillRunning`; any other error goes
straight back to the caller.

So both calls moved to off-loop work. That needed one change to the
mechanism: until then every task answered only "done" or "failed", and a read
has to hand back what it read. `OffLoopWork` became generic over the answer:

```rust
pub(super) struct OffLoopWork<T = ()> {
    in_flight: HashMap<WorkKey, InFlight<T>>,
}
```

`T = ()` is a default type parameter. A plain `OffLoopWork` is still the
unit-answer version every existing caller uses, so none of them changed, and
the agent gained a second map, `OffLoopWork<Option<NetworkReference>>`, for
the reads. C++ templates have the same idea; Go generics don't. The
`#[derive(Default)]` it used to have had to go, too. The derive adds a
`T: Default` bound to the impl it writes, even though an empty `HashMap` needs
nothing from `T`, so we wrote the three-line impl by hand.

Now a slow read or release fails the retirement with `StillRunning`, the stop
checks back every 100 ms, and the retry collects the same task rather than
asking runc again. The starvation harness has two new scenarios, a stop whose
network-reference read takes 1.5 s and one whose release does. Both used to
answer with that error. Now both answer `Ok` after the slow call ends, with
the runtime asked once and no turn over budget.

The tests had a copy of the same mistake (#1901). Many of them drive a whole
stop without running the loop, through a test-only `stop_app` that begins the
stop, waits for the exit and finishes it. Outside a turn, the finish waits
10 s for the identity directory's removal. Under a storm of disk flushes on
macOS that removal took longer, the finish answered `StillRunning`, and two
stop tests failed on an answer that means "ask again". The helper now asks
again, as `recheck_stop_later` does for the loop: it calls `finish_app_stop`
with a clone of the same `AppStop` every 50 ms, for up to a minute. Any other
answer comes straight back. A test stalls the removal 10.5 s with the
starvation harness's `LoopStall::ArtifactCleanup` and checks the stop still
succeeds.

Retirement wasn't the only thing asking runc for a network reference under
the budget. When a stop the egress fence relied on fails, the agent fences
the app's execution: it force-kills each instance, but only once the runtime
confirms the instance still holds the address the agent retained for it
(#357). Kill the wrong holder and you've freed an address something else may
already be using. That read waited for the same lifecycle lock, and a miss
did something quieter than a 500 (#393). The fence logged "execution fencing
remains unconfirmed", answered the stop's callers, and left the app running
until a later egress check tried again.

The read now goes the same way, with one twist. It gets a key of its own,
`WorkKey::FenceNetworkReference`, rather than sharing retirement's, so a
retirement and a fence of the same instance can never collect each other's
answer. The interesting part is who asks again. A retirement has a stop
waiting on it, and the stop re-checks every 100 ms. The fence had nobody: it
ran once, inside the failed stop's completion, and whatever it said went
into a log. So the failed stop now stays pending while its fence is still
running. It keeps the failure in a new `failure: Option<BunError>` field,
checks back on the same 100 ms timer, and runs the fence again, which
collects the same tasks. Only when the fence holds (or fails for good) do the
callers hear that the stop failed:

```rust
if let Err(BunError::StillRunning { .. }) =
    self.fence_after_failed_stop(app_name, namespace).await
{
    pending.failure = finished.err();
    self.recheck_stop_later(key, pending);
    return;
}
```

`if let` is a `match` with one arm you care about: the block runs only if the
value fits the pattern, and anything else falls through. Go would write
`if errors.As(err, &stillRunning)`; Rust matches on the variant directly.
`finished.err()` turns the `Result` into an `Option` holding just the error,
which is exactly what the field stores.

The fence keeps its order on the second pass, too. An instance whose kill has
already started passed the address check when it started, so the fence skips
the read for it and goes straight to collecting the kill; an instance still
waiting on its read isn't killed. Inside the fence, `StillRunning` wins over
any other error (`error @ BunError::StillRunning { .. }`, the binding pattern
from Chapter 14), because the caller is about to ask again anyway, and that
attempt reports whatever failure is left.

The fence used to be compiled only with eBPF on Linux, which is why it had no
harness scenario. Nothing in it needs a loaded eBPF program, only the mock
runtime, so test builds compile it everywhere now, the way
`stop_app_unattended` already was. The new scenario fails a stop the fence
relies on, makes the fence's read take 1.5 s, and checks that status still
answers within the budget, that the stop's caller hears about the failure
only after the kill, and that runc was asked once. Before the fix the caller
heard straight away and nothing was killed. A second test pins the order:
when the runtime names a different address, the fence kills nothing.

#### The faults

The fault code was where the five approaches met. A node-kill fault's
container kills nobody waits on, so a task does them. A kill, pause or resume
reads its targets' pids and then signals them; the first version read the pids
under the turn's budget, which kept the turn under a second but, on a slow CI
runner, made a status queued behind it wait for the turn *and* its own pid
reads, 1.47 s in all. So those faults became follow-ups too: the loop picks
the targets, a task reads and signals, and the caller hears once it's done. A
pause that lands after its fault was cleared thaws what it froze, since no
reversal ever will. Delays program a netem
tree inside every caller's network namespace, a handful of `tc` commands per
caller, and doing them one caller at a time added up to most of a second on a
busy node. They now run side by side under the turn's budget, and a caller
cut short is marked `(u32::MAX, Vec::new())`, a restart count no instance has,
so the next pass rebuilds it.

The `ss` that cuts open connections after a drop or partition lands taught us
something. Cutting is best effort, nothing reads its result, so the first
version sent it to a detached task. The privileged CI run disagreed: the
Kubernetes demo injects a partition and immediately asks the frontend to talk
to Redis, and three requests in a row went through, on pooled connections the
cut hadn't reached yet. "Nobody reads the result" isn't the same as "nobody
depends on it"; the caller who hears "partition installed" depends on the old
connections being gone. So the cuts run side by side under the turn's budget,
before the answer, like the delays, and only one that's cut short is retried
from a task.

That "only" still left a hole, and the same test found it twice more (#450).
On a loaded runner `ip netns exec ... ss -K` for three frontends doesn't
always fit in what's left of a 500 ms turn, and the log said so: `agent loop
turn took 502 ms in command (inject_fault)`. The cuts that missed the deadline
went to the retry task, and the answer went out straight away, so the test
fired its cache calls while two frontends' pools were still connected. The
fix is the node-pressure rule again: whoever answers waits. The reconcile now
hands back the cuts that missed the deadline instead of detaching them
(`smoker::network::cut_until` returns a `LateCuts`), and `InjectFault` gives
them, together with its reply, to a task that finishes the cuts and only then
answers. The loop never waits past its budget. The caller waits until the
partition is really in place. A reconcile nobody is waiting on, such as a
health tick picking up a restarted caller, still sends its late cuts off to
finish on their own.

Three releases later the same test failed the same way on the 0.1.6 gate
(#625), with the same `agent loop turn took 501 ms in command (inject_fault)`.
The late-cut code hadn't changed since 0.1.3. What had we missed? A cut
needs a key, and a partition from `frontend` keys each frontend by its
cgroup id, which the runtime names only when asked. The injecting turn asks
under the same 500 ms budget, one frontend after another, and on a loaded
runner runc's answer can take a few hundred milliseconds. A frontend the turn
couldn't name was simply left out: no `fault_connect_map` key, so nothing to
cut and nothing in `LateCuts` to wait for. `InjectFault` answered with one
frontend partitioned, and the health tick a second later (it took 297 ms in
the log) partitioned the other two. Meanwhile their pools served the test's
cache calls.

So the answer waits for the callers too. `local_callers` remembers the ones
whose read ran out of time as pending, and when the fault is keyed by caller
cgroup (`keyed_by_caller_cgroup`: a partition from one app) the injection
hands those callers to a follow-up task, the pattern the kill and pause
faults already use for pids. The task reads their cgroups with a 10-second
patience while the turn's late cuts finish alongside, under `tokio::join!`.
Back on the loop, the agent caches the cgroups, reconciles so they get their
keys, and cuts their connections again. That second cut matters: a health
tick may have keyed them while the task was reading and sent its own cut to
a task nobody waits for. Only then does the caller hear. A caller the
runtime still can't name after 10 seconds (or after three rounds of
restarts) fails the injection, and the agent takes the rule back. A fault
that reaches two frontends out of three isn't in place, and we'd rather say
so than pretend.

The helper that runs one cut has a signature worth a second look:

```rust
fn cut_open_connections(
    cut: &ConnectionCut,
) -> impl Future<Output = ()> + Send + use<> {
```

In Rust 2024, a function returning `impl Trait` is assumed to capture every
lifetime in its arguments, so the future would count as borrowing `cut` and
couldn't outlive it. `use<>` is the capture list, and an empty one says the
future borrows nothing. It holds its own copies of the instance id and the
`ss` arguments, so a task can keep running it after the turn's `cut` is
gone. Go has no equivalent because a goroutine's closure can keep anything
alive. Rust makes you say it.

Node pressure got the most machinery, because its helper takes up to four
seconds to say it's ready and the controller has to stay the single owner of
the helper. The controller moved behind a `tokio::sync::Mutex` shared with the
tasks that drive it. The loop checks a request with `try_lock`, which returns
straight away (an error if a task holds the lock), so the loop never waits for
a helper; a task does the start or the stop with the lock held; and the
`FollowUp::NodePressure` branch answers `InjectFault`, `ClearFault` or the
leader's fence once the helper runs or is gone. Answering *after* the work is
done is the same rule as the cleanup's: a caller who hears "cleared" may rely
on it. The mutex also settles the race you'd worry about, a clear arriving
while a start is still in flight: the clear's task waits for the lock, so it
stops the helper the start just made.

#### What the tests say now

Every harness scenario runs. The nine stage-three scenarios are un-ignored and
pass, and a new one joins them: a job rerun whose previous run takes 1.5
seconds to die answers status within the second, finishes the rerun, and
starts the job exactly once. `grep -rn 'LOOP-INLINE: stage' src/` finds
nothing.

One thing has no scenario, because it only exists with a loaded eBPF
program: DNS re-resolution. (The execution fence used to keep it company,
until #393 gave it one; see above.) Its off-loop half has unit tests instead.
One resolves two allowlists, one of them bad, and checks that the failure
stays with its binding; another checks that an answer applies only to a
binding that hasn't changed owner, cgroup or allowlist.
The off-loop work has tests of its own for the incarnation rule: the same
incarnation finds the task it started, and a new one waits for the old work,
then starts its own and never sees the old result.

And the meter finally has teeth. The V02 checker reads each node's
`bun_agent_loop_turn_seconds_bucket` from `/v1/metrics` at every settle and
heavy check. A histogram counts cumulatively, so `+Inf` minus `le="1"` is the
number of turns over the budget since the process started, and the checker
fails the tier on any increase since its last look. A bun that restarted
starts its counters from zero. The checker first noticed that the way its
resource trends do, by the pid and image changing, and then counted each
branch from zero. That was wrong for a branch the new process hadn't run
yet: it exports nothing, so the newest sample in the window was still the
old process's, and the 0.2.1 final tier reported an old slow `deploy_op`
turn a second time after the whole-cluster restart (#1261). Now the checker
remembers the last scrape it counted per branch and adds up only the scrapes
after it, the way Prometheus's `increase()` does: a count going down is a
new process, whose turns all count, and an old scrape repeated adds nothing.
The finding says which bucket the
worst turn landed in, `1 deploy_op turn(s) over the 1 s budget, the worst
between 2.5 and 5 s`, and Bun's own log line from the meter says which op it
was.

Then 0.2.3's day run failed on `1 follow_up turn(s) over the 1 s budget, the
worst between 1 and 2.5 s` on node 3, and Bun's log had no line for it (#1419).
The fifteen minutes of journal kept with the failure held fourteen lines, the
slowest turn among them 273 ms. Nothing was rate-limiting the slow-turn line:
it's a plain `eprintln!` on every turn over 250 ms. So either a turn finished
without being logged, or no turn was slow.

The scrapes settled it. Across the run's 182,000 samples of the histogram, on
every node and branch, `+Inf` minus `le="1"` was never above zero. Once, at
05:10:08 on node 3, it was *below* zero: `le="1"` said 105,877 and `+Inf` said
105,876. A cumulative histogram can't do that. The old `samples` read the turn
count first and the buckets after, from another thread while the loop kept
finishing turns. One short turn landed between the two reads, so it was in
the bucket and not in the count. The checker then saw "over the budget" go
from 0 to -1, which looks like a count going down, so it decided Bun had
restarted and remembered -1. Ten seconds later an honest scrape said 0, an
increase of one. That's the phantom turn, and replaying failure 30's own
samples through the checker reproduces its finding word for word.

The fix makes a scrape one reading. There's no separate count any more: a
turn past 10 s goes in the extra bucket, `counts()` loads every bucket once
into a plain array, and `+Inf` and `_count` are that array's sum. Each bucket
can still be a moment older or newer than its neighbour, but cumulative sums
of one array can't decrease and can't exceed their own total, so `+Inf` minus
`le="1"` only ever counts turns that really landed above a second.

```rust
fn counts(&self) -> [u64; BUCKET_BOUNDS.len() + 1] {
    std::array::from_fn(|bucket| self.buckets[bucket].load(Ordering::Relaxed))
}
```

`std::array::from_fn` builds a fixed-size array by calling the closure once
per index, which is how you fill an array from a computation without first
making a dummy array to overwrite. The checker got the matching guard: a
scrape with `le="1"` above `+Inf` is no evidence either way, so it's skipped,
which keeps older binaries' torn scrapes from failing a tier.
`a_scrape_racing_finished_turns_is_one_consistent_histogram` finishes turns on
one thread while another scrapes 20,000 times and requires every scrape to be
consistent; the old code tore 19,800 of them.
`test_a_torn_scrape_is_not_a_slow_turn` replays node 3's three scrapes.

Looking back over the whole arc, the lesson isn't about `select!` at all. We
spent a dozen PRs arranging the order in which slow things waited, and three
stages making sure nothing slow waits there. A priority order decides who
suffers; a budget decides that nobody does. The single owner survived all of
it, and so did every invariant that leans on it, because in every case above
the loop still makes the decision and only the waiting moved.

#### A timeout is not a budget

The gate caught its first one in the 0.1.3 final tier, eight hours into the
soak, during the graceful whole-cluster stop and start: `1 health_tick
turn(s) over the 1 s budget, the worst between 1 and 2.5 s`. Node 1's own log
was more precise: `agent loop turn took 1008 ms in health_tick`, three
seconds after the process started. That made it the first tick of the new
process.

Nothing survives a reboot, so adoption found every record's runtime gone and
deferred each cleanup as a startup retirement. The first tick drives the
first one, and part of a retirement is asking the leader to confirm that no
node still routes to the instance's address. Node 1 came back first. Raft
remembered node 2 as leader, and node 2's VM was still booting, so the
request had nobody to answer it. The agent already sent that request from a
task, so a slow leader couldn't hold the loop for the client's whole 10 s.
But a fresh request still waited a while for its answer, in case the leader
was quick:

```rust
outcome = tokio::time::timeout(PRODUCER_RELEASE_WAIT, &mut *pending) => outcome,
```

`PRODUCER_RELEASE_WAIT` is one second, and so is the turn budget. One second
of waiting plus 8 ms of work is the turn the gate saw. The harness scenario
that reproduces it starts an agent with one startup retirement and a leader
that takes 2.5 s to answer. Before the fix its worst turn was 1006 ms.

The inline-await rule had let this through, along with two inventory reads
on the same path (one second and five). Each had a `tokio::time::timeout`
around it, and the rule accepted any timeout at all. That's the hole: a
timeout bounds one await, but a budget bounds the whole turn. So the rule now
accepts only `timeout_at` whose deadline expression names a deadline, which
in practice means the turn's. A fixed `timeout`, even a short one, needs a
`LOOP-INLINE` tag that says why it fits. The rule also looks inside `select!`
now, because the producer release's wait sat in one of its arms, where the
checker never looked.

The fix is a pattern we already had. The wait ends at whichever comes first,
its own patience or the turn's deadline:

```rust
let deadline = (tokio::time::Instant::now() + PRODUCER_RELEASE_WAIT)
    .min(self.turn_deadline());
```

`Instant` implements `Ord`, so `.min` works on it as it would on two
integers. Outside a turn, during startup adoption, `turn_deadline()` is ten
seconds away and the old one-second wait still applies. The inventory read
does the same inside `runtime_inventory`, so every caller on the loop gets
it. A wait that runs out returns "producer release awaits leader
confirmation". The request carries on in its task, the next tick collects
the answer instead of asking again, and the retirement finishes. The
scenario checks both halves: no turn reaches the second, and the port comes
back once the leader answers.

One line had to move for the borrow checker. The first version computed the
deadline right before the `select!`, after this:

```rust
let pending = self.producer_releases.entry(execution.clone()).or_insert_with(..);
```

`pending` is a mutable borrow into `self.producer_releases`, and it lives
until the `select!` awaits it. `self.turn_deadline()` is a method on `&self`,
so it borrows *all* of `self`, including the map that `pending` points into.
Rust refused (error E0502), because a shared borrow of the whole would
overlap a mutable borrow of a part. Reading a field directly, as
`self.shutdown.cancelled()` does in the same `select!`, is fine: the compiler
tracks disjoint fields separately, but it can't see inside a method call. So
the deadline is now computed before the `entry` call, while nothing is
borrowed. In C or Go that ordering wouldn't matter. In Rust, the order of
borrows is part of the code.

The stricter rule found two more five-second waits that a turn can reach.
One journals a backend publication and the other resolves an egress
allowlist before an instance starts. Moving either one onto the turn's
deadline would change what a miss *does*: a failed publication costs a
restart attempt, and a DNS timeout starts the instance deny-all. So they
carry tags naming #419, which moves them off the loop properly.

A day later the new slow-inventory scenario failed once, in the release
candidate's coverage build: `the worst loop turn took 1.031124606s in
health_tick`. The fix looked suspect at first. Was something in the tick
still waiting past the deadline? The log answered that. Two turns had taken
500 ms each, which is the deadline doing its job while the inventory was
slow. The 1031 ms turn came after the test made the inventory fast again: it
was the turn that *completed* the retirement. Counting showed why it was
slow. Completing a startup retirement journals it with four fsync'd persists
(two to release the network reference, two to retire the discovery service).
On a macOS laptop each takes about 10 ms. On a CI runner busy with a
coverage build of the whole suite they took around 250 ms each.

That's within the rules: persists may stay inline as long as a disk taking
150 ms a write keeps every turn under budget, and four of those are 600 ms.
But nothing had checked it. The harness's slow disk stalled the job ledger
and instance records, not the discovery journal. So the stall now covers the
journal and the egress owners too, and a new scenario completes a startup
retirement on that slow disk. Its completion turn takes 663 ms: four
150 ms persists and the work around them. The two slow-work scenarios now
judge only the turns that meet the slow work, and they judge them harder.
The inventory stays slow for 30 s rather than 2.5, and every turn has to end
within 250 ms of the turn's deadline, not merely under a second. A turn that
waited out the slow work, or sat out a fixed one-second timeout, fails by a
wide margin. A slow disk under the completion turn no longer has a
31 ms gap to fall into.

#### The last two tags

That left the two five-second waits tagged for #419. The obvious move was
the one we'd just made everywhere else: wait until the turn's deadline, fail
with `StillRunning`, and let the caller ask again. Look at the callers,
though, and it gets ugly. The publication's inventory read sits at the end of
`finish_fresh_instance` and `restart_after_start`, after they've moved the
instance to `HealthWait` and added its backend to the service map. Asking
again means redoing half a step that was never meant to run twice, and a
restart that fails here goes through `record_failed_restart`, which spends
one of the instance's attempts. We'd be trading a slow turn for a burned
restart.

So we asked a different question. What does the publication actually need
from the inventory? One fact per backend: the generation of the execution
the runtime ran, for launches that hold no address of their own (process
workloads and rootless runc). The discovery journal records it so recovery
can tell that execution from a later one. And that fact only changes when
something starts the instance. Whatever starts it, a deploy worker or a
restart step, has just talked to the runtime and can wait as long as it
likes. It's the "whoever drove the runtime asks it" pattern again, so
`LaunchEvidence` grows one more field:

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) enum LaunchExecution {
    #[default]
    Unrecorded,
    Generation(RuntimeGeneration),
    Unknown(String),
}
```

`#[default]` on a variant tells `#[derive(Default)]` which variant
`LaunchExecution::default()` returns. A fieldless variant is the only kind
it accepts. `LaunchEvidence` derives `Default` too, and it can only do that
if every field's type implements `Default`, so the enum has to.

The three variants are the three answers the old read could give: nothing to
record (the runtime can't list its launches, or this one holds an address
the journal tracks separately), a generation, or "couldn't tell". The loop
keeps the generations in a `HashMap<InstanceId, RuntimeGeneration>` when it
records the launch, and adoption fills it from the inventory it reads at
startup anyway. `persist_discovery_publication` looks backends up in that
map. It doesn't touch the runtime at all now.

Failure stays where it was. An inventory the step couldn't read within its
five seconds comes back as `Unknown`, and while the journal is on,
`record_launch_execution` refuses the step with the same "publication
runtime inventory timed out" the old read produced. A wedged runtime still
fails the deploy or the restart. What changed is *where* the five seconds
are spent: in the step's task, not inside a turn everyone else is waiting
behind.

"A wedged runtime still fails the deploy" turned out to be too broad. The
0.4.1 rehearsal soak rolled a WebSocket app, `soak-ws`, on a node that was
also running the jobs tier, and the roll failed in under a second (#3270):

```
RolloutFailed on rb-f71dce01a978-1: cannot restore workload ownership:
publication container default__executor-45dba477a9b61e98de4b192e4c33c706-14
state unavailable: .../runtime-routes/default__executor-...-14.json:
record replaced too often while reading
```

Why would a WebSocket app's deploy care about a job executor? Because the
inventory lists every launch on the node, and on a node that runs both host
processes and containers each launch has a route record in
`runtime-routes/` saying which runtime owns it. Reading the inventory reads
all of them. A job executor's slot starts a fresh runtime generation for
every task, and each one rewrites the slot's route three times: created,
committed, retired. Each write is a real change, so there was nothing to
skip on the writer's side. At thousands of jobs a second, a slot's route is
replaced every few milliseconds.

Route records are read with `Access::Exclusive`, which insists on a mode
`0600` file with exactly one hard link. A record replaced by `rename` after
we opened it has no links left, so the reader opens the new one and checks
again. It used to do that eight times and then give up, and on a loaded
host eight replacements fit in one read. The bound was a count when it
should have been a time. `open_validated` in `src/durable.rs` now keeps
reopening for up to two seconds, pausing between tries, 1 ms at first and
doubling up to 32 ms, so the reader doesn't spin, and its next open lands
somewhere else in the writer's cycle:

```rust
if access == Access::Exclusive && metadata.nlink() == 0 {
    if started.elapsed() >= patience {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "record replaced too often while reading",
        ));
    }
    std::thread::sleep(pause);
    pause = (pause * 2).clamp(Duration::from_millis(1), REPLACEMENT_PAUSE_CEILING);
    file = open_record(path)?;
}
```

`std::thread::sleep` would be a bug in async code, and the blocking-call
rule would catch it. This is a synchronous function, and every caller runs
it on Tokio's blocking pool, so the pause holds one of those threads, never
a runtime worker. `Duration::clamp` keeps the pause between its two
bounds, which also lifts the first pause from zero to 1 ms.

That fixes this record. The other half is that one failed read, of a record
that has nothing to do with the app, shouldn't fail a rollout at all. So
`LaunchExecution::read` now treats a failed inventory read the way the
finalise turns treat a slow one: as unknown for now, not wrong. It asks
again, pausing 20 ms and doubling up to 500 ms, until its five-second
deadline. A runtime that keeps failing still comes back as `Unknown` and
still fails the step; a record caught mid-replacement costs a few
milliseconds instead of a rollback.

Two tests pin the record read. `a_record_replaced_many_times_in_a_row_is_still_read`
replaces the record thirty times, once before every check, which the old
count of eight refused. `reads_never_fail_while_a_writer_replaces_the_record_in_a_tight_loop`
is the soak's race with a real writer thread renaming as fast as it can
while the test reads two thousand times. The rollout side is
`a_rollout_completes_when_an_inventory_read_fails_for_a_moment`, which fails
the next two inventory reads during a rolling and a blue-green deploy.
Before the fix both rolled back.

The egress allowlist went the same way. The deploy worker resolves it right
after it retains the network reference, and the restart's Create step does
the same after `create`. Both hand the loop an `EgressResolution`:

```rust
pub(super) struct EgressResolution {
    pub(super) allow: Vec<String>,
    pub(super) destinations: Vec<crate::sesame::egress::EgressDestination>,
}
```

It carries the allowlist it resolved, not just the answer. A redeploy could
change the spec between the worker's lookup and the loop's turn, and
programming the new allowlist with the old answer would start the instance
deny-all for no reason anyone could see later. So `program_egress_pre_start`
compares the two and refuses a mismatch outright. A DNS failure still starts
the instance deny-all, as it always did, because that's a choice the
re-resolution loop is there to repair. A timing miss on the loop no longer
can.

Both payloads travel inside enum variants, `DeployOp::ApplyNetworkPreStart`
and `StepResult::Created`, as `Box<EgressResolution>`. An enum in Rust is as
big as its largest variant, so one variant with two `Vec`s inline would make
every `DeployOp` that big, including the many that carry a reply channel and
little else. `Box` puts the payload on the heap and leaves a pointer in the
variant. Clippy's `large_enum_variant` lint exists to point this out.

There's a small trick in how the harness reaches the lookup. The resolver
the worker gets is a struct with one field, and that field only exists in
test builds:

```rust
#[derive(Debug, Clone, Default)]
pub(super) struct EgressResolver {
    #[cfg(test)]
    pub(super) stalls: std::sync::Arc<super::LoopStalls>,
}
```

`#[cfg(test)]` works on a single field as well as on a whole item. In a
release build `EgressResolver` is an empty struct, which costs nothing, and
the code that builds one also writes `#[cfg(test)]` on the matching field
initialiser. In a test build the scenario sets `LoopStall::EgressDns` and
the worker's lookup takes 2.5 s.

Each move has its scenario. `status_answers_while_a_restart_reads_a_slow_launch_inventory`
crashes a replica with the journal on and the inventory taking 2.5 s, then
waits long enough for the restart step's read *and* the publication after
it. Put the old inline read back and it fails with `the worst loop turn took
2.520421584s in restart_step`. `status_answers_while_a_deploy_resolves_an_egress_allowlist`
deploys an allowlisted app with DNS taking 2.5 s. That one can't fail on the
old code in this harness: the loop only reached the lookup with eBPF hooks
attached, which the mock agent doesn't have. What it guards is the new
design, that the lookup stays in the worker. The loop rule guards the rest,
and with both tags gone it has nothing left to excuse but locks, persists
and one short sleep.

#### Four writes, two ticks

The 663 ms completion turn from the slow-disk scenario had a follow-up
(#422): at 250 ms a write, four persists would pass the budget. Turning the
scenario up to 250 ms should have failed. It passed, twice in a row, at
530 ms a turn.

The turn's deadline was hiding it. Releasing the network reference journals
two writes, then the artifact cleanup starts off the loop and waits only
until the deadline. Two 250 ms writes use up the 500 ms runtime budget, so
the cleanup misses it and answers `StillRunning`, and the other two writes
land on the next tick. The split was an accident of arithmetic. At 240 ms a
write the first two leave a few milliseconds, the cleanup makes it, and all
four share a turn of nearly a second. No timing in a test would pin that
down reliably.

So the new test doesn't time anything. `LoopStalls` counts how often each
stall's await is reached, slow or not, and
`a_startup_retirement_journals_at_most_two_writes_a_tick` drives the
retirement by hand, one simulated turn at a time, counting persists per
tick. Before the fix it printed `[4]`. The fix is one line in spirit: the
tick that completes the last retirement returns, and the discovery recovery
(the other two writes) runs on the next tick, where `drive_startup_retirements`
already called it for an empty queue. Now it's `[2, 2]` whatever the disk
does. The slow-disk scenario stays at 250 ms, and it now waits for the
`discovery:startup-cleanup` readiness to turn ready before judging, because
the port goes back a tick before the last writes.

Driving turns by hand has its own trap, which a loaded laptop found weeks
later (#761). The test ran ten ticks back to back. The first asks the leader,
a little HTTP server on the test's own runtime, to confirm the release, and
waits only until the turn's deadline. When the machine was busy enough that
the answer came later than that, the next nine ticks each found the request
still in flight and returned at once, as they should, and all ten were over
in microseconds: `[0, 0, 0, 0, 0, 0, 0, 0, 0, 0]`, "never finished". The live
loop runs a health tick a second, and the leader's answer arrives in the gap.
So the test now leaves a gap too, 100 ms between ticks, and keeps going until
the retirement finishes or 20 seconds pass. It still counts per tick, which
is the promise. A second test makes the leader answer after 750 ms, past the
turn, so the slow case runs every time instead of only on a busy machine.

The gap modelled one part of the loop and not another, and that showed up
once 0.2.4 changed what a tick does with a slow write (#1394). Since #1336,
discovery recovery on a health tick waits for a journal write only until
the turn's deadline. If the write is still running, it goes on off the loop
and the tick answers `StillRunning`. In the live loop, a separate branch of
the `select!` takes the write back when it lands. The hand-driven ticks had
no such branch. A loaded CI runner let the service retirement's second
write, the removal, outlast tick two. Every tick after that found the write
still in flight, so the 20 seconds ran out at `[2, 2, 0, 0, ...]`. Before
0.2.4 the next tick waited the write out itself, which is why the harness
had never needed a landing turn. Now it takes one between ticks whenever a
write is in flight, as the loop would. A third test holds every journal
write for 300 ms, three fifths of the turn budget, so each tick's second
write always goes off the loop. It still counts four writes, at most two a
tick.

That third test failed once more, on a Mac at a load of about 45, with
`[2, 0, 1, 0]`: the retirement finished, but the count came to three
(#1625). The count was the bug. `LoopStalls::hold` counted a write inside
the task the write runs in, and a `#[tokio::test]` runtime has one thread,
so that task runs only when the tick yields. A tick whose first write woke
the loop late has a deadline the timer has already passed. The second
write's `timeout_at` then fires as it's registered, without yielding, and
the tick ends with the write's task never polled. The write was counted
later, in the gap between ticks, where nobody was counting. A test that
starts a write with such a deadline reproduces it every time. Now
`LoopStalls::reach` counts the write, and reads how long to stall it,
where the tick starts the write, and the task only sleeps:

```rust
#[cfg(test)]
let stall = self.loop_stalls.reach(super::LoopStall::Persist);
let mut task = tokio::spawn(async move {
    #[cfg(test)]
    if let Some(stall) = stall {
        tokio::time::sleep(stall).await;
    }
    journal.persist(next).await
});
```

`stall` is an `Option<Duration>`, which is `Copy`, so the `async move`
block takes its own copy and nothing is borrowed from `self` across the
spawn.

A day later the same trap caught a third test, in a different place
(#1396). The scenario that publishes a thousand-service view drove its
consumer-sync turns by hand, one step a turn, and measured each turn's CPU
time. On the runner, one step's journal write took a little over 500 ms,
so it went on off the loop, and the harness took the next step at once.
That step refused with "a consumer journal write is still in flight", which
is right: the live loop takes no step while a write is in flight, and its
landing branch takes the step's remainder once the write has landed.
Rather than patch the third test as we had the first two, we looked for
every hand-driven turn that expects a write to finish inside it, and gave
the harness two helpers that do what the loop does. One takes the next
consumer-sync turn, or the landing turn if a write is in flight. The other
asks again, as a deploy worker or a stop does, landing the write in between
whenever the answer is `StillRunning`. Five more scenarios had the same
latent bug. A new test holds every journal write for 600 ms, past the
deadline, so the landing path runs on every run instead of only on a slow
disk, and the two scenarios whose writes fail off the turn now hold their
retry's write past the deadline too.

#### One write a turn

Two writes a tick held for a week. Then the 0.1.4 candidate's compressed
soak ran on a hosted runner, three 2-vCPU VMs sharing one disk, and failed
on nothing but the turn budget (#505). Every slow command turn in every
journal had the same name: `sync_cluster_consumer`, 300 to 700 ms through
setup, and then this after the leader kill:

```
12:44:12 node-2 bun: agent loop turn took 1095 ms in command (sync_cluster_consumer)
```

The code hadn't changed since 0.1.3, and the catalogue was three services.
Nothing in that path scales with it. What the turn histograms did show was
that 116 of node 2's 159 command turns finished within 10 ms, and a consumer
sync arrives with every placement poll and reads the runtime inventory every
time. So the read wasn't it, at least not usually. The slow syncs were the
ones that changed the view,
and changing the view is where the journal comes in. Publishing a new view
writes it as `Publishing` before the kernel sees it, then `Active`, then a
compacted history once the requests holding older views have let go. Three
fsync'd writes, each of them a temporary file, an `fsync`, a rename and an
`fsync` of the directory. A node's first answer after a restart is worse:
`Withdrawing`, `Withdrawn`, the receipts it proved, `Publishing`, `Active`.
Five. At roughly 400 ms a write on that disk, both add up to the journals.

Persists were allowed inline (decision 2 of #351) only while a slow disk
kept every turn in budget, and here it didn't. (0.2.8 dropped the
allowance altogether; see "What the watchdog caught" below.) The scenario that shows it,
`status_answers_while_a_consumer_sync_journals_to_a_slow_disk`, recovers a
consumer, sets `LoopStall::Persist` to 400 ms and sends two leader answers.
On the old code a status queued behind the first one took 2.08 s.

Moving the journal itself off the loop would mean a discovery journal that's
somewhere else for a while, and some forty places read it. So the sync
became a sequence of steps instead, one write each, and the loop takes them
on separate turns:

```rust
enum ConsumerStep {
    Withdraw(ConsumerPublication),
    ProveReceipts(ConsumerPublication),
    Publish(ConsumerPublication),
    Activate,
    Compact,
}
```

A Rust enum variant can carry data, so the step knows which view it's
publishing without a separate field that may or may not be set. The step
reads the journal afresh each time, so a receipt the leader confirmed between
two steps stays confirmed. The loop holds the sync that's under way, and the
leader's reply channel with it, and answers after the last step. That's also
when the view lease is renewed, exactly as before. A view installed a turn
earlier after a lapse can't route anywhere it shouldn't meanwhile, because the
kernel enforces the lapsed lease until then.

Two `select!` branches drive the steps:

```rust
_ = std::future::ready(()), if self.consumer_syncs.step_first() => { ... }
// ... deploy ops, then commands ...
_ = std::future::ready(()), if !self.consumer_syncs.is_idle() => { ... }
```

`std::future::ready(())` is a future that's already finished, so the branch
fires as soon as its `if` guard holds. The first branch sits above deploy ops
and commands but stands aside for one turn after each step, and the second,
below commands, takes the step when nothing else is waiting. Steps and
commands take turns, so a burst of either can't hold the other back.

Splitting the turns opened a gap the single turn never had. Between
`Withdrawn` and `Publish`, other turns run, and a stop that asks
`own_view_names` whether any view still names its instance would hear "no"
from a journal that says everything is withdrawn. The view about to be
published was built before, though, and might name it. So `own_view_names`
also asks the step that's under way. `a_local_address_stays_held_between_a_withdrawal_and_its_publication`
checks exactly that.

As with #422, the guard that doesn't depend on the disk counts.
`a_consumer_sync_journals_at_most_one_write_a_turn` drives both syncs one
step at a time and checks the writes per turn: `[1, 1, 1, 1, 1, 0]` for the
recovery's answer (the last step compacts a history that's already one view
long) and `[1, 1, 1]` for a changed view, in the same order as before. The local republication that runs at the end of a turn after a
health change takes the same steps, and a turn that took a step leaves it
for the next one.

One write a turn turned out not to be the whole rule. The 0.1.5 candidate's
compressed soak failed on a single turn (#603):

```
21:38:28 node-1 bun: agent loop turn took 1092 ms in command (sync_cluster_consumer)
```

It was node 1's first sync after a leader-kill fault restarted its bun, on
a loaded runner. That node's syncs before the restart took 290 to 800 ms.
The steps were doing their job, so what was still in that command turn? The
first step. It builds the candidate view, and to build it, it reads the
runtime's whole launch inventory: for runc, the intent journal, one file per
launch, from a disk the restart had just left cold, behind a reader that
admits one read at a time. Then it journals `Withdrawing`. One slow read and one slow write, back to back.

So the rule became one *slow await* a turn, and the read got a step of its
own:

```rust
enum ConsumerStep {
    Journal {
        publication: ConsumerPublication,
        withdrawals: Vec<EndpointWithdrawalInstruction>,
    },
    Withdraw(ConsumerPublication),
    // ...
}
```

`Journal` uses the other way a Rust enum variant can carry data: named
fields, like a struct, instead of a tuple. The first step now only builds
the candidate, and `Journal` does what came after it: it records the
answer's withdrawal obligations and journals the first change, reading the
journal afresh like every other step. A command turn doesn't even take the
first step any more. `request_consumer_sync` queues the answer and returns,
and the end-of-turn republication queues too, so neither adds an inventory
read to a turn that may already have journalled something. The candidate
counts in `own_view_names` from the moment it's built, for the same reason
the view between `Withdrawn` and `Publish` does.

The test counts the read as well as the writes. `LoopStall::RuntimeInventory`
counts every inventory read without slowing it (`MockGrill`'s inventory
delay does that), and `the_first_consumer_sync_after_a_restart_takes_one_slow_await_a_turn`
publishes a view, drops the agent, recovers a new one from the same journal
and sends the first answer. Before the change its turns were
`[(1, 1), (1, 0), (1, 0), (1, 0), (1, 0), (0, 0)]`, as (writes, reads); the
first one is the soak's 1092 ms. Now no turn has more than one of the six.
The price is a turn or two of latency on each answer, which a two-second
placement poll doesn't notice.

#### Counting instead of timing

The same day, the oldest slow-disk scenario,
`status_answers_while_every_persist_waits_on_a_slow_disk`, failed once on a
hosted macOS runner (#508): `agent loop turn took
1109 ms in restart_step`. At 150 ms a persist, that sounds like seven writes
in one turn. So we counted them. `LoopStalls` now keeps a count per turn as
well as a total (`begin_turn` clears it, and `hold` remembers the most any
turn reached), and the restart's turn makes exactly one persist. Seven
writes would have been a bug to split. One write and a second of something
else is the runner: the turn also pays for the record's real fsyncs, and on
macOS `sync_all` is `F_FULLFSYNC`, which flushes the drive's cache and queues
behind every other test process doing the same.

The scenario was timing a disk it doesn't control. The slowed persist exists
to stand in for that disk, so the verdict now counts persists instead: no turn
may make more than two (`MOST_PERSISTS_IN_A_TURN`, the rule #422 settled on),
and status must still answer. That's stricter than the stopwatch, not
looser. Put three persists into the record write and the new verdict fails
straight away, while the old one would have passed: every turn came in under
500 ms.

The consumer-sync scenario from #505 had the same stopwatch, and the next
day it failed the same way (#585): a status took 1.39 s behind a changed
view on a hosted macOS runner. A status may wait two turns, each holding one
400 ms slowed journal write, so the host's real fsyncs had about 200 ms of
the budget left, and they took about 570 ms. It now counts too: status must
answer, and no turn may journal more than one write. Run two sync steps in
one turn and it fails straight away, with a worst turn of 840 ms that the
stopwatch would have passed.

#### Which step, which await

One write a turn held through 0.1.6. Then the 0.2.0 candidate's fast soak
failed one settle check on two nodes at once (#890):

```
12:48:16.783 node-1 bun: agent loop turn took 1902 ms in follow_up (consumer_sync)
12:48:16.692 node-3 bun: agent loop turn took 1880 ms in follow_up (consumer_sync)
```

Both turns started within a tenth of a second of each other. Node 2's bun had
been killed and restarted two and a half minutes earlier, so its services
coming back into the catalogue probably changed the view every node consumes,
and the leader's next answer took nodes 1 and 3 through the same steps
together. That much fits. What doesn't follow from the log is where 1.9 s
went, because `consumer_sync` names seven steps, and two of them do more than
journal. A step that installs a view also writes each service's kernel entry
under the eBPF handle's lock (which job tasks, fault injection and traces
share), rebuilds the routing table and reconciles the namespace firewall.
The firewall's runtime reads already stop at the turn's deadline. A fsync
doesn't, and nor does a lock.

The obvious suspect was the view's size, since the leader sends the whole
catalogue. So we measured it first. Two thousand services with three
backends each, published to a recovered consumer and then republished with
every backend moved, took at most 240 ms a step in a debug build on a laptop,
real fsyncs included. The soak runs a handful of services. That isn't it,
and `a_large_consumer_view_change_takes_each_turn_well_within_the_budget`
keeps it that way: every turn, less its journal write, must stay under half
the budget.

Or it did, until a Mac running several agents' builds failed it with turns
of 500 to 700 ms (#1140). Wall clock is the wrong ruler for "what the view's
size costs": a turn that spends 40 ms working and 600 ms waiting for a core
looks just like one that works for 640 ms. So the test now asks the kernel
how much CPU the process used across each turn, with `getrusage`:

```rust
fn process_cpu_time() -> std::time::Duration {
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let status = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) };
    assert_eq!(status, 0, "getrusage failed");
    // user time plus system time, from two `timeval`s
}
```

Both `unsafe` blocks carry a `// SAFETY:` comment in the source, cut here.
`std::mem::zeroed` makes a value whose bytes are all zero. That's undefined
behaviour for a reference or an enum, so the compiler can't vouch for it,
but `rusage` is a C struct of integers, and zero is a fine integer.
`getrusage` is a C function, and every foreign call is `unsafe` because Rust
can't check what the other side does with the pointer. User plus system time
counts the loop's own work and any blocking-pool work it waited for, and none
of the waiting. Instrumented under the load that failed it, the old verdict
would have failed 33 runs out of 120, while no turn used more than 116 ms of
CPU. Now each turn must use less than half the budget in CPU time. A mutant
that adds two seconds of arithmetic to every turn fails it at once, and 240
loaded runs passed.

That leaves the disk, the lock and the host. The same second, node 2 logged
a 489 ms snapshot turn and node 3 an executor that "did not retire within
1s", on three VMs sharing one Mac's disk while the leader ran a job campaign.
It smells like a host-wide stall, but a smell isn't a measurement, so this
time we made the log line carry one. A turn is now named after its step, and
the meter keeps what the turn's slow awaits took:

```
bun: agent loop turn took 1902 ms in follow_up (consumer_sync/journal): journal write 1400 ms, kernel lock wait 3 ms, view install 6 ms, firewall sync 480 ms
```

(Those numbers are illustrative. The real ones arrive with the next soak.)

The parts are a small enum, `TurnPart`, and the meter keeps two arrays of
atomics indexed by it: total nanoseconds and how often the turn reached each
part. `begin` clears them, so each turn starts empty, and the slow-turn line
lists only the parts the turn reached:

```rust
fn snapshot(&self) -> [Option<Duration>; TurnPart::ALL.len()] {
    TurnPart::ALL.map(|part| {
        (self.reached[part.index()].load(Ordering::Relaxed) > 0)
            .then(|| Duration::from_nanos(self.nanos[part.index()].load(Ordering::Relaxed)))
    })
}
```

`[T; N]::map` turns one fixed-size array into another of the same length,
and `bool::then` turns `true` into `Some(..)` and `false` into `None`, so a
part the turn never reached reads as `None` rather than as zero. Why atomics,
when only the loop writes them? Because the meter is shared through an `Arc`
with the metrics collector, and anything reached through an `Arc` from
several tasks must be safe to touch from several threads. An `AtomicU64` is,
and costs no lock.

The lock wait needed one more trick. Every kernel write took the lock inline
with `handle.lock().await`, and timing it means wrapping that in a method:

```rust
pub(super) async fn lock_kernel<'a>(
    &self,
    handle: &'a tokio::sync::Mutex<OnionEbpf>,
) -> tokio::sync::MutexGuard<'a, OnionEbpf> {
```

The `'a` is a lifetime parameter: it says the returned guard borrows from
`handle`, and from nothing else. Leave it out and Rust's elision rules give
the guard the lifetime of `&self` instead, which is wrong twice over. The
guard really borrows `handle`, so the method wouldn't compile, and a guard
that borrowed `self` would stop the firewall sync from writing to `self`'s
fields while it holds the lock. Naming the lifetime tells the compiler
exactly which borrow the guard keeps alive.

`each_consumer_sync_turn_names_its_step_and_times_its_slow_awaits` drives a
recovery's first answer one step a turn, through the same
`begin_consumer_sync_turn` the loop calls, and checks the names in order
(`candidate`, `journal`, `withdraw`, `prove_receipts`, `publish`, `activate`,
`compact`), that every step with a write timed one, that the candidate timed
its inventory read, and that `publish` timed its install and firewall sync.
Issue #890 stays open until a soak's log line says which part it was.

The next candidate's soak showed why the line matters. Its build predated
this change, and node 3, about 11 s after the soak killed its Bun
mid-deploy, took one `consumer_sync` turn of 5,292 ms. No other turn in the
journals the harness kept took more than 510 ms. The view had five apps and
the node three job runs in flight, so size was ruled out again. The
inventory read and the firewall's cgroup reads both stop at the turn's 500
ms deadline, so neither can account for five seconds. That leaves the fsync,
a lock, or a runtime thread that didn't get to the loop. The new line
separates them: it shows which timed part took the time, and if none of them
did, then it was something the line doesn't time.

#### Letting the write go on without the loop

The line paid for itself on the first soak that carried it. About 11 s after
the soak killed node 3's Bun, its journal said:

```
08:20:54 bun: agent loop turn took 1575 ms in follow_up (consumer_sync/journal): journal write 1574 ms, kernel lock wait 0 ms, view install 0 ms, firewall sync 0 ms
08:20:55 bun: agent loop turn took 883 ms in follow_up (consumer_sync/activate): journal write 883 ms
```

1,574 of 1,575 ms was the fsync. Not the lock, not the view, not a starved
runtime thread (that would have shown turn time no timed part explains).
That host turned out to be overloaded by builds running beside the soak, and
the next candidate's slow turns, up to 6 s, came only on a node whose disk
the jobs tier throttles to 20 IOPS on purpose. Both are the harness's doing,
not the product's. But both say the same thing about the product: a consumer
step holds the loop for as long as one write takes, and nothing bounds that.
Commands, status and ticks wait the whole time. One write a turn (#505) and
one slow await a turn (#603) cap how many writes a turn waits for. Neither
caps the write.

What can't change is the order. The journal records a view before the kernel
sees it, so that after a crash, recovery knows everything that may be
exposed. Taking the write off the loop mustn't let the install overtake it.

So a step waits for its write the way retirement waits for its disk work
([Start it now, collect it later](#start-it-now-collect-it-later)): until the
turn's runtime budget runs out, and no longer. The persist now runs in a
task of its own, and the step hands the turn's deadline to
`tokio::time::timeout_at`. A healthy disk lands the write well inside the
500 ms, and the step carries on exactly as before. A stalled one doesn't, and
then the step stops there and leaves its remainder behind as a new step:

```rust
enum AfterWrite {
    Then(Box<ConsumerStep>),
    Install(ConsumerPublication),
    Done,
}

enum ConsumerStep {
    // ...
    Landed(AfterWrite),
}
```

`Box<ConsumerStep>` is how an enum holds a value of its own type. A
`ConsumerStep` that contained a `ConsumerStep` directly would have no finite
size, and Rust lays every enum out at a size known at compile time. A `Box`
is one pointer to a heap allocation, so the outer step's size stays fixed
however deep the nesting goes. (Go would use a pointer, and C a pointer to a
struct; Rust just makes you say so.)

While the write is in flight the journal itself is inside the task, because
`DiscoveryJournal::persist` takes `self` by value and gives it back when it
lands. That's ownership doing a job: nothing on the loop can write to a
journal it doesn't hold. The agent keeps a new variant meanwhile,
`DiscoveryOwnership::Writing`, with the task's `JoinHandle` and a copy of the
inventory as it was before the write. Readers between turns see that copy,
the state that's on disk now. They might as well, since commands already ran
between steps before this change, and a reader saw the state before the next
step then too. The one view that isn't on disk yet still counts where it
must: `own_view_names` asks the step under way, so a local address the new
view names can't be released while its write is in flight.

Anything that wants to *change* the journal waits for the write first.
`update_discovery_inventory` settles a write in flight before it reads the
inventory it will change, so two writes never race and none is built from a
stale copy. A command that journals something still waits for a disk, as it
always did, but only when it actually needs that disk.

The loop learns that the write has landed through one more `select!` branch:

```rust
outcome = Self::discovery_write_done(&mut self.discovery_ownership),
    if self.discovery_write_in_flight() => {
    let turn = self.begin_consumer_sync_turn();
    self.land_discovery_write(outcome).await;
    self.continue_consumer_sync().await;
    turn
}
```

`discovery_write_done` awaits `&mut write.task`. A `JoinHandle` is a future
that yields the task's result, and awaiting a mutable reference to it rather
than the handle itself leaves the handle where it is, so the branch can be
built afresh every time round the loop without consuming anything. With no
write in flight it awaits `std::future::pending()`, which never finishes,
and the `if` guard keeps the branch from being polled at all. Both step
branches gain the opposite guard: no step runs while a write is in flight.

The turn that lands a write takes the remainder in the same turn. For
`Install`, that's the kernel, DNS and Wrapper, which is exactly what the
single turn used to do after its write. A write that failed fences discovery
the way an inline failure always has (ownership goes `Uncertain`, readiness
reports `discovery:journal` degraded, and the next tick reopens the journal),
and the `Landed` step hands the failure to the leader instead of installing
anything. The slow write still gets a log line of its own:

```
bun: a discovery journal write took 1574 ms; the agent loop went on meanwhile
```

Three tests in the loop harness pin it down, at the soak's 1.6 s a write.
`status_answers_while_a_consumer_journal_write_outlasts_the_turn` runs the
real loop through a changed view, three writes, and a status queued mid-write
must answer within the budget, as must the worst turn.
`a_consumer_view_is_installed_only_after_its_journal_write_lands` drives the
same sync by hand: the `journal` turn ends inside the budget with the old
view still installed, landing the write installs nothing by itself, and only
the next turn, `consumer_sync/install`, moves the backend.
`a_journal_write_that_fails_off_the_turn_fences_discovery_and_installs_nothing`
fails the write after the turn has moved on and checks that ownership is
uncertain, readiness says so, the leader hears an error and the old view
stays.

What we didn't do: hand every journal write to a task. Deploys, retirements
and releases write the journal too, and they decide what to do next from
what they read, sometimes synchronously. Making all of them tolerate a write
in flight would have touched every one of those decisions to fix a stall
that, in every soak so far, came from a consumer step. The consumer's writes
change only its own ownership, so the services and runtime holds everyone
else reads are the same either side of one. That's what makes them safe to
leave in flight.

#### The wait moved, not the write

That last paragraph had a hole in it, and the 0.2.1 soak found it. Node 2
rolled back mid-upgrade, its Bun restarted on a disk busy with the restart,
and the journal said:

```
21:44:47 bun: a discovery journal write took 5864 ms; the agent loop went on meanwhile
21:44:47 bun: agent loop turn took 4987 ms in deploy_op (health_probe_result): journal write 22 ms
```

The consumer's write did go on without the loop. Then a health probe came
back with a change, and publishing an instance's health journals discovery
too. `update_discovery_inventory` settles a write in flight first, exactly
as the paragraph above promised. So the probe's turn sat out the other
write's last five seconds, and its own write took 22 ms. The line was
honest about the part it timed, and silent about the rest.

Two changes (#1100). First, the wait gets a name. `settle_discovery_write`
times its await as a new part, `TurnPart::InFlightWrite`, so a turn that
pays for someone else's write now says "wait for a write in flight 4965 ms"
instead of leaving four seconds unexplained. Second, a health probe doesn't
pay at all. Publishing health now says what it did:

```rust
pub(super) enum HealthPublication {
    Current,
    Published,
    Deferred,
}
```

`Deferred` means a write is in flight, so nothing was published and nothing
changed. The probe's caller handles it like a refused publication:

```rust
match self.publish_instance_health(&instance_id).await {
    Ok(HealthPublication::Current | HealthPublication::Published) => {}
    Ok(HealthPublication::Deferred) => { /* schedule the next probe, stop */ }
    Err(error) => { /* log, schedule the next probe, stop */ }
}
```

The `|` inside a pattern matches either variant, so one arm covers both
outcomes that let the probe carry on. Stopping is safe for the same reason a
failed publication's retry is: `service_map` changes only after a
publication succeeds, so the next probe still sees a difference and
publishes it. And because the probe stops before the restart code, an
instance that turned unhealthy can't be restarted until its withdrawal is
on disk.

`a_health_change_waits_for_no_discovery_write_in_flight` leaves a 1.6 s write
in flight, delivers an unhealthy probe through `handle_deploy_op`, and checks
that the turn stays inside the budget, the backend still reads healthy, and
the instance hasn't restarted. Then it lands the write, and the next probe
publishes the withdrawal. `a_turn_that_waits_for_a_write_in_flight_names_the_wait`
checks the new part.

What we still didn't do is defer every writer. A restart that has already
started its replacement, a deploy publishing a new backend, and a stop
retiring a service still wait for a write in flight, because each decides
what to do next from what it wrote. Health probes were different: they run
on every interval for every checked instance, and what they publish can
always wait for the next one. (Two releases later a soak made us defer the
rest too. That's "And everyone else's", below.)

#### And then its own write

#1100 stopped a probe from waiting for somebody else's write. It still
waited for its own. The 0.2.1 candidate 9 jobs final ran with no fault on
the node, and the host's disk stalled under all three VMs at once:

```
19:00:59 node-1: agent loop turn took 500 ms in follow_up (consumer_sync/journal): journal write 500 ms
19:00:59 node-2: agent loop turn took 500 ms in follow_up (consumer_sync/journal): journal write 500 ms
19:01:02 node-3: agent loop turn took 3950 ms in deploy_op (health_probe_result): journal write 3950 ms
```

Read the first two lines again. The consumer steps met the same stall and
gave up on it at exactly 500 ms, the turn's runtime budget, leaving their
writes in flight. The probe journalled with no deadline, under the
allowance #351 made for fsync'd writes on the loop, so it sat out all
3,950 ms. A run later the same thing happened during an upgrade walk, at
1,289 ms. So it wasn't one unlucky stall.

The fix gives the probe the consumer step's deal (#1255). Its write waits
until the turn's deadline, and a write still going then carries on off the
loop. Once the write is in flight, the loop has to know who it belongs to,
because the turn that takes it back does different things for each:

```rust
pub(super) enum WriteOwner {
    ConsumerStep,
    HealthProbe(super::health_checks::HealthWrite),
}
```

`HealthProbe` carries a value, which a C enum can't: a `HealthWrite`
holding the instance, its registration time, the service and the health
the write records. The probe returns `Deferred`, exactly as it does when
someone else's write is in flight. `service_map` is unchanged, the kernel
still routes to the backend, and the restart code doesn't run. When the
write lands, the loop's `select!` takes a turn for it:

```rust
match self.land_discovery_write(outcome).await {
    Some(LandedWrite::ConsumerStep) | None => self.continue_consumer_sync().await,
    Some(LandedWrite::HealthProbe(Some(write))) => {
        self.finish_health_publication(write).await;
    }
    Some(LandedWrite::HealthProbe(None)) => {}
}
```

Patterns nest. `Some(LandedWrite::HealthProbe(Some(write)))` matches only
an `Option` holding the health variant holding a durable write, and binds
the innermost value to `write` in the same step. The arm with `None`
inside is a write that failed: it has already fenced discovery, so there's
nothing to install. `finish_health_publication` checks that the instance
is still the one the probe was for, installs the new health in
`service_map` and the kernel, and, for a withdrawal, runs the same restart
the probe would have. Journal before kernel still holds, and so does
"no restart before the withdrawal is on disk". They just happen a turn
later. The slow-turn log names that turn `health_probe_result/landed`.

There's one case where nobody installs it. A deploy or a retirement that
journals while the probe's write is in flight settles it inline first, as
it always has. We don't install a health change in the middle of
somebody else's publication, which may already hold its own copy of the
service map. So the write lands and `service_map` still says the old
health. The next probe sees the difference and publishes again. That's
one more fsync, on a path that has just waited for a disk anyway.

Is a health write safe to leave in flight, given what the consumer's
argument above said? Readers of the journal meanwhile see the inventory
before the write. The probe changes one backend's health flag, and the
only services it can add are ones the kernel has never seen, because
every kernel publication journals the whole service map first. So the
runtime references are the same either side of it, and the services still
list everything a withdrawal would need.

`a_health_probe_publication_leaves_its_own_slow_journal_write_in_flight`
stalls the write for 1.6 s and delivers an unhealthy probe in a turn. The
turn must end inside the 1 s budget, but the verdict that can't flake on a
busy machine doesn't time anything: the write must still be in flight
when the turn ends, which it can't be if the turn waited for it. It also checks
that a second probe meanwhile journals nothing, and that the landing turn
installs the withdrawal for readers and restarts the instance.
`a_health_probe_write_that_fails_off_the_turn_installs_nothing_and_restarts_nothing`
fails the write instead, and checks that discovery is fenced, the backend
still reads healthy and the instance hasn't restarted.

#### And a start's write

The same candidate's jobs final had a second line we'd let through as a
known issue, a few minutes into a slow-disk spell on node-1:

```
03:53:47 node-1: a discovery journal write took 1444 ms; the agent loop went on meanwhile
03:56:25 node-1: a discovery journal write took 1632 ms; the agent loop went on meanwhile
04:00:41 node-1: agent loop turn took 2493 ms in deploy_op (apply_network_pre_start)
```

The first two lines are writes that did the right thing and left the loop
alone. The third is a workload start. Before a container that publishes an
address may run, the loop records its network reference (the runtime's
hold on the address) in the discovery journal. That's the rule that lets a
restarted node tell an address it handed out from one it never did. The
path there, `apply_network_pre_start` → `retain_network_reference` →
`persist_discovery_reference`, wrote with no deadline. It first settled any
write already in flight, then waited for its own fsync, both inside the
turn. And the line names nothing else, so we couldn't even tell whether
the 2.5 s went on the journal, the egress owners checkpoint or the eBPF
lock.

The rule itself can't bend. A workload must never start before its
reference is on disk. So the start can't carry on without the write, the
way a consumer step's remainder or a probe's install can wait for a later
turn. What it can do is not start *yet*. The reference write now waits
until the turn's deadline, like the other two (#1266). If it's still going,
the loop answers the deploy worker with `StillRunning`, the error that
already means "ask me again" for disk and runtime work (#351), and the
write goes on off the loop under a third owner:

```rust
/// A workload start recording the instance's network reference (#1266).
NetworkReference(crate::grill::InstanceId),
```

The landing turn, `deploy_op (apply_network_pre_start/landed)`, runs
nothing for it. The worker's next ask does the rest. It finds the journal
already holding exactly this reference, skips the write, and the start
goes on. A write that's in flight when the start arrives, its own or
anyone's, gets the same answer without a wait, which removes the other
half of the 2.5 s. The worker side reuses the loop it already had:

```rust
Ok(retained) => {
    deploy_ops::retry_while_still_running(|| {
        self.ops.apply_network_pre_start(
            instance_id,
            app_name,
            spec,
            cgroup_path,
            Ok(retained.clone()),
            egress.clone(),
        )
    })
    .await
}
```

`retry_while_still_running` takes a closure (`|| ...`, an anonymous
function that can use the variables around it) and calls it once per
attempt. Each call builds a new future, and each future sends an op over a
channel, which takes ownership of what it carries. The first attempt can't
give `retained` away and still have it for the second, so every attempt
sends a clone. In Go you'd copy the struct without thinking about it. Rust
makes the copy visible, and that's the cost you pay for the compiler
knowing who owns what. A failed retain never reaches the journal, so
that case calls the op once, without the loop.

Two other places had to learn the new answer. The op handler used to mark
the instance `Failed` on any error, and now skips `StillRunning`:

```rust
if result
    .as_ref()
    .is_err_and(|error| !matches!(error, BunError::StillRunning { .. }))
```

`as_ref()` turns a `&Result<(), BunError>` into a `Result<&(), &BunError>`
so `is_err_and` can look at the error without taking it. `reply.send`
still needs it afterwards. A restart records its replacement's reference
in the same way, in the loop's turn between Create and Start, so it
couldn't just refuse the restart on `StillRunning` either. It puts a step
on the restart's task set that sleeps 100 ms and hands back the same
Create result, so the turn runs again, as a stop or a retirement would
expect of any restart step.

Then there's what readers see while the write is in flight. The journal's
"durable" view is the inventory *before* the write, and for the consumer's
and the probe's writes the runtime references read the same either side.
This write adds one. A retirement that came along meanwhile would read the
old inventory, see no record of the hold, decide the instance never
started, and release the address while the write is busy recording it.
So `release_network_reference` asks first:

```rust
None if self.reference_write_in_flight(id) => {
    return Err(BunError::StillRunning { /* ... */ });
}
```

A `match` arm can carry an `if` guard, and the arm only matches when the
guard is true too. The retirement asks again once the write has landed,
and by then the journal can answer. The same thinking changed the
hand-back: a start whose write failed used to give the hold back unless
discovery was fenced, and now it also keeps any hold the journal already
records, because only retirement may release one of those.

The egress owners checkpoint, `persist_egress_owners`, also waits inline
on the start's turn on a Linux node with eBPF, and it's the same kind of
fsync. We didn't move it off the loop in this change. That store has a
single fence (`egress_store_uncertain`) and no notion of a write in
flight: every other egress mutation, from a retirement's `clear_egress` to
adoption, would have to learn to wait rather than fence. And the binding it
records must stay invisible to a co-tenant's map rebuild until it's on
disk, or the kernel gets ahead of the durable owner. What the turn line
does now is name it. The pre-start path takes the eBPF lock through the
timed `lock_kernel`, and the checkpoint write is a part of its own, so the
next slow start says which wait it was:

```
bun: agent loop turn took 2493 ms in deploy_op (apply_network_pre_start): journal write 500 ms, egress owners write 1990 ms, kernel lock wait 3 ms
```

(That line comes from `a_slow_start_line_names_its_egress_owners_write`,
not a soak. We hadn't seen one yet. Then we did, below.)

`a_workload_start_leaves_its_slow_network_reference_write_in_flight` uses
the probe test's trick. It stalls the reference write for 1.6 s and hands
the loop an `ApplyNetworkPreStart` in a turn. Before the fix it failed
with `the start's turn waited for its own journal write: 1.615s in
deploy_op (apply_network_pre_start)`. Now the write is still in flight
when the turn ends, the answer is `StillRunning`, the instance isn't
failed and the runtime still holds the address. A retirement meanwhile
gets `StillRunning` too. A second ask before the landing writes nothing
and waits for nothing, and the ask after it finds the reference recorded
and goes on without writing it again.
`a_workload_start_whose_reference_write_fails_off_the_turn_records_it_again`
fails the write instead: discovery is fenced, the hold isn't handed back,
and the next ask reopens the journal and records the reference before the
start may go on. `a_deploy_completes_when_its_network_reference_write_outlasts_the_turn`
and `a_restart_waits_for_its_slow_network_reference_write_instead_of_refusing`
run the whole loop with the stall on, and check that a deploy and a
restart still finish, with the reference in the journal. The restart one
failed before the restart learned to ask again: `restart of default__web-0
refused: journalling default__web-0's network reference is still running`.

#### And everyone else's

The egress line we'd only ever made up turned up for real. 0.2.2
candidate 4's V02 fast tier hit another host disk stall, about 5 s under
all three VMs at once, and failed its settle check on one turn:

```
18:55 node-2: bun: a discovery journal write took 4998 ms; the agent loop went on meanwhile
18:55 node-3: bun: a discovery journal write took 4548 ms; the agent loop went on meanwhile
18:55 node-1: bun: agent loop turn took 5555 ms in restart_step: journal write 9 ms, egress owners write 5513 ms
```

Nodes 2 and 3 did the right thing: their writes went on without the loop.
Node 1 was restarting a workload. The restart retires its predecessor's
egress owner and checkpoints the replacement's, and `persist_egress_owners`
waited for each fsync inline, under the same #351 allowance the probe and
the start used to rely on. The settle check doesn't care which store held
the turn. Every fault and upgrade walk settled, and nothing was lost, but a
5.5 s turn is a 5.5 s turn.

It wasn't the only writer left. Issue #1263 already listed the rest:
deploys, retirements, releases and a restart's replacement publication all
still waited inline, for their own write and for anyone else's. So this
time we went through them all, tests first. Each scenario stalls one
writer's persist for 1.6 s and uses the probe test's verdict: when the turn
ends, the write must still be in flight. Before the change every one of
them failed the same way:

```
the restart's turn waited for its own journal write: 1.652s in restart_step
the start's turn waited for its own journal write: 1.613s in deploy_op (finish_fresh_instance)
the release's turn waited for its permission's journal write: 1.630s in stop_wait
the turn waited for its own egress owners write: 1.602s in restart_step
```

Three more run the whole loop with a 5 s stall, longer than the 4 s a
status may take to come back. They queue a status once the stalled write
has started and require an answer. A turn that waited for the write can't
give one in time, however fast or slow the host's disk is, so the verdict
counts work rather than timing it, as #939 taught us. All three failed
before: `status went unanswered while a restart journalled to a stalled
disk`, and the same for a deploy and a stop.

The fix is the start's deal, extended. A writer's own write waits until
the turn's deadline. A write already in flight isn't waited for at all
inside a turn: the loop's `select!` lands it. Either way the writer answers
`StillRunning` and asks again, and the next ask finds what the write
recorded. What "finds" means differs per writer, and that's where the work
was.

A deploy op or a restart that publishes a backend now journals a
*candidate* (the service map with the backend added) and installs nothing
until the journal records it. The check is exact:

```rust
journal.inventory().services.iter().any(|owner| {
    owner.phase == ServicePhase::Owned
        && owner.entry == *entry
        && entry.backends.iter().all(|backend| {
            let instance = crate::grill::InstanceId(backend.instance_id.clone());
            owner.executions.get(&backend.instance_id)
                == self.launch_executions.get(&instance)
        })
})
```

`owner.entry == *entry` compares two whole `ServiceEntry` structs field by
field, because the type derives `PartialEq`. In C you'd write the
comparison yourself or reach for `memcmp` and hope there's no padding.
The two `get` calls each return an `Option<&RuntimeGeneration>`, and
`Option` compares equal only when both are `None` or both hold equal
values, so a backend the journal names without its execution doesn't
count as recorded.

`finish_fresh_instance` needed a reorder for this. It used to record
everything about a started replica (its log forwarder, its adoption
record, its state) and only then journal the backend, so asking again
would have done all of that twice. Now the journal write comes first, and
the bookkeeping runs once, on the ask that finds the backend recorded.
The replica stays `Starting` meanwhile, as a start waiting for its
reference does. Registering a service took a different trick:
`register_local_service` changes `service_map` in place, so
`register_and_publish_service` keeps a copy from before and puts it back
on `StillRunning`. Registering again on the next ask gives the same entry.
A restart can't answer anybody, so it puts a `Publish` step on its task
set that sleeps 100 ms and comes back, the way it already did for Create.

Releases and retirements read the journal to decide what's left, so the
next ask works it out from there. A release whose "forget the permission"
write landed after its turn finds the journal no longer naming the hold,
and only the bookkeeping is left. At first it handed the address back
again, on the grounds that the runtime's release is idempotent and names
its generation. That was harmless, but a loop-harness test that counts
runtime calls saw two releases under load (#1620), and holding every
journal write past the turn made it happen every time. So the agent now
keeps a release the runtime has confirmed in `released_network_references`
until the retirement finishes, and the ask after a late forget doesn't go
back to the runtime. A service retirement skips its
`Withdrawn` write once that's on disk. The removal after it is the one
case the journal can't answer alone: an allocation that's gone looks like
one that was never there, which retirement refuses as "original service
allocation is missing". So a removal that outlasts its turn leaves the
service in `retired_discovery_services`, and the next ask that finds the
allocation gone and the marker set calls it done.

The landing turns run nothing and carry the writer's name. The owner
those writes use is a `const`:

```rust
const RETIREMENT_WRITE: WriteOwner = WriteOwner::AskAgain {
    branch: crate::bun::loop_meter::LoopBranch::FollowUp,
    detail: "service_retirement/landed",
};
```

A `const` in Rust isn't a variable with an address. The compiler pastes
the value in wherever the name is used, so each write gets its own fresh
`WriteOwner`, even though `WriteOwner` doesn't implement `Copy` (another
of its variants holds a `HealthWrite`). It's closer to a C `#define` than
to a `static const`, except that it's type-checked.

Then the egress owners checkpoint, the one that failed the soak. The
store had a single fence, `egress_store_uncertain`, set before every write
and cleared after, and no notion of a write in flight. It now gets one,
`EgressWrite`, holding the write's task, the instance and what its binding
becomes once the write is durable. `checkpoint_egress_owner` writes one
owner at a time with a deadline, and other egress writers meanwhile get
`StillRunning` rather than the uncertainty error, because nothing is
uncertain yet. Only a write that fails sets the fence. Which way the
in-memory binding goes depends on what the kernel has. An `Owned` binding
before a start goes into `egress_bindings` only when its write lands, so
no co-tenant's map rebuild programs it ahead of the checkpoint, and the
kernel programming waits for the next ask. A `Retired` binding goes in at
once, because `clear_egress` has already taken it out of the kernel, and a
live check rebuilding the cgroup's maps mustn't put it back. Nobody treats
`Retired` as durable until the write has landed: every egress writer
settles the write in flight before it reads the bindings.

There was a snag. All of that code builds only on Linux with eBPF, and we
write most of this book on a Mac. The checkpoint itself doesn't touch the
kernel, though, so its fields and methods now carry a wider `cfg`:

```rust
#[cfg(any(test, all(feature = "ebpf", target_os = "linux")))]
egress_write: Option<egress_ownership::EgressWrite>,
```

`cfg` takes a small boolean language: `all(...)` is AND, `any(...)` is
OR, and `test` is set only when compiling tests. So the field exists in
a Linux eBPF build and in every test build, and the egress scenarios drive
`checkpoint_egress_owner` directly on any machine. A mutant that puts the
inline wait back (`Some(_deadline) => Some((&mut task).await)`) fails both
at once: `the turn waited for its own egress owners write`. The callers
(`program_egress_pre_start`, `clear_egress` and
`forget_retired_egress_owner`) still only build on Linux, so the Linux CI
job is what compiles them.

Does any of this bend the ordering #351 relies on? Go through the rules.
The journal records a publication before the kernel or `service_map` has
it: every deferred writer installs nothing until the next ask has found
its write recorded. A workload never starts before its reference and its
egress owner are on disk: both keep the start pending. The kernel never
enforces an egress owner the checkpoint doesn't record: the binding, and
the programming after it, wait for the landing. A retirement's `Retired`
owner is on disk before its adoption record goes, and a release's
permission before the runtime lets the address go, because each step
answers `StillRunning` until its write has landed. Everything happens in
the same order as before, just on more turns.

One writer still waited. A rolling deploy's registration of its
replacements added them to the supervisor and `service_map` before it
journalled them, so a write left in flight would have let readers route to
backends the journal didn't record yet. It needed the same reorder
`finish_fresh_instance` got, and a test held its place until 0.2.4 ("And
the stragglers", below).

#### And the receipt

#1263's list had left one writer off on purpose. When the leader
acknowledges a withdrawal receipt, the placement poll sends
`ConfirmConsumerReceipt`, and the node forgets the receipt. That command
settled any write in flight and then journalled inline, with no deadline at
all. 0.2.2's gate met it four times, every one a host disk stall:

```
bun: agent loop turn took 2842 ms in command (confirm_consumer_receipt): journal write 2842 ms
```

We'd left it inline because the receipt depends on order. A receipt may
only be forgotten after the leader's exact acknowledgement, only once it's
proven locally (`Ready`), and only against the ownership as it is on disk.
Forget it against the inventory from before a write in flight and you
could undo whatever that write recorded. So "settle first" was there for a
reason. The trick was to keep the settling and lose the waiting.

The tests came first, five of them. Two stall the confirmation's own write
for 1.6 s, one stalls another writer's write and sends the confirmation
behind it, and one fails the write after its turn has moved on. Before the
change all four failed, because every one of those turns waited out the
stall:

```
status took Some(1.619841041s) while a receipt confirmation's journal write took 1.6s
3.247000167s in command (confirm_consumer_receipt)
```

That second line is the bad one: the command waited for someone else's
write, then for its own. The fifth test, that an unproven receipt is
refused, passed before and after. It's there so the fix can't loosen the
rule.

A release could answer `StillRunning` and leave the asking to its
caller. A confirmation has an answer to give, so it waits for one
instead. The command now hands its `oneshot` sender to a queue:

```rust
pub(super) struct ReceiptConfirmations {
    waiting: Vec<ReceiptConfirmation>,
    forgetting: Vec<ReceiptConfirmation>,
}
```

If the journal is free, the same turn forgets the receipt with a write that
waits until the turn's deadline. If a write is in flight, the
acknowledgement stays in `waiting` and the turn ends. A new branch in the
loop's `select!`, guarded by `is_waiting()` and no write in flight, takes
every waiting acknowledgement in one write once the journal is free. That's
the order the inline version kept, just spread over more turns. A write
that outlasts its turn moves its acknowledgements to `forgetting`, and the
turn that lands it, `follow_up (consumer_receipt/landed)`, answers them.
Taking the whole queue is one line, `std::mem::take(&mut
self.receipt_confirmations.waiting)`: it moves the `Vec` out and leaves an
empty one behind, so nothing stays borrowed while the write runs.

The reply means what it always meant: `Ok` once the receipt is gone from
disk, an error if it isn't proven or the write failed. What does a receipt
do while its write is in flight? Nothing new. It's still on disk, so the
node still reports it, and the leader acknowledges it again, exactly as it
would after a crash. The poll waits a second for the reply and moves on.
That's why this needed no protocol change and no bump to `CURRENT`.
`a_receipt_confirmation_whose_write_fails_off_the_turn_keeps_the_receipt`
pins down the crash case: a write that fails off the turn fences discovery,
the caller hears the error, and the receipt is still on disk for the next
acknowledgement.

One of those tests later caught us out, not the product (#2352).
`a_receipt_confirmation_waits_off_the_loop_for_a_write_already_in_flight`
sends the confirmation behind another writer's write, lands that write,
takes the confirmation's own turn and then awaits the reply. Its own write
gets the usual 500 ms. On a quiet disk it lands well inside that, the
turn answers, and the test passes. On a Studio at load 14 it sometimes
didn't: the write went in flight, the reply now belonged to a landing turn
the test never took, and `reply.await` waited until nextest killed it at
60 s. Hold the write for 600 ms and it fails every time. The loop itself
was fine, because its `select!` always lands a write in flight. So the
test now takes the landing turn whenever the write is still going, and
checks it's `consumer_receipt/landed`. A sibling test makes that slow
path happen on purpose. Every wait for a landing or a reply has a 30 s
deadline too, so the next missing landing fails with a sentence instead
of a kill.

#### And the stragglers

Three waits were left after the receipt (#1336). The first was the one
that test had been holding a place for. We'd called it
`register_rolling_instance`, after the op that registers a replacement as
it starts. Reading the code for the fix, that op turned out to write only
the replacement's adoption record. The discovery write was in
`finalise_rolling_deploy`, the op a rollout sends once every old instance
has retired. It tore down the old instances' bookkeeping, put the
replacements in the supervisor, unregistered the service, registered it
again with only the new backends, and then journalled the lot, inline.
The name was wrong; the problem was real.

The tests came first, as always. Six of them, and five failed before the
change:

```
the registration's turn waited for its own journal write: 1.632645333s in deploy_op (finalise_rolling_deploy)
recovery's turn waited for its own journal write: 1.613360875s in health_tick
the retirement's turn waited for its republication's journal writes: 4.847159833s in stop_wait
```

The sixth runs a whole rolling deploy through the loop with every journal
write slower than a turn, and checks it completes and routes to exactly
what the journal records. It passed before too. It's there so the fix
can't break a rollout on the way to unblocking the loop.

The fix is `finish_fresh_instance`'s reorder: journal first, change
nothing until an ask finds the write recorded. The awkward part was
building the candidate. Registration works on `service_map` in place,
because `register_local_service` has to read the consumer's committed
allocation and the map's other entries to build a valid one. So
`rolled_out_services` borrows `service_map` for a moment and gives it
back:

```rust
let current = self.service_map.clone();
let _ = self.service_map.unregister(service_id);
let registered = match spec.port {
    Some(port) => self
        .register_replacement_service(service_id, port, spec, new_ids, new_ports, new_ips),
    None => Ok(()),
};
let rolled_out = std::mem::replace(&mut self.service_map, current);
registered.map(|()| rolled_out)
```

`std::mem::replace` puts `current` into the field and hands back what was
there, in one move. In C you'd swap two pointers; in Rust you can't move a
value out of a field you only borrow (`&mut self`) and leave a hole, so
the standard library gives you swap-shaped functions that never do. The
last line turns `Result<(), BunError>` into `Result<ServiceMap, BunError>`:
`map` runs its closure only on `Ok`, and `|()|` is a closure whose one
argument is the unit value `()`, matched as a pattern.

The ask that finds the candidate journalled then does the old
bookkeeping and installs `rolled_out` itself. Could they differ? The
bookkeeping changes only this service's entry, and the rolled-out map
replaces that entry whole, so no. A registration the allocation refuses
journals nothing and fails exactly where it used to, after the
bookkeeping, keeping the reservation the retained replacements need. And
#1355, which landed the same week and makes a retiring instance wait until
every node has dropped it, isn't affected: that wait happens on the
worker before the stop, long before this op.

The 0.2.4 review asked about the space between those two moments (#1442).
After the journal write, the bookkeeping can still fail: a backend add, a
retirement, a kernel withdrawal. Each returns with `?`, leaving the journal
on the rolled-out service and memory on the old one. Should the op install
`rolled_out` first? No, and a comment there now says why. The journal is a
write-ahead record of what *might* be exposed, and the one rule is that
nothing gets exposed before the journal names it (#351). A journal ahead of
memory breaks nothing: it only claims more than is exposed. A restart
withdraws everything the journal names before it publishes anything, and
the service's next publication, built from memory, journals over it.
Installing `rolled_out` early would be the risky order, because the
bookkeeping would then edit the very map the journal had just recorded.

The second wait hid in the consumer. A service retirement on a cluster
node republishes the view before it retires the allocation, and it needs
the view settled, so it ran the synchronisation's steps back to back. Each
step began by settling the write the previous step had left in flight.
With three slow writes, that's one 4.8 s turn. Now a step waits for
nothing at all. Outside a turn the driver settles the write first, as
before; inside one it stops, and the rest of the synchronisation goes on
the loop's queue as a local republication. The retirement answers
`StillRunning` and asks again. If the republication fails in the loop, it
marks the view stale, and the retirement's next ask synchronises inline
again and gets the error. That's the receipt's trick once more: keep the
settling, lose the waiting.

The third was discovery recovery on a cluster node's first health tick
after a restart, once its startup retirements have gone. It waited for any
write in flight and for its own. It now answers `StillRunning` for the
first and journals each service's adopted backends within the deadline
for the second. It changes an adopted instance's address and state only
once its backend is recorded, and a later pass leaves alone a backend
already in `service_map`. That last rule closes a gap we hadn't been
looking for: a second pass could set an adopted backend back to
unhealthy, whatever its probes had said since.

What still waits for a discovery journal write? Adoption itself, which
runs before the loop starts and has nobody to hold up. That's the whole
list.

#### And the runtime under it

The list was right, and 0.2.6's jobs final still caught a turn that
waited (#1606). Ten hours in, on node 1:

```
01:20:45 bun: agent loop turn took 1232 ms in follow_up (consumer_sync/compact): journal write 1232 ms
01:20:45 bun: a discovery journal write took 1243 ms; the agent loop went on meanwhile
01:20:45 bun: disk pressure — pruned 5 log file(s), reclaimed 430451 bytes
```

The first line says the compaction step waited for its write. The second
says it didn't: "went on meanwhile" is printed only for a write that was
handed off, and it landed 11 ms after the turn ended. Both are true. We
read the compaction path from end to end looking for a write without a
deadline, and there isn't one: `compact_step` passes the turn's deadline
down to `write_discovery_inventory`, and a test that stalls every write of
a changed view at 1.6 s,
`a_consumer_compaction_hands_a_slow_journal_write_off_at_the_turn_deadline`,
shows each turn, compaction's included, handing off in time. The
`timeout_at` did fire. It just fired 732 ms late.

The third line is the clue. Every five minutes Bun's disk-pressure task
checks the log and metrics stores, and `check_and_relieve` listed the
directory, read each file's metadata and deleted the oldest files with
`std::fs`, right there on a runtime worker thread. On a disk where a
journal write took over a second, that took most of a second too. Tokio's
timers don't run themselves: a worker thread checks them when it has
nothing else to do, or between tasks. A worker stuck in a synchronous
`unlink` checks nothing, and if the other workers are asleep, waiting to
be told there is work, nothing may wake the agent loop when its deadline
passes. In C or Go a blocking call stalls one thread. In async Rust it
stalls every task that thread would have run next, and sometimes the
clock.

So `check_and_relieve` now does its filesystem work on a blocking thread,
the way the export next to it already did:

```rust
let directory = source_dir.to_path_buf();
let current_size = tokio::task::spawn_blocking(move || dir_parquet_size(&directory))
    .await
    .unwrap_or(0);
```

The closure is `move`, so it owns `directory`. It has to: the blocking
thread may run after the caller's `&Path` borrow is gone, and
`spawn_blocking` requires a `'static` closure, one that borrows nothing it
doesn't own. That's why the prune pass is a small `Prune` struct with
owned fields and a copy of the export checkpoint, rather than a closure
over the caller's references. `.unwrap_or(0)` covers the one way the join
can fail, a panic on the blocking thread, by measuring nothing and so
pruning nothing.

How do you test "doesn't block the runtime" without timing it? On a
single-threaded runtime, work done inline can't be interrupted: it all
happens inside the first poll of the future. So poll it once with
`futures_util::poll!` and check what comes back. Our first version of
the test stopped there, on a plain
`#[tokio::test(flavor = "current_thread")]`, and asserted `Pending`. Before
the fix the poll came back `Ready`, every file already deleted, and we
wrote "no clock, so no flake".

That was wrong, and CI said so a few weeks later (#1674). `spawn_blocking`
hands the closure to another thread at once. The future then polls the
`JoinHandle` in the same first poll, and if the blocking thread has
already finished, which is easy when the work is one `create_dir_all`
on a fast Linux runner, the handle is `Ready` and so is the whole future.
There was no clock in the test, but there were two threads, and the
assertion depended on which of them got there first.

The fix is to take the race away. `off_runtime::assert_runs_on_blocking_pool`
builds its own single-threaded runtime with `max_blocking_threads(1)`,
which `#[tokio::test]` can't do, and fills that one thread with a closure
waiting on a channel the test holds. Then it polls the future under test:

```rust
let occupant = tokio::task::spawn_blocking(move || {
    holding_tx.send(()).unwrap();
    let _ = release_rx.recv();
});
holding_rx.await.unwrap();

let mut work = std::pin::pin!(work);
let first = futures_util::poll!(work.as_mut());
assert!(first.is_pending(), "the work finished inside one poll, on the runtime thread");

release_tx.send(()).unwrap();
occupant.await.unwrap();
work.await
```

Work sent to the pool queues behind the occupant and can't start, so
the first poll is `Pending` every time. Work done inline doesn't need the
pool and finishes inside that poll, so it's `Ready` every time, and the
helper's own `work_done_inline_fails` test checks that it panics. Only
then does the test release the occupant and let the work finish. The
`holding_rx.await` makes sure the occupant really has the thread before
the poll. `std::pin::pin!` pins the future on the stack, which
`poll!` needs: a future may hold references into itself, so it mustn't
move once polled. The relief test now reads
`assert_runs_on_blocking_pool(check_and_relieve(...))`. A future does
nothing until it's polled, so building it outside the runtime is fine.

A test can't show the late timer itself: making a worker block on purpose
on a test runtime proves only that tokio behaves like tokio. What we have
is the evidence above, a turn that ended in the second the prune ran, on a
node whose other compaction turns all handed off at 500 ms.

The same five-minute tick had two more calls like it. After relief, it
pruned expired cluster rollups with `RollupStore::prune_expired`, which
opens every rollup Parquet file to read its newest timestamp from the
footer, and then measured the Raft log's filesystem with `statvfs` through
`FilesystemUsage::of`. An hourly metrics-retention task next to it did the
same footer scan through `MayoStore::prune`. All three ran on a runtime
worker, and the two prunes did it while holding the store's read guard,
so every writer waiting for that guard waited for the disk too.

The prunes are `async fn`s now, and their scan, moved into a plain
`prune_directory` function, runs on a blocking thread. The disk-pressure
tick calls `FilesystemUsage::measure`, an async twin of `of`:

```rust
pub async fn measure(path: &Path) -> std::io::Result<Self> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || Self::of(&path))
        .await
        .map_err(std::io::Error::other)?
}
```

There are two `?`-shaped failures stacked here. `spawn_blocking` returns a
`JoinHandle<io::Result<Self>>`, and awaiting it gives a
`Result<io::Result<Self>, JoinError>`: the outer error says the thread
panicked, the inner one says `statvfs` failed. `map_err` turns the first
into an `io::Error` and `?` returns it; what's left is the inner result,
which the function returns as it is.

`MayoStore::prune` needed one more thought. It skips the file a flush is
still writing, and it learnt which one from `self.pending`. The blocking
thread can't borrow `self`, so the prune copies that path out first and
hands the closure owned copies. That's safe because `prune` takes `&self`
and `flush` takes `&mut self`: while the caller's read guard keeps the
shared borrow alive, no flush can start. The borrow checker enforces that
for us, across the `.await`. Each of the three has a test in the style of
the relief one (`expiry_reads_the_files_off_the_runtime`,
`prune_reads_the_files_off_the_runtime`, `usage_is_measured_off_the_runtime`):
one poll with the blocking pool held busy, which must come back
`Pending`.

Having found three, we went looking for the rest: every `std::fs`,
`std::process::Command`, sysinfo refresh and big copy reachable from an
async task in Bun, ranked by how close it runs to the agent loop. Two
classes stood out. The worst ran on the loop's own task. Storing a freshly
signed workload identity prepared its directory (on rootful Linux that
reads `/proc/self/mounts` and may fork `mount -t tmpfs` and wait for it),
then wrote six files with an fsync for each and for its directory, all in
an identity-signing turn. Preparing an instance's identity directory before
its container is created did the first half in a deploy turn. Both go
through `sesame::identity::install_identity` and
`prepare_identity_dir_off_runtime` now, which do the same work in a
`spawn_blocking` closure. `install_identity` takes the owner lookup as a
plain function pointer, `fn(&Path) -> Option<(u32, u32)>`, because it has
to run after the directory exists, on the blocking thread, and a function
pointer is `Send` and `'static` for free; a closure capturing the agent
wouldn't be.

The loop still waits for both: a container can't start before its
identity directory exists. What changed is who's stuck while it waits.
Before, the loop's worker thread sat in the system calls, so the timers
and tasks queued on that worker waited too. Now the loop's task is parked
on a `JoinHandle` and the worker goes on with everyone else. The loop rule
test from earlier in this chapter noticed the two new awaits at once, and
each now carries a `// LOOP-INLINE:` comment saying why it may wait.

The other ran on a shared worker every collection tick: the metrics
collector's sysinfo refresh reads several `/proc/<pid>` files for every
process on the host, and a node running thousands of host jobs has
thousands of processes. `SystemCollector::refreshed` moves the collector
onto a blocking thread and hands it back:

```rust
pub async fn refreshed(mut self) -> Result<Self, tokio::task::JoinError> {
    tokio::task::spawn_blocking(move || {
        self.refresh();
        self
    })
    .await
}
```

`refresh` needs `&mut self`, and you can't send a borrow to another thread
that might outlive it. So the method takes `self` by value, the closure
owns the collector while it refreshes, and returns it. The collection
loop writes `collector = match collector.refreshed().await { ... }`, which
reads like a reassignment because it is one: ownership goes out and comes
back. The `Err` arm is a panic inside sysinfo, which took the collector
with it, so the loop builds a new one. In Go
you'd pass a pointer and trust nobody touches it meanwhile; here the
compiler won't let anybody.

The top of the rest of the list was a fault. `relish fault memory web 80`
squeezes a workload's `memory.high` down toward its hard limit, and the
kernel doesn't take that as a request for later: it reclaims the
workload's memory down to the new limit before the `write` returns. A
workload with a gigabyte of page cache to give back keeps the writer
waiting while it does, and the writer was the agent loop, inside the turn
that handled the fault command. CPU and disk faults wrote `cpu.max` and
`io.max` the same way. Those writes are quick, but they were still
`std::fs` calls on the loop.

Kill, pause and resume faults had already been through this (#351): the
loop picks the targets, a task does the slow part, and the result comes
back as a follow-up, the same shape the upgrade download and the firewall's
`nft` call use. The cgroup faults now take the same route.
`resource_faults::CgroupFault` says which of the three a fault is, with
its numbers, and knows how to write itself into one cgroup, how to undo
that, and what the registry keeps for the undo. The loop works out the
targets' cgroup paths, which it can do from its own maps, and
`spawn_cgroup_fault` hands the writes to a task:

```rust
self.follow_ups.spawn(async move {
    let result = fault.write(targets).await;
    FollowUp::CgroupFaultWritten(CgroupFaultWritten {
        rule_id,
        fault,
        result,
        response,
    })
});
```

`fault.write` runs the writes in `spawn_blocking`, and if the third of
four targets fails it rolls back the first two before it reports, as the
inline version did. The `async move` block takes ownership of `fault`,
`targets` and the caller's `response` channel. It has to: the task may run
long after the turn that spawned it has finished and dropped its locals.
When the result comes back, `finish_cgroup_fault` either records the saved
values and tells the caller the fault is in, or tells the caller why it
isn't. There's a third case, and it's the one that's easy to miss: the
fault was cleared, or expired, while its writes were in flight. Then
there's nothing in the registry for a clear to undo later, so the loop
puts each saved value straight back. Raising a limit doesn't make the
kernel reclaim anything, which is also why a clear's own restores stay
where they were, in the clearing turn.

The test is the one-poll test again. `cgroup_writes_run_off_the_runtime`
points `write_cgroups` at three fake cgroup directories and hands it to
`assert_runs_on_blocking_pool`. A
`tmpfs` file doesn't reclaim anything, so the test can't show a slow
write, only where it runs. That's the property we want.

Next came host paths. A volume `source` on the node goes through
`HostPathPolicy::approve_app`, which resolves symlinks with
`std::fs::canonicalize` so that a link swapped after the check can't
redirect the mount (#797). It ran in deploy turns, once when an app was
admitted and once more for each container just before its OCI spec was
built. On a local disk that's a few `lstat` calls. A source on NFS or
autofs can take seconds to answer the first one. `approve_app_off_runtime`
does the same check on a blocking thread:

```rust
pub async fn approve_app_off_runtime<'a>(
    &self,
    spec: &'a AppSpec,
) -> Result<Cow<'a, AppSpec>, HostPathRefusal> {
    if spec.host_path_sources().next().is_none() {
        return Ok(Cow::Borrowed(spec));
    }
    let policy = self.clone();
    let spec = spec.clone();
    let approved = tokio::task::spawn_blocking(move || {
        policy.approve_app(&spec).map(Cow::into_owned)
    })
    .await
    .map_err(|error| HostPathRefusal::CheckFailed {
        reason: error.to_string(),
    })??;
    Ok(Cow::Owned(approved))
}
```

`Cow` ("clone on write") is an enum of a borrowed value or an owned one.
`approve_app` already returned one: an app with no host paths comes back
`Cow::Borrowed`, the caller's own spec with no copy made, and an app with
some comes back `Cow::Owned`, a copy with the resolved paths in it. The
async version keeps the borrowed case on the caller's thread, because
there's nothing to resolve, and most apps have no host paths at all. For
the rest, the blocking thread can't borrow the caller's spec, so it gets
its own copy, and `Cow::into_owned` turns the result into a plain
`AppSpec` to send back. The `'a` lifetime says the borrowed case lives as
long as the caller's `spec`, and the compiler checks every return path
against it. The double `??` is the two-layer `Result` from earlier: the
first `?` returns a panicked thread as `CheckFailed`, the second returns
the policy's own refusal.

`approving_host_paths_resolves_them_off_the_runtime` goes through
`assert_runs_on_blocking_pool` too, and `an_app_without_host_paths_is_approved_in_one_poll`
expects the opposite: `Ready`, still borrowed. The deploy still waits for
the answer, because a container can't be built before its mounts are
approved, so the two awaits in `launch.rs` carry `// LOOP-INLINE:` tags.
As with the identity directory, what changed is who's stuck while it waits.

The rest of the list is longer and less likely to bite: log and metrics
queries and flushes copy up to a million buffered rows under their store's
lock, and the log export hashes every archive file on the worker. They're
in the pull requests for this section, with a line each.

0.2.7's jobs final had one more turn like it (#1707): a
`consumer_sync/journal` turn that took 1,215 ms, all of it journal write,
while the turns around it handed their slow writes off at 500 ms. The
first guess was a write with no deadline, and the code has one:
`persist_discovery_publication` passes `None` and waits for the landing.
But it carries `#[cfg(test)]`, so it isn't in the binary at all. Every
consumer step journals through `journal_consumer`, which passes the turn's
deadline. The only other `None` writers are consumer recovery at startup,
before the loop runs, and the egress checkpoint outside a turn.
`a_recovered_consumers_journal_step_hands_a_slow_write_off_at_the_turn_deadline`
drives the journal step's last untested branch, a recovered consumer's
first answer, with every write stalled at 1.6 s, and each turn still
hands off in time. The node's journal agreed: the very next line was "a
discovery journal write took 1219 ms; the agent loop went on meanwhile".
The write was handed off, but the 500 ms deadline fired at about 1,215 ms,
so for some 700 ms nothing polled the turn's future or checked its timer.
That's #1606 again: a late wake-up, not a missing deadline. This time no
disk-pressure prune ran in that second, so the hunt for what held the
runtime goes on.

Two things narrow it. First, tokio puts a task woken on a worker thread,
by its timer included, in that worker's LIFO slot: the next task it runs.
Other workers can steal from its queue but not from that slot (the
`Builder::disable_lifo_slot` docs in tokio say so). So it takes just one
worker stuck in one long poll to hold up the agent loop, while the rest
sit idle. Second, the loop woke at 1,215 ms, 4 ms before the discovery
fsync finished. That looks like a worker blocked on the same disk, in a
call that waited for the fsync to end. On ext4 an fsync forces a journal
commit, and a call that creates or removes a file needs a journal handle,
so it can wait for that commit. We searched Bun for such calls on async
workers. Nearly all its disk work is already on the blocking pool. One
call wasn't: a job executor's cold start bound its control socket with
`tokio::net::UnixListener::bind`, which makes the syscall on the spot, and
the socket lives in the executor's directory on the data disk. A jobs
soak starts executors all the time. The bind now runs on the blocking
pool, and the listener crosses back to tokio:

```rust
let listener = blocking(move || {
    let listener = std::os::unix::net::UnixListener::bind(&path)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
})
.await?;
Ok(UnixListener::from_std(listener)?)
```

`std::os::unix::net::UnixListener` is the standard library's blocking
socket. `from_std` registers it with tokio's reactor, and that expects a
non-blocking socket. Forget `set_nonblocking` and the first `accept`
blocks the worker it runs on, which is the very thing this change
removes. `a_control_socket_is_bound_off_the_runtime` checks the bind with
`assert_runs_on_blocking_pool`. We can't prove this bind was the 700 ms:
the evidence fits it, but it fits any file-creating call on a worker.

#### Catching the stall in the act

So the bind is a suspect, not a culprit, and the node's log couldn't
settle it, because by the time a turn ends and its line gets written,
whatever held the worker has let go. We wanted the next soak to catch the
stall while it was happening and say which thread held it, and in which
call.

So Bun now has a watchdog. The loop meter already marks the start and end
of each turn; it now also stamps a `LoopHeartbeat`:

```rust
pub fn begin(&self, branch: LoopBranch, detail: Option<&'static str>) {
    if let Ok(mut slot) = self.detail.lock() {
        *slot = detail;
    }
    self.branch.store(branch as u8, Ordering::Relaxed);
    self.loop_thread.store(current_thread_id(), Ordering::Relaxed);
    self.turn_started_ms.store(self.now_ms(), Ordering::Release);
}
```

The fields are atomics (`AtomicU64`, `AtomicU8`, `AtomicU32`): integers
that two threads can read and write without a lock, like C11's
`_Atomic` or Go's `sync/atomic`. Each operation names an `Ordering`, which
says what other memory the operation makes visible. `Relaxed` promises
only that the value itself is never torn. The last store is `Release`, and
the watchdog's load of it is `Acquire`: once the watchdog sees the new
start time, it also sees every store made before it, the branch and the
thread id included. The detail is a `&'static str`, a pointer and a length,
which no atomic holds, so it sits in a `std::sync::Mutex`. That's allowed
here: the loop holds it to store one pointer, the watchdog to copy one,
and neither holds it across an `.await`.

`current_thread_id` asks Linux for the thread's id once per thread:

```rust
thread_local! {
    static TID: u32 = u32::try_from(nix::unistd::gettid().as_raw()).unwrap_or(0);
}
TID.with(|tid| *tid)
```

`thread_local!` is Rust's version of C's `__thread`: each thread gets its
own `TID`, set the first time that thread reads it. `gettid` is a real
system call, and a turn shouldn't make one for an answer that never
changes.

The watchdog itself is a `std::thread`, not a tokio task. That's the whole
point: a task would be queued behind the same blocked worker it's meant
to catch. Every 100 ms it reads the heartbeat, and an `IncidentTracker`
decides what to do. A turn that has run past the threshold (750 ms by
default, `[node] loop_stall_snapshot_ms`) is a stall. Each stall gets one
snapshot, however long it lasts; the watchdog re-arms when the loop gets
to a new turn, and takes at most ten snapshots an hour. The tracker never
reads a clock. It takes "now" and the turn's start time as arguments, so
its tests (`a_turn_past_the_threshold_is_captured_once`,
`the_watchdog_rearms_once_the_stalled_turn_ends`,
`snapshots_past_the_hourly_limit_are_rate_limited`) are plain function
calls, with no sleeping and no flakes.

A snapshot reads every thread of Bun from `/proc/self/task/<tid>/`: its
name, its state from `stat` (`R` running, `S` sleeping, `D` in
uninterruptible sleep, which is how a thread waiting on a disk looks), its
wait channel, the system call in flight with its first arguments, and for
any thread that isn't sleeping, the kernel stack, cut to twelve frames.
It goes to stderr, and so to the journal, as one block:

```
bun: agent loop stalled 812 ms in follow_up (consumer_sync/journal), 312 ms past its turn deadline; thread snapshot (pid 4242, 41 threads):
bun:   tid 4250 tokio-runtime-w D wchan=jbd2_log_wait_commit syscall=openat(0xffffff9c, 0xffff8000, 0x80241) [ran the agent loop]
bun:     jbd2_log_wait_commit+0xc4/0x120
bun:     ...
bun:   tid 4251 tokio-runtime-w S wchan=futex_wait_queue syscall=futex(0xaaaa0000, 0x189, 0x0)
bun:   tid 4260 loop-watchdog R [this watchdog]
bun: end of thread snapshot
```

That example is made up, but it's the shape of the answer we hope for:
the worker that last ran the loop, in `D`, in `openat`, waiting for a
journal commit. Kernel stacks need root, which Bun has on a node; without
it each one says `permission denied` and the rest of the snapshot still
comes out. The whole block is capped at 32 KiB.

What about the userspace stack, the Rust function each thread is in? You
can't read another thread's stack from outside it. The usual way is to
signal every thread and walk its stack in the signal handler, which takes
`unsafe` code, calls the unwinder where only async-signal-safe functions
are allowed, and could hang the process we're trying to diagnose. The
kernel's view is enough for this bug: which thread, which syscall, waiting
on what.

The watchdog's integration test does on purpose what we suspect Bun does
by accident. It builds a two-worker runtime whose threads are named
`stall-worker`, begins a turn and then blocks the worker in
`std::sync::mpsc::Receiver::recv_timeout`, a plain blocking wait on a
channel that only the watchdog's sink sends on, once the snapshot is taken.
The test checks for exactly one snapshot, with the `stall-worker` thread
marked as the loop's, in `S`, in `futex`. It first slept a fixed 1.5 s,
which a starved watchdog could miss (#2955), and then slept in 50 ms steps
until the snapshot came. That one failed in a CI coverage run on a runner
short of memory (#3087): the snapshot found the worker in `R` with no
syscall. Nothing was wrong with the watchdog. A thread that wakes from a
sleep is runnable until a CPU picks it up, and on a busy machine that wait
can be long; wake twenty times a second and sooner or later the snapshot
lands in one. The watchdog reported exactly what the thread was doing. A
single wait that nothing but the snapshot ends leaves no such window. Earlier
we said blocking a test runtime on purpose proves only that tokio behaves
like tokio. That's still true, and it's what we need here: a worker that
really is stuck, for the watchdog to see.

The soak keeps the evidence. Each guest report reads the journal lines
since its last read (a `journalctl` cursor file, like the panic count) into
a `loop_stalls` section, and the checker keeps every block in
`loop-stalls.jsonl`. The record lists each stall with the threads that
were in `D` and the one that ran the loop. A failure bundle also gets
`loop-stalls-<vm>.txt`, cut from the journal it copies, so the stall sits
next to the failure it caused. When the next soak stalls, #1707 gets its
answer from the evidence, not from another theory.

#### What the watchdog caught

The watchdog paid for itself in 0.2.8's own release gate (#1853). In the
jobs fast tier's graceful stop and start of the whole cluster, one node
logged a 1,593 ms turn in `deploy_op (finish_fresh_instance)`, with a
discovery journal write of just 46 ms. This time a snapshot came with it,
taken 807 ms in: the thread that had run the loop sat in `epoll_pwait`,
waiting on another task, and one tokio worker sat in `D` state in
`fdatasync`. So no worker was blocked; the loop was simply waiting for a
write, and the turn's own code told us which. After the journal write,
`finish_fresh_instance` wrote the instance's adoption record:

```rust
// LOOP-INLINE: fsync'd persist (#351 decision 2); the slow-disk scenario bounds it
tokio::task::spawn_blocking(move || crate::grill::records::write_record(&dir, &record))
    .await
```

The `spawn_blocking` kept the runtime free, as it should. But the turn
awaited the result with no deadline, and while every node of a cluster
restarts at once, every disk is busy and an `fdatasync` can take over a
second. Decision 2 of #351 had allowed exactly this: an fsync'd persist
may stay inline as long as the slow-disk scenarios keep it in budget. The
gate had just shown a real disk that doesn't, so that allowance is gone.
No turn waits on an fsync now.

The fix uses machinery the loop already had. `off_loop_work` (stage 3 of
#351) runs a piece of work in a task under a `WorkKey`, waits for it
until the turn's deadline, and otherwise answers `StillRunning`; the next
ask finds the same task. Retirement's file removals used it already. The
record write became `WorkKey::PersistRecord`, and the record's builder
only runs on the first ask:

```rust
let record = if self.off_loop_work.started(&key, incarnation) {
    None
} else {
    Some(self.instance_record(instance_id, evidence)?)
};
self.write_record_within_turn(key, incarnation, dir, record)
    .await?
```

`None` here means "collect the write you already started". The task
behind the key owns the record it is writing, so a later ask has nothing
to pass. Four writers changed the same way: a fresh instance's record, a
restart's (and the removal of its predecessor's), a rolling replacement's,
and a signed workload identity's files. Each one's caller already knew
how to ask again. A deploy worker retries `StillRunning` after 100 ms.
A restart step re-delivers its own result after a short sleep, the way
`recheck_restart_create` already did. And a signing's second task, the
file write, goes into the same `JoinSet` as the signing itself, so the
loop's `select!` lands it like any other.

Two things needed care. The first is order. The record is what a
restarted Bun adopts an instance by, so nothing may treat the instance as
running before the record is on disk. The write still comes after the
backend's journal entry and before everything that publishes the
instance: its state, its place in the service map, its log forwarder.
Asking again must not repeat what can't be repeated, and the log
forwarder couldn't: it used to start before the record write, so a second
ask would have started a second one. It starts after the write now.
`no_instance_runs_before_its_record_is_on_disk` polls the status
throughout a slow write and never sees `default__web-0` running without
its record, and `a_fresh_instance_asked_again_starts_one_log_forwarder`
counts forwarders.

The second is a race that couldn't exist before. While the write held the
turn, nothing else ran; now an app can be deleted while its instance's
record is still being written. If retirement's removal finished first,
the late write would put the record back, and the next Bun would try to
adopt an instance that's gone. So retirement answers `StillRunning`
while a write for the same instance is in flight
(`retirement_waits_for_a_record_write_in_flight`), and so does the
identity directory's removal while a signed identity is being written to
it. Two more tests crash Bun at each side of the write: before it lands
the next Bun has nothing to adopt, and after it lands the next Bun adopts
the instance.

Review found one more. `off_loop_work` tells one piece of work from the
next by an *incarnation*, and for an instance that had always been its
`created_at`. But a restart keeps `created_at`, so every launch of an
instance shared one incarnation. Say a restart's write outlasted its turn,
and the instance crashed again before the recheck: nothing collected the
write, the next restart removed the record, and its own write found the
earlier one "started", took that result and wrote nothing. The instance
ran with no record. So the write is keyed by the launch now:
`LaunchEvidence`, read once when a launch starts, carries the moment it
was read, and every ask about that launch passes the same evidence. And,
belt and braces, removing a record first drops any write of it that
landed uncollected. `a_restart_writes_its_own_record_after_an_earlier_write_landed_uncollected`
and its twin with a failed earlier write pin both.

The remaining `LOOP-INLINE` tags on durable writes now say why they're
bounded rather than citing decision 2: a discovery journal write with no
deadline happens only in startup recovery, outside any turn, and every
in-turn caller checks for a write in flight before starting another.
Without the old tags, `loop_rule.rs` holds every new await of a durable
write to the turn's deadline.

The next candidate's gate turned up one the loop rule couldn't have
caught (#1857). A node logged a 1,152 ms turn in `deploy_op
(health_probe_result)`, all of it charged to "journal write". But the
journal write already ran on the blocking pool, and the turn waited for
it only until its deadline, so the deadline should have fired at 500 ms.
The snapshot said why it couldn't: the thread that had run the loop was
itself in `D` state, in `ext4_llseek`. The system call was
`lseek(fd, 0x1badd, 3)`, and whence 3 is `SEEK_DATA`, which Reliaburger
uses in one place: the capture reader that log forwarders use to skip a
log prefix the store has already reclaimed (#1418). `read_chunk` was
async, but it called that `lseek` directly, on whichever runtime worker
polled it. `SEEK_DATA` takes the file's inode lock, and the workload was
appending to its log under writeback, so the call waited as long as the
appender's journal commit did.

That held the worker, and with it the loop. Each tokio worker keeps a
queue of tasks that are ready to run, and the loop's task must have been
in the blocked worker's, since that was the thread that last ran it. So
nothing ran the loop until the `lseek` returned, its
`timeout_at` included. A timeout is just another future, and it can only
fire when its task is polled. Nothing in the loop's code did anything
wrong. Another task, on a worker the loop happened to share, made a
blocking call.

The fix moves the reader's file calls onto the blocking pool in two
hops. One opens the file and reads its metadata. The other does the
`SEEK_DATA`, the seek and the bounded read on that same descriptor.
That's fewer hops than before, because every `tokio::fs` call is its own
`spawn_blocking` underneath. `a_stalled_capture_read_does_not_hold_the_runtime_thread`
stalls the blocking part of a read for 600 ms on a one-thread runtime and
checks that a 20 ms timer still fires. On the old code it fired after
625 ms.

The rule that keeps this fixed can't stop at the loop, because the loop
wasn't where the call was. `src/blocking_rule.rs` parses every file in
`src/` and walks every `async fn`, `async` block and `async` closure. A
file call there that isn't awaited is a blocking one: `std::fs`,
`File::open`, `OpenOptions::open`, `sync_all`, `set_len`, the raw `nix`
calls, and a short list of the crate's own helpers that make them.
"Isn't awaited" is what tells `std::fs::read` from `tokio::fs::read`,
since the tokio one is a future. Names go through the file's `use` items
first, so `use std::fs as disk;` doesn't hide `disk::read`, and the
exemptions match whole resolved paths, so a local function that happens
to be called `run` or `blocking` isn't one. Review caught one exemption
that was backwards: `std::thread::scope` runs its closure on the calling
thread and then blocks it until every thread it spawned has finished, so
the rule counts a scope in async code as blocking. A call inside a closure handed to
`spawn_blocking`, or to one of the crate's three wrappers around it,
passes, and so does one tagged `// BLOCKING-OK: <why>`. The tags so far
are on startup code that runs before any workload does, and on cgroupfs
reads, which the kernel answers from memory. Run against the old capture
reader, the rule flags the `lseek` that caused this. It found 80 sites
when it arrived. We moved the agent's onto the blocking pool and tagged
the rest. That left 25, all in the `relish` CLI, a separate process with
no loop to stall. They're listed in `blocking_rule_baseline.json`, and
the test fails if that list grows, or if a listed site goes away without
being removed from it.

#### One call away

That first version had two blind spots, and we knew it when it went in
(#1860). The capture reader's `lseek` was caught only because its helper,
`data_start`, was on a hand-kept list of five blocking helpers. Move the
call one function further down and the rule went quiet. And it never
looked inside a macro, which sounds harmless until you remember that the
agent loop's turns are `select!` arms.

The first fix is a *fixed point*. A synchronous function is blocking if
its own code makes a blocking call, or if it calls a blocking function.
That definition refers to itself, so you can't answer it in one pass:
`a` calls `b`, `b` calls `std::fs::read`, and when you read `a` you don't
know yet what `b` does. So the rule reads every file in `src/` once and
writes down, for each synchronous function, the first blocking call it
makes itself and every crate function it calls, resolved through the
file's `use` items the same way the calls themselves are. Then it marks
the functions that block directly, and keeps sweeping: any function
that calls a marked one gets marked. Each sweep can only add functions,
and there are finitely many, so it stops. That last state, where one
more sweep changes nothing, is the fixed point. A compiler's dataflow
analyses work the same way. A second read of every file then flags any
call from async code into a marked function. Here's what the failure
message said about the old launch code, with the chain down to the I/O:

```
src/bun/agent/launch.rs in prepare_fresh_instance: Self::oci_spec_with_secrets
  (line 481, via crate::bun::agent::launch::BunAgent::oci_spec_with_secrets
   -> crate::grill::oci::generate_oci_spec_with_decryptor
   -> crate::grill::oci::build_mounts -> std::fs::create_dir_all)
```

It resolves free functions and associated calls, `Self::load(..)` and
`Store::load(..)`, because those name their target. A method called on a
value (`store.load()`) doesn't: knowing which `load` that is needs the
value's type, and `syn` gives us syntax, not types. That's what the old
list is for now. `BLOCKING_HELPERS` stays, for methods and for names that
arrive through a glob import.

The second fix is parsing macro arguments. `syn` stops at a macro call's
tokens, because only the macro knows its own grammar: `select!` has
`pattern = future => body` arms, `vec![0; n]` isn't a list of
expressions at all. So `src/macro_args.rs` parses the shapes our async
code uses. A `select!` gets split into arms. Every bracketed group is one
token tree, so walking the top-level tokens splits at depth 0 without
counting brackets: each `=>` ends an arm's head, and the body runs to
the next comma, or is one `{ .. }` block. Then `syn` parses each piece
as an expression. A `join!`'s arguments are futures it awaits, and any
other macro's comma-separated arguments (`format!`, `assert!`,
`matches!`) are expressions too, if they parse. The head of a `select!`
arm is parsed by a closure:

```rust
let head_parser = |input: ParseStream| {
    syn::Pat::parse_multi_with_leading_vert(input)?;
    input.parse::<syn::Token![=]>()?;
    let future: syn::Expr = input.parse()?;
    // ..then an optional `, if condition`
    Ok((future, condition))
};
let (future, condition) = head_parser.parse2(head.iter().cloned().collect()).ok()?;
```

`head_parser.parse2(..)` calls a method on a closure, which looks odd
if you come from C or Go. `syn` implements its `Parser` trait for every
function or closure that takes a `ParseStream` and returns a
`syn::Result`, so any such closure gets `parse2` for free. In Rust you
can implement a trait for a whole family of types at once, closures
included, and that's how a library hands you methods on things you
wrote yourself.

The parsed expressions raise a lifetime question. The visitor is
`impl<'ast> Visit<'ast> for FileVisitor<'_>`, and its `visit_expr` takes
an `&'ast syn::Expr`: a borrow of the file's syntax tree. The arms we just
parsed don't live in that tree; they're locals in `visit_macro`, and die
when it returns. They can still be visited, because the impl is generic
over `'ast`. It holds for *every* lifetime, so calling `self.visit_expr`
on a local picks the short lifetime of that borrow, and the compiler
checks nothing outlives it. Had we written the impl for one fixed
lifetime, it wouldn't compile.

The agent loop's await rule had its own way into `select!`: it scanned
the arm tokens for `self.method(..)` and for `timeout(..)`. It uses the
shared parser now, so an arm's body is checked like any other turn code
and a `join!` awaits its futures in place. That found two awaits nobody
had looked at: `self.supervisor.grill().state(id).await` inside a
`matches!` in shutdown's stop loop. They're shutdown's last turn, like
their tagged neighbours, so they got the same tag.

Run over the crate, the new rule found 219 sites the old one couldn't
see. 179 were in the `relish` CLI, and 116 of those came down to two
helpers: `BunClient::default_local`, which reads the local context file,
and `BuildInfo::current`, which a dev build works out by packing its
checkout. A baseline that may only shrink would make every new async
command trip over them. So the read inside each carries a CLI tag (a
one-shot read before the command does anything long-lived), and the
baseline lists the other 63 beside the first 25. `relish mcp` is the
exception. It's a server and runs for hours, so it gets no tag: its one
call of `default_local` now goes through `spawn_blocking`, and its other
sites stay in the baseline where we can see them. The 40 on the node's
side went three ways:

- **Moved off the runtime.** Building a container's OCI spec writes each
  inline config file and creates the identity mount directory with
  `std::fs`, and the agent loop did it inline in `prepare_fresh_instance`
  and `prepare_rolling_instance`. That's the #1857 shape exactly: disk
  writes on the loop's own worker. Now `oci_spec_off_runtime` builds the
  spec on the blocking pool (the secret decryptor is `!Send`, so it's
  made and used inside the closure). The metric and log stores' directory
  listings for every query and the rollup hydration, the rootless
  runtime's socket checks under `/tmp`, the build runner's scratch
  directory, and the upgrade marker read moved to `spawn_blocking` too.
  So did the node-pressure fault's cgroup setup and teardown, after
  review caught a tag that wasn't true. The first pass had tagged
  `remove_fault_cgroup` "cgroupfs, no disk behind it". It writes
  `cgroup.kill`, then retries `remove_dir` up to 20 times with a
  `std::thread::sleep` of 10 ms between tries: up to 200 ms on a runtime
  worker. A tag is a claim about the code under it, and nothing checks
  the claim. The rule now counts `std::thread::sleep` as blocking too.
- **Tagged cgroupfs and procfs.** Most of the rest were reads and writes
  of `cgroup.procs`, `cpu.max` or `/proc/<pid>/stat` behind a helper or
  two: fault reversals, egress cgroup ids, task-group pid lists,
  adopted-process polls. The
  kernel answers those from memory, so they carry
  `// BLOCKING-OK: cgroupfs, ...` or `procfs, ...`.
- **Tagged startup.** Opening the Raft stores, the metrics store and the
  rollup store, the metrics archive owner, and identity restore during
  adoption all run before the agent loop does, and offline recovery runs
  with no node at all.

What it still can't see: a method on a value whose name isn't listed, a
function behind a glob or a `pub use` re-export, and a `Drop` impl. That
last one is worth remembering. The build runner's scratch directory
removes itself with `remove_dir_all` when it's dropped, and a drop runs
wherever the value goes out of scope, async code included. No call
appears in the source at that point, so a syntax-based rule can't flag
it.

#### The method on `self`

One kind of method call does name its target: `self.load()`. Inside an
`impl Store` block, `self` is a `Store`, so `self.load()` is
`Store::load(self)` written another way. The rule followed `Self::load`
but not `self.load()`, and review found it was skipping 11 node-side
sites that way (#1887). Upgrade `prepare` read the history file a few
lines below the marker read #1870 had just moved off the runtime. runc's
`apply_image_config` resolved the image's user from the rootfs and
chowned the identity directory, on the task that started the container.
Now the visitor resolves `self.m()` through the enclosing `impl`, and
both are on the blocking pool: `reverted_upgrade_ids_off_runtime` (now
`reverted_upgrade_ids`) reads
the history in `spawn_blocking`, and `apply_image_config` became a free
function, since all it needed from `self` was one `bool`. It moves the
spec into the closure and hands it back as the result, so nothing on the
runtime borrows it in the meantime.

That fix covered `prepare` but left the method it sat beside. The 0.3.6
candidate's eight-hour final caught an 805 ms agent-loop stall with a
runtime worker in `read()` of `upgrade/history.jsonl`, a page-cache miss
under I/O pressure (#2915). `UpgradeManager::status()` read the marker
and the history on the calling thread, and the agent loop called it to
answer `relish upgrade status`; the version endpoint the leader polls
read the reverted ids and stat'ed the marker the same way. The rule
missed both because they're methods on a value, `manager.status()`, and
`status` is too common a name to list: every HTTP response has one. So
the async API now has the plain names. `status()`,
`reverted_upgrade_ids()` and `upgrade_in_flight_off_runtime()` are
`async fn`s that read in `spawn_blocking`, and the agent loop answers
the status from a spawned task, the way it answers `relish status`. The
one synchronous reader left is `status_blocking()`, whose name is long
enough to put in the rule's `BLOCKING_HELPERS` list along with
`upgrade_in_flight`. Calling either from async code now fails the check.
The test that proves the read moved puts a FIFO where the history file
goes: reading a FIFO waits until something opens its write end, so a
read on the test's single runtime thread would stop a 50 ms timer from
firing first.

The rest came down to three reads the kernel answers from memory. The
job runtime asks `executor_support` on the agent loop, and its first
call probes the kernel by making and removing a scratch cgroup. It's
cached in a `OnceLock` (a value computed once, the first time anything
asks), so Bun now asks once at startup, on the blocking pool, and the
loop only ever reads the cached answer. A process's start time and the
boot ID are one procfs read each, and the volumes directory's device is
one `stat` of an inode cached since startup. Those carry tags.

The same review found three places where the macro parser dropped code
without saying so. A `select!` arm like `=> Ok::<(), Error>(())` has a
comma inside its turbofish that no bracket holds, so splitting at the
first top-level comma cut the arm in two, and both halves failed to
parse. A `matches!(std::fs::read(p), Ok(v) if v.is_empty())` has a
second argument that's a pattern, not an expression, and one bad
argument used to lose them all. Both now try a piece with its first
comma, then its second, and keep the shortest prefix that parses, so a
piece that isn't an expression only hides itself. The third was about
names, not parsing. `BunAgent`'s methods are split across a dozen files
that start with `use super::*`. A glob import leaves no alias to follow,
so each file resolved `BunAgent` to a type in its own module, and a
`Self::helper()` call between two of those files never matched. The rule
now indexes where every struct and enum in the crate is defined, and a
name a glob brought in resolves to the one place it's defined. That
found nothing new today, but it would have hidden the next one.

It also changes how to read #1606, #1707 and #1853. Each was diagnosed
as a slow write the turn waited for. A blocking call on a shared worker
looks the same from the turn's side, and only a thread snapshot tells the
two apart. #1853's snapshot did: no worker was blocked there. The others
had no snapshot, so some of their history may be this instead.

#### The close that stopped the clock

0.3.4's eight-hour jobs final had one slow turn, and it didn't fit the
story the last few sections told (#2565). A `consumer_sync/activate`
turn took 1,073 ms against its 1 s budget. The step waited on a discovery
journal write, a `spawn_blocking` save and fsync, under
`timeout_at(turn_deadline)`, which was 500 ms away. The write took
1,083 ms. So the timer fired about 570 ms late, in the same 10 ms as the
fsync finished. Why would a timer care when an fsync finishes?

The watchdog's snapshot answered half of it. No thread was in
`epoll_pwait`. Tokio has no timer thread of its own: a worker with
nothing to run parks, and one parked worker at a time holds the *driver*,
the `epoll` wait that also sleeps until the next timer is due. When that
worker wakes, it lets go of the driver and runs whatever woke it. Another
worker takes the driver over only when it parks in turn. So if the
worker that last held the driver picks up a task that blocks, and every
other worker is asleep on its own condition variable, nobody waits on
`epoll` and nobody fires timers. Every deadline in the process is late
by however long that task blocks. The loop's code did nothing wrong
again; it just had nobody to wake it. When the fsync finished, its
blocking thread woke a worker from outside the runtime, that worker
parked on the driver, and the overdue timer fired at once.

The other half was two threads in `D`, both behind the ext4 journal. One
was in `close()`, inside `ext4_orphan_del`: the last close of a file
someone had already deleted, so the kernel was freeing the inode there
and then. The other was in an 8 KiB `read()`, updating the file's access
time. Which files? The snapshot gave the syscall and its first argument,
`fd 0x4f`, and nothing more.

So the snapshot now resolves it. For a thread in `D` whose syscall takes
a file descriptor first (`read`, `close`, `fsync` and the rest of
`FD_SYSCALLS`), it reads the link `/proc/self/task/<tid>/fd/<fd>`. A
thread shares its process's descriptor table, so that's the same link as
`/proc/<pid>/fd/<fd>`, and it fits the fake `/proc` tree the tests
already build:

```
bun:   tid 1127 tokio-runtime-w D wchan=jbd2_log_wait_commit syscall=read(0x90, 0xffff8000, 0x2000) fd 144 -> /var/lib/reliaburger/logs/web/segment-17.log
```

The kernel marks an unlinked file's path ` (deleted)`, which is exactly
the hint the close case needs. Except the close case can't have it.
`close()` takes the descriptor out of the table first and only then
drops the file, so a thread stuck freeing the inode has nothing left to
resolve. The snapshot says `fd 79 -> not open: a close has already
released it` rather than nothing, and
`a_close_in_flight_has_already_let_go_of_its_fd` pins that. Only threads
in `D` are resolved: one sleeping in `read()` is waiting on a pipe or a
socket, not on the disk.

That left us hunting for the close by reading code. A blocking-call rule
already caught every `std::fs` call in async code, so this had to be
something it couldn't see, and there was a big one. A `tokio::fs::File`
does its reads and writes on the blocking pool, but it has no `Drop` of
its own: dropped while idle, it closes its file on whatever thread drops
it. In async code that's a worker. Usually a close costs nothing. The
last close of a deleted file costs a journal commit.

The best match was in task-array result compaction, which the jobs tier
runs after every finished run. `compact_run` rewrites a run's results on
the blocking pool and unlinks its ledger and live index. Then, back in
async code, `indexes.insert(batch_id, index)` put the compact index in
the map and dropped the old `Arc<TaskResultIndex>` it returned, which
held the live index's `std::fs::File`, now deleted. That's
`ext4_orphan_del` on a worker, once per finished run. The ledger writer
had the same shape when a run's directory was removed under it, and the
snapshot export's spool, a `NamedTempFile` that deletes itself on drop,
did it with a file that can be gigabytes. The 8 KiB read we couldn't
place: every 8 KiB read we found already ran on the blocking pool, so
that one stays open until the new snapshot names it.

The fix is a wrapper, `DropOffRuntime<T>`, which does for any value what
`ScopedDir` already did for a directory (#1871): when it's dropped inside
a runtime, it hands the value to the blocking pool to be dropped there.

```rust
pub struct DropOffRuntime<T: Send + 'static> {
    value: ManuallyDrop<T>,
}

impl<T: Send + 'static> Drop for DropOffRuntime<T> {
    fn drop(&mut self) {
        // SAFETY: `drop` runs once, and nothing reads `self.value` after
        // this; it is the only place the value is taken out.
        let value = unsafe { ManuallyDrop::take(&mut self.value) };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn_blocking(move || drop(value));
            }
            Err(_) => drop(value),
        }
    }
}
```

`Drop::drop` gets `&mut self`, a borrow, but `spawn_blocking` needs to
own the value to move it to another thread. You can't move a field out
of a borrow; Rust would be left with a half-empty struct whose own drop
then runs on a value that's gone. `ManuallyDrop<T>` is a wrapper the
compiler never drops by itself, and `ManuallyDrop::take` moves the value
out of it. That's `unsafe` because nothing stops you taking it twice, so
the `SAFETY` comment says why we don't: `drop` runs exactly once. The
other way is an `Option<T>` and `take()`, which is safe but makes every
`Deref` handle a `None` that can't happen. `T: Send + 'static` is what
`spawn_blocking` demands: the value crosses threads, and it mustn't
borrow anything that could die first.

The wrapper derefs to the value, and passes `AsyncRead`, `AsyncWrite`
and `AsyncSeek` through, so a wrapped file still streams through axum's
`ReaderStream`. Async code opens files with
`crate::off_runtime_drop::open` (and `create`, `open_with`, `from_std`),
which wrap at once. The compaction drops its replaced indexes through
it, `delete_unknown` pulls the forgotten ones out of the map with
`HashMap::extract_if` (it removes and yields every entry the closure
picks) and wraps them, and a ledger writer's task returns its ledger
wrapped, because a `JoinHandle` dropped early leaves the task to drop its
own output, on a worker. The capture-file readers, the registry's blob
download, which garbage collection may delete mid-stream, and the log
archive download open their files the new way too.

One file is deliberately left alone. An upgrade candidate's handle must
be closed before the candidate runs, because Linux won't exec a file
that's open for writing, so a close that happens "later, somewhere else"
would turn into `ETXTBSY`. It carries a `BLOCKING-OK` tag saying so.

"Later, somewhere else" bit the snapshot spool too, more quietly
(#2600). A drop through the wrapper is detached: `spawn_blocking` queues
the drop and the caller carries on without its `JoinHandle`. So
`export_snapshot` could return while its spool file still existed, and
on a loaded host the test that checks the spool is empty afterwards
found one file left. The test was right to ask. The sweep exports one
snapshot after another, and each export sizes its spool quota from the
filesystem's free space, which a previous archive of gigabytes still
held. So the wrapper gained `drop_and_wait`, an `async fn` that takes
`self` by value, sends the value to the blocking pool and awaits that
task:

```rust
pub async fn drop_and_wait(self) {
    let mut this = ManuallyDrop::new(self);
    // SAFETY: `this` is never dropped, so this is the only take.
    let value = unsafe { ManuallyDrop::take(&mut this.value) };
    // ... no runtime: drop in place and return
    let _ = tokio::task::spawn_blocking(move || drop(value)).await;
}
```

Taking the value out needs the same trick as `drop`, plus one more
step. A method that takes `self` would run `Drop` on it when it returns,
and that `Drop` would take the value a second time. Wrapping `self` in
its own `ManuallyDrop` switches that drop off. `export_snapshot` now
runs the upload, manifest and receipt in `publish_spooled`, which
borrows the spool, and whatever that returns, it awaits
`spooled.drop_and_wait()` before returning. The only path left to the
detached drop is a cancelled export, whose future is dropped mid-await,
and the next sweep's `clear_spool` covers that.

The rule learnt two things. It now flags opening a `tokio::fs::File` in
async code, awaited or not, since the await only covers the open. And it
flags synchronous reads on a handle the code already holds:
`.read(buf)`, `.read_to_end`, `.read_exact`, `.read_line`, `std::io::copy`.
Those names belong to tokio's `AsyncReadExt` too, and a tokio read
needn't be awaited where it's written: one is handed to `select!`, another
to `timeout`. Without types, the rule tells them apart the way the
compiler does, by what's in scope: a method only means `std::io::Read`'s
if that trait is imported, so the rule looks for these reads only in
files that import `Read`, `BufRead` or `FileExt`. `.read()` with no
argument is a lock, and `.read(true)` is an `OpenOptions` builder, so
neither counts. It doesn't follow a synchronous helper that reads this
way: every decoder reads an in-memory buffer with the same methods, and
a helper that opens its own file is caught by the open already.

Then it learnt to flag dropping a `std::fs::File` in async code, at
least where the type is written down. An async function that takes a
`File` by value owns it, and closes it when it returns, on a worker. So
does one that binds `let file: File`, or a `BufReader<File>`, or an
`Option<File>`: the rule walks the type's generic arguments, stops at a
reference (a borrow drops nothing) and stops at `DropOffRuntime`. The
other way a file reaches async code is back from the blocking pool, so
the rule also looks at each closure it hands to `spawn_blocking`. One
that declares `-> io::Result<File>`, or whose last expression is a
`File::open`, an `OpenOptions` chain's `.open()`, or one of those behind
`?`, `Ok(..)` or `.map_err(..)`, returns a file for async code to drop.
`File::open(path).map(DropOffRuntime::new)` doesn't count: by then it's
wrapped.

`syn` parses a closure's return type into a `syn::ReturnType`, an enum
with two variants: `Default` when none is written and `Type(arrow, ty)`
when one is. That's why the check is a `match`, one arm per variant:

```rust
let returns_file = match &closure.output {
    syn::ReturnType::Type(_, ty) => self.owns_std_file(ty),
    syn::ReturnType::Default => self.opens_std_file(&closure.body),
};
```

The first pass over the crate found four such files, all in the
`relish` quickstart: an anonymous `tempfile()` bundle, built on the
blocking pool and handed to a Lima or SSH child as its standard input.
That's the `ext4_orphan_del` shape exactly, but in a CLI that has no loop
to stall, so they joined the baseline with the CLI's other sites. Bun
had none left.

A cold review found two holes and one false alarm. The parameter check
ran for free functions and `impl` methods, but not for a trait's default
`async fn` body, nor for an `async |file: File|` closure, so both now
check their parameters the same way. The false alarm was the fix itself:
`async fn f(file: File) { spawn_blocking(move || drop(file)).await }`
hands the file to the pool, which closes it there, yet the rule flagged
it and would have asked for a `BLOCKING-OK`. Before it checks a
function's parameters, the rule now walks the body once with a second,
smaller `Visit` implementation, `HandedOff`, which collects every name
mentioned in a closure handed to `spawn_blocking` or one of the other
off-runtime calls. A parameter on that list isn't a hit. `HandedOff`
holds a shared borrow of the main visitor (`&'v FileVisitor<'a>`), so it
can ask the same `off_runtime_function` question without copying the
rules. The borrow ends before the main visitor records anything, which
needs `&mut self`, and the compiler checks that order for us. Without
types it can't follow a move, so a file handed off on one branch and
dropped on the other still passes. That trade favours fewer false
alarms over catching every last drop.

What it still can't see is a value that holds a file with no type
written where async code gets it: the `Arc<TaskResultIndex>` above looks
like any other `Arc`, and `let index = spawn_blocking(..).await?` says
nothing about what came back. That needs types, and those we wrapped by
hand.

The test is the first in the loop harness to show the 0.3.4 shape
exactly. `a_close_stalled_on_another_task_does_not_hold_a_consumer_turn_past_its_deadline`
runs the agent on a two-worker runtime, stalls a consumer step's journal
write well past the deadline, and has a sibling task wake on a timer and
drop a handle whose close holds its thread for 1.5 s. Woken by a timer,
the sibling runs on the worker that was driving the timers. Dropped
plainly, the worst turn took 1.70 s in six runs out of six. Dropped
through `DropOffRuntime`, every turn ended at its deadline. We kept only
the passing version: the failing one pins which worker tokio picks, and
that's tokio's to change.

Its first verdict was "the worst turn took under 750 ms": the 500 ms
deadline plus 250 ms of slack. That's a bet on the host's speed, and a
sweep of the suite for bets like it (#2801) put this one in its riskiest
tier. A coverage build runs three to ten times slower, and a turn's
bookkeeping after its deadline grows with it. So the bound is now the
close itself, stretched to 2 s. The sibling starts the close while a
turn waits for its deadline, and a close that holds the timers can't let
that turn end until the close is over: past 2 s, whatever the host. A
turn that waited out the stalled 2.5 s write fails the same bound. A
turn that gave up at its deadline has 1.5 s to spare. The bound didn't
get looser so much as it got a reason.

Even 1.5 s isn't enough everywhere. Run at background priority on a
laptop with a load average of 28, one of these turns took 11 s. Wall
time alone can't tell that host from the bug: both make tokio's timers
fire late. A plain OS thread can. `HostLateness` sleeps 10 ms at a time
on a thread of its own, outside tokio, and keeps the worst overrun. The
bug stalls one tokio worker in a system call, which that thread never
notices. A starved host makes every thread late, that one included. So
the bound is the close plus the host's lateness: 2 s on a host with CPU
to spare, where the bug still fails it, and only as loose as a starved
host makes it.

Two older scenarios, the startup retirements whose leader or runtime
inventory is slow, keep the 750 ms bound, plus however late the
runtime's own timers fired while they ran. A `TimerLateness` probe on
the same current-thread runtime sleeps 10 ms at a time and keeps the
worst overrun it sees. That matters because the failure they guard
against is an idle wait: a turn that waits a fixed second instead of
until its deadline. An idle runtime fires the probe on time, so on a
quiet host the bound stays at 750 ms and the fixed second still fails.
A host so busy that its timers fire half a second late can't tell the
two apart in wall time, and the bound stops pretending it can.

The rest of the sweep's agent-loop entries took one of three routes.
Where the test controls when the slow thing ends, a barrier, a leader
held behind a `watch` gate, or a 60 s health probe, a tight timeout
became a generous one, because the failure it catches is "never", not
"late". Where the property is an ordering, it became one:
`concurrent_sigterm_ignoring_stops_overlap` used to prove two stubborn
stops overlapped by finishing in under two graces, and now waits until
both instances are `Stopping` at once, which serial stops never are.
And where everything the test waits on is a tokio timer, it runs on a
paused clock, so "the status read took no time" means exactly that.

The sweep's second tier (#2955) was the same bets at better odds, and
mostly the same three routes. Every loop-harness scenario that asks "was
status answered within the 1 s budget, and did no turn take longer?"
now starts a `HostLateness` probe with the agent and adds its worst
overrun to the budget. The slow work in those scenarios lasts 2.5 s, so
on a quiet host the verdict is the 1 s it always was. Where a count says
what the clock was standing in for, the test counts instead. A snapshot
request has to jump a queue of twenty slow statuses: it now counts how
many were answered while it waited, not how long it took. An abandoned
snapshot request mustn't be built: the mock runtime now counts inventory
reads, and one is allowed. A restart tick mustn't wait for a kill: the
mock holds every kill until the tick is over, so a tick that waits never
ends. And a test that read the wall clock for a minute's window, the
autoscaler's, now takes a fixed instant. Run at the wrong moment, the
minute turned between writing the sample and reading the window.

Its neighbour in Mayo had the same flaw and a stranger one.
`MayoStore::query_avg` read the clock itself, and its design doc said the
autoscaler used it. Nothing did: the autoscaler reads the rollup store.
So the function went, and the one thing its test checked that the real
path's tests didn't, that a minute before the window stays out, moved to
the autoscaler's test. A test of code nobody calls only proves that code
works.

The second batch, the grill, the cluster code and everything else,
leaned on counting even harder. A reconciler test that waited "three
cycles" waited six seconds, and a busy host's cycles are longer than
two. The stand-in leader now counts its placement polls, one per cycle,
so the test waits out cycles, however long they take. A refused-client
test counts the clients its turn served: each takes at least 100 ms, so
no more than three fit in a 250 ms budget, and a loaded host only makes
that fewer. A registry test that wanted "refused before hashing" used to
read that off a 100 ms deadline; the token code now counts the hashes on
its thread, and the test asserts there were none. A slow close mustn't
hold the runtime: the test checks that a 20 ms timer fired while the
5 s close was still going, not how late it was. And a fake blob store
that stalled for 1.5 s, racing a 0.3 s stall detector, now stays silent
until the test lets it go.

One budget doesn't use the wall clock at all.
`a_large_consumer_view_change_takes_each_turn_well_within_the_budget`
counts the CPU a turn uses (#1140), which a busy host can't inflate.
Line coverage can: it adds a counter to every branch. A build
instrumented with `cargo llvm-cov` runs its tests with
`LLVM_PROFILE_FILE` set, so in that build the budget is the whole
second instead of half of it. The worst turn ever measured used
116 ms, and the mutant that adds 2 s of CPU still fails.

The third batch, the API's tests, found that a fixed sleep is often a
signal nobody wired up. Six tests check that a settled leader serves a
request after its followers miss one heartbeat round. They used to heal
the partition after 300 ms and hope that landed inside the request's 3 s
budget, and after its first round. On a quiet host it usually landed
before that round, so the test passed without ever missing one. Now the
council node counts, under `#[cfg(test)]`, each time a request waits on
the quorum: a round `confirm_leadership` has to retry, or a write handed
to Raft. The test heals once that count moves. The first version counted
only retried rounds, and the CA finalise route, which just writes,
never moved it: the stress run hung there at once. A revoked token's event stream
works the same way: the test reads until the stream's own warning frame,
then records the event that mustn't arrive, instead of sleeping three
re-check intervals. A host-path check that stalled for 300 ms, racing a
20 ms timeout, now waits at a gate the test opens; the gate opens on drop
too, so a failing test can't leave a blocking thread stuck. A token that
lived 2 s is made after the three-node council is elected, not before.
And two wall-clock budgets went. Assembling a 1,000-app summary had to
take under 250 ms of CPU, which measures the build and the host, not the
code; `make test-hollow` already holds a real summary to its 1 s budget.
A refused peer had to cost under a second, but the peer timeout is
700 ms, so that bound couldn't tell a refusal from a stall anyway.

The summary's peer timeout had no test of its own, and the one test near
it used a peer that refused at once, which never needs a timeout. The new
peer accepts the connection and then says nothing. The cluster client has
no overall request timeout, so `SUMMARY_PEER_TIMEOUT` is all that stops
the summary waiting on it. With the timeout set to an hour, the test hits
its 30 s hang guard; with it in place, the summary comes back partial,
naming the peer, in under a second.

The third tier was lower risk: about ninety entries whose bounds were
already five to fifty times the work. For each, the first question was
whether a busy host could fail it at all. A health probe loop on a
listener bound before the server starts can't: connections queue in the
backlog. Nor can a check that something does *not* happen within a short
window, since a slow host only makes that easier. The rest were the
familiar shapes. Where the failure is "never", a deploy held until the test
releases it or a council that never elects, the bound became a hang guard
of 10 to 60 s. Eight copies of a single-voter "wait for leader" loop fell
through silently after two seconds and let a later write fail for no
visible reason; they now share `wait_until_leading`, which panics with a
clear message after a minute. Where the bound tells two outcomes apart,
we moved the thing it's compared with rather than the bound. A stop must
take the app's grace, not the default, so the default went from 30 s to
120 s and the bound to 60. A future CA window that opened 30 s out now
opens a day out. A relayed leader hint a second short of its 60 s expiry
now has thirty seconds to spare. And a 600 ms stalled read that a timer
had to beat by half became a 3 s read that the timer only has to beat.

The second half of the tier went the same way, with a few new twists.
Twenty-odd copies of "wait for the council to elect" now share one
`ELECTION_HANG_GUARD`, and the single-voter ones call
`council::wait_until_leading`, the unit-test twin of the suite's helper.
Two tests had a timer standing in for an event. One healed a network
partition 300 ms after it started, hoping the lease write landed inside
that window; it now heals when the leader has the lease. The other swept
a drain thirty times, 10 ms apart, and called it stuck if nothing
finished, when the stuck drain only finishes at its 600 ms deadline. The
deadline is now 3 s and the sweep runs until a second before it. The disk
wipe's guard, which ignores a "y" typed within 300 ms of the question,
now runs on paused time: the operator's clock only moves when nothing is
runnable, so a busy host can't make an early answer look late. A reusable
executor's cold start, cancelled while it waited for its helper to
connect, had to end within 5 s. A start that ignored the cancellation
waits out the 10 s accept timeout, and a timer never fires early, so the
accept timeout itself is now the bound. And a
Python test that read the wall clock twice now fixes the checker's
clock with `unittest.mock`, so it can assert the exact `--since` it
expects.

Three more turned up outside the list. A leader without a quorum must
answer 503 rather than forward to itself, and the test proved it for
fourteen routes, each waiting out the 3 s `LEADER_CONFIRMATION`: 47 s,
against nextest's 60 s kill. The council node now takes a test-only cap
on that wait, the way the task-array service takes its write timeout,
and at 300 ms the same fourteen 503s take under three seconds. Pickle's
paced-peer tests sent a chunk every 50 ms against a 250 ms idle limit,
so a 200 ms stall failed them. Now the gaps are 20 ms against limits of
a second or more, and each test switches off the limit it isn't about:
the idle tests get the production floor's 30 s grace, and the floor test
a 30 s idle limit. Counting the idle limit from the request instead of
the last chunk still fails the steady-peer test, and switching the floor
off still fails the trickle test. The last one proved nothing at all. A
cheap request had to answer within 5 s while a 16 MiB blob hashed, on
two workers, so the second worker would have answered even with the
hash on the first. The test now runs on a current-thread runtime, and
under `#[cfg(test)]` the store holds the hash until the test lets it
go. A hash on the async thread would hold the only thread, so the test
could only go on once the hold gave up by itself, and it checks for
that. We moved the hash onto the async thread to be sure, and the test
failed.

The gated suites, which only `make test-linux`, `make test-cluster` and
their neighbours run, came last. Some of their bets were on who gets
there first. A DNS test slept 100 ms "to let the responder bind"; now it
binds the socket before it spawns the task that serves it. A status read
mustn't queue behind four slow state reads, and the test timed it
against 250 ms; now it checks that one of the four is still running when
the answer comes, which a read that queued could never see. Others bet
on the host. A spinning container had to read as more than half a core,
but on a crowded host a spinner gets only its share, so the test now
reads the cgroup's `usage_usec` around the collector's window and asks
that the collector saw at least half of what the kernel counted. Where a
bound has to stay tight, the `HostLateness` probe moved into
`tests/support/`, and the bound grows by however late the host ran a
thread. And some bet on production timing. A database controller fails
over after seven missed checks, fourteen seconds, which a slow host can
spend starting the app the first time. The test drives one controller
through two thresholds: a patient one while an app it wrote starts, the
real one where the failover is the point.

Files aren't the only things with an inode behind them. The 0.3.6 gate
caught an 826 ms turn whose worker sat in `close()`, under
`ext4_evict_inode`, with the journal busy (#2924). By the time anyone
looked, the descriptor was gone, but the likeliest owner was the
reusable executor's control socket. Starting an executor binds a Unix
socket at a path, waits for the helper to connect, then unlinks the
path. A listening `AF_UNIX` socket keeps its path's inode alive, so when
`start` returns and drops the listener, that's the last reference to an
unlinked inode, and the close frees it, on the worker. The bind already
ran on the blocking pool (#1707). The close didn't, because a
`tokio::net::UnixListener`, like a `tokio::fs::File`, closes wherever
it's dropped.

The fix is the same wrapper. The bind moved out of the executor, which
only builds on Linux, into `off_runtime_drop::bind_unix_listener`, so its
tests run on every platform, and it now returns
`DropOffRuntime<UnixListener>`. That covers both executor backends and
every early return after the bind, since `?` drops the listener as
surely as the end of the function does. `start` still hands it to
`launch` as `&listener`, and that still compiles where `launch` asks for
`&UnixListener`: `DropOffRuntime` implements `Deref`, so the compiler
turns a `&DropOffRuntime<UnixListener>` into a `&UnixListener` by
itself. That's deref coercion, the same rule that lets a `&String` go
where a `&str` is wanted.

The test has to tell a close on the worker from one on the pool, and a
real close is far too quick to time. So it holds the pool's only thread,
binds and unlinks a socket, drops the listener, and asks the kernel
whether the descriptor is still open: `fcntl(fd, F_GETFD)` reads the
descriptor's flags and fails with `EBADF` on a closed one. Before the
fix, the listener closed inside `drop`, and the descriptor was already
gone. After it, the close waits in the pool's queue, so the descriptor
stays open until the test lets the pool go. `libc::fcntl` is a C
function, and Rust can't check what a C function does with its
arguments, so every call to one is `unsafe`; the `SAFETY` comment says
why this one can't do harm.

The blocking-call rule learnt the shape too. It flags tokio's
`UnixListener::bind` and `UnixListener::from_std` in async code, the way
it flags `tokio::fs::File::from_std`, and std's `UnixListener::bind`
there as blocking, since it creates the inode on the worker. The one
sanctioned `from_std`, which `bind_unix_listener` wraps at once, carries
a `BLOCKING-OK` tag.

#### The line that stopped the clock

The next blocking call on a worker came from the one place every
subsystem shares: its diagnostics (#2592). Profiling #1412's hollow
fleet on a busy Mac Studio, with Bun's stderr redirected to a file on a
loaded disk, `sample` found 900 to 1,800 samples in `Stderr::write_all`
on tokio workers. Each `eprintln!` waited tens of milliseconds in
`write(2)`, every apply phase grew by 10 to 100 ms, and the whole process
stalled for up to 5 s at a time. It looked like lock contention. It was
the logs.

There's nothing wrong with `eprintln!` itself. It formats the line and
writes it to file descriptor 2 on the thread that called it, and Rust's
stderr is unbuffered, so a line with three arguments is several writes.
Usually each one costs a microsecond. But stderr is whatever the
supervisor connected: a pipe to the journal, a file, a terminal. When it
can't keep up, the write waits, and so does the worker, the tasks queued
behind it and, if it was the one driving tokio's timers, every deadline
in the process. That's the close from the last section with a write in
its place.

The loop harness reproduced it the same way. A sibling task wakes on a
timer while a consumer step's journal write is stalled and prints two
lines to a stream whose every write takes 1.5 s. Printed on the worker,
the worst turn took 9.2 s in five runs out of five: two lines, a few
pieces each, 1.5 s a piece. And with a pipe nobody reads, it never ends.
`src/diag.rs` keeps that one as a test: a runtime with one worker, a
pipe as stderr that the test holds but never reads, and a task printing
lines. Once the pipe's buffer is full, `write` waits for good, so the
only thread that could fire the timer is stuck, and a 100 ms sleep never
ends.

The first version wasn't quite deterministic. It started the sleep and
the printing together and let the printing fill the pipe, 2 MB of lines
against a buffer of 16 to 64 KiB. Usually the pipe filled in a few
milliseconds. On a laptop at load 8, the worker once spent the whole
100 ms short of full, the timer fired on time, and the control failed.
Now the fixture fills the pipe before the runtime starts: it sets
`O_NONBLOCK` on its stderr with `fcntl`, writes 4 KiB blocks and then
single bytes until the kernel answers `EAGAIN` ("would block"), and
clears the flag again. The single bytes matter: a 4 KiB write that
doesn't fit can leave up to 4 KiB free, room for 40 more lines. After
that, the very first `eprintln!` blocks, whatever the host's load. The
test asserts that the sleep never ends, rather than that it ends late.

The other half, the same sleep beside `diag!`, had the opposite problem.
It asserted that the sleep ended within a second, and on the Mac Studio
at load 18 it once didn't. A busy host can leave any process off the CPU
for that long, so the bound measured the host, not `diag!`. Stopping the
fixture with `SIGSTOP` for 1.2 s in the middle of its sleep makes the
same failure every time. The question the test asks is whether the
worker was stuck, and a stuck worker never fires the timer at all. So
that half now asserts only that the sleep ends, and the fixture waits
30 s before it calls the worker stuck. The two halves are now the same
check with opposite answers.

The project's rule is that diagnostics are lines on stderr, with no
logging crate, and we kept it. `tracing` or `log` would bring levels,
targets and subscribers we don't need, and a non-blocking appender is
something we'd still have to configure. What we needed was smaller: the
same lines, written by a thread that isn't a worker. So Bun's code now
prints with `crate::diag!`, which takes exactly what `eprintln!` takes:

```rust
#[macro_export]
macro_rules! diag {
    () => {
        $crate::diag::emit($crate::diag::Stream::Stderr, format_args!(""))
    };
    ($($arg:tt)*) => {
        $crate::diag::emit($crate::diag::Stream::Stderr, format_args!($($arg)*))
    };
}
```

We met `macro_rules!` in chapter 9. `$($arg:tt)*` matches any sequence
of tokens, and the body passes them on unchanged, so
`diag!("bun: {error}")` captures `error` just as `eprintln!` would.
`#[macro_export]` puts the macro at the crate's root whatever module
defines it, which is why it's `crate::diag!` inside the library and
`reliaburger::diag!` in `bun.rs`. `$crate` is how a macro names its own
crate wherever it's expanded. `format_args!` is the compiler's own
formatting macro: it doesn't build a `String`, it builds a
`fmt::Arguments`, a value that knows how to write itself, which `emit`
turns into a `String` only when it needs one. `diag_stdout!` does the
same for the handful of lines Bun prints on stdout.

`emit` formats the line where it's printed, which is only memory, and
hands it to one writer thread over a bounded channel:

```rust
pub fn emit(&self, stream: Stream, args: fmt::Arguments<'_>) -> bool {
    let mut text = fmt::format(args);
    text.push('\n');
    let dropped_before = self.dropped.swap(0, Ordering::Relaxed);
    let line = Message::Line { stream, text, dropped_before };
    match self.sender.try_send(line) {
        Ok(()) => true,
        Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
            self.dropped.fetch_add(dropped_before + 1, Ordering::Relaxed);
            false
        }
    }
}
```

The channel is the standard library's `std::sync::mpsc::sync_channel`,
not tokio's: the callers are tokio tasks and plain threads alike, and
the receiver is a plain thread. `sync_channel(8192)` makes a queue that
holds 8,192 messages. Its `send` would wait when the queue is full, which
is the very thing we're avoiding, so `emit` uses `try_send`, which hands
the message back at once instead. A full queue means the writer is stuck
behind a slow stream, and then the line is dropped and counted. A
missing diagnostic is better than a node stalled by its own logs. In Go
you'd write the same with a buffered channel and a `select` with a
`default` case.

The count travels with the next line that does get in. `dropped` is an
`AtomicU64`, and `swap(0, ..)` reads it and zeroes it in one step, so the
writer can print `bun: 7 diagnostic line(s) dropped here: the output
stream was too slow` exactly where the gap is, not wherever it happens to
notice. If that line doesn't get in either, the count goes back.
`Ordering::Relaxed` is enough: the number only has to add up, and nothing
else is published through it.

Then there's what a thread of its own costs. A line still in the queue
when the process ends is lost, so Bun waits for the writer, at most 2 s,
before `main` returns, before it `execv`s into an upgrade and in
`diag::exit`, which replaces the two `std::process::exit` calls on the
upgrade-revert path. A panic flushes too, from a hook that runs before
the default one:

```rust
let report = std::panic::take_hook();
std::panic::set_hook(Box::new(move |info| {
    if std::thread::current().name() != Some(WRITER_THREAD) {
        flush(FLUSH_PATIENCE);
    }
    report(info);
}));
```

`take_hook` hands back the current hook, the one that prints `thread
'..' panicked at ..`, and the new one calls it after flushing, so the
panic still reaches stderr directly, after the lines that led to it. The
writer thread itself skips the flush: it would only be waiting for
itself.

None of this happens until Bun asks for it. `diag::start()` makes the
writer, and `bun` calls it just before it builds its runtime. Before
that, and in any process that never calls it, `diag!` is plain
`eprintln!`. That matters more than it looks. `relish` shares library
code with Bun, and its output stays exactly as it was. The tests' output
is still captured by the test harness, which only sees `eprintln!`. And
Bun's helper commands, which run before any runtime, behave as before.
The writer also remembers which process made it. A child forked without
an `exec` gets a copy of the queue but not of the thread, so it writes
directly too.

The change itself was mechanical: all 531 prints in Bun's code, found by
the blocking rule's parser rather than `grep`, so test code stayed as it
was. The rule learnt to flag the four print macros in async code
everywhere but `relish`, and in any synchronous function async code
calls, through the same fixed point as the file calls. The baseline
didn't grow: there was nothing left to flag.

With the writer in, the harness's stalled stream costs the loop nothing:
`diagnostics_to_a_stalled_stream_do_not_hold_a_consumer_turn_past_its_deadline`
ends every turn at its deadline, and with the unread pipe the 100 ms
sleep takes 100 ms. The hollow fleet calls `diag::start()` too, so its
numbers measure the cluster, not the disk its logs go to.

#### The code that wasn't there

0.4.0's train failed two fast soak passes in a row on one slow turn each
(#2726). Same shape as before: a turn bounded by
`timeout_at(turn_deadline)` ran 270 to 560 ms past the deadline, so the
timer fired late, so nothing was driving tokio's timers. The watchdog
caught both. And this time, no worker was in a syscall at all:

```
bun:   tid 280339 tokio-rt-worker D wchan=folio_wait_bit_common syscall=not in a syscall [ran the agent loop]
bun:     folio_wait_bit_common+0x17c/0x3f8
bun:     filemap_fault+0x5fc/0x998
bun:     ...
bun:     el0_ia+0x6c/0x238
bun:   tid 280340 tokio-rt-worker D wchan=folio_wait_bit_common syscall=not in a syscall
```

Read it from the bottom. `el0_ia` is arm64's handler for an *instruction
abort* from user space: the CPU tried to fetch the next instruction and
the page wasn't there. `filemap_fault` is the kernel reading that page
in from the file it maps, and `folio_wait_bit_common` is it waiting for
the disk. Which file? Bun's own executable. Both of Bun's runtime
workers were stuck waiting to read Bun's code back from a disk that was
busy with journal commits.

Why wasn't it there? A program's code is a file mapping like any other.
The kernel reads each page in the first time it runs, and when memory
runs short it can drop that page again, because it can always read it
back from the file. Swap doesn't come into it. The node was a 2 GiB VM
that had just taken over a powered-off node's singletons, with 35 to
68 MB free and no swap, so the kernel couldn't page out anonymous
memory, and took file pages instead: page cache, and Bun's text. The
soak's inventories show Bun's file-backed memory falling from 80 MiB to
45 MiB in four minutes.

Our blocking-call rule can't catch this, and nothing like it could. No
line of Bun's code blocks. Any instruction can fault.

The cure is old. corosync and keepalived lock their memory, because a
heartbeat mustn't wait on a disk to run its own code. Linux gives us
`mlock2(addr, len, MLOCK_ONFAULT)`: the pages in that range stay
resident once they've been touched, and pages never touched are never
read in. Locking the whole binary with plain `mlock` would read all of
it in at once, most of it code Bun never runs, we thought.
`MLOCK_ONFAULT` keeps what Bun actually uses, about 80 MiB, which is the
steady state the soak's snapshots show. (That reasoning didn't survive
the next gate; see "The first touch" below.)

Which ranges? `/proc/self/maps` lists every mapping of the process, one
line each:

```
aaaab0000000-aaaab4c00000 r-xp 00000000 fd:01 1048601   /usr/local/bin/bun
aaaab4c00000-aaaab5600000 r--p 04c00000 fd:01 1048601   /usr/local/bin/bun
aaaab5600000-aaaab5680000 rw-p 05600000 fd:01 1048601   /usr/local/bin/bun
aaaac0000000-aaaac2000000 rw-p 00000000 00:00 0         [heap]
```

`src/bun/resident_code.rs` parses that into `Mapping` values and keeps
the ones whose path is the executable (`/proc/self/exe` names it the same
way, ` (deleted)` mark and all after a self-upgrade) and whose
permissions are `r-xp`, the code, or `r--p`, the read-only data the code
reads constantly: string literals, jump tables, the unwinding tables.
The writable data and the heap stay out; without swap they're resident
anyway. The call itself is the first time this book has called a C
function that takes a raw address:

```rust
// SAFETY: mlock2 reads and writes no user memory. It only marks the
// pages of [start, start + length) to stay resident once faulted in.
// The range is one of this process's own mappings, read from
// /proc/self/maps just now; if it had been unmapped since, the kernel
// returns ENOMEM rather than touching anything.
let result = unsafe { libc::mlock2(start as *const libc::c_void, length, libc::MLOCK_ONFAULT) };
```

`start as *const libc::c_void` turns a `usize` into a raw pointer, Rust's
`const void *`. Making a raw pointer is safe in Rust; it's dereferencing
one that isn't, and the compiler can't know that `mlock2` never does. So
every call through `libc`'s declarations is `unsafe`, and the
`// SAFETY:` comment is where we say why our call keeps the promise the
compiler couldn't check. A C programmer writes the same call and the
same reasoning, minus the place to put it.

Locking needs `CAP_IPC_LOCK`, or a big enough `RLIMIT_MEMLOCK`. Bun runs
as root under both of its systemd units with no capability dropped, so
the limit doesn't apply, and neither unit needed `LimitMEMLOCK=`. A Bun
run without the capability, on a laptop say, gets one line saying its
code can be paged out, and runs on exactly as before. Startup never
fails over it. Only the node agent locks: `bun testapp` and the
appliance's steps have no loop to protect, and a lock doesn't survive
`fork` or `exec`, so neither the process owners Bun starts nor the
binary an upgrade starts inherit it. The new Bun locks its own.

The lock isn't free, and the next soak said how much. The 0.3.6
rehearsal's 2 GB nodes held about 100 MB more that the kernel couldn't
reclaim, which put them above 70% memory and raised Mayo's `memory_high`
warning on nodes with nothing wrong. Two fixes came out of it
([#2757](https://github.com/reliaburger/reliaburger/issues/2757)). The
alert thresholds became settings with less jumpy defaults (Chapter 6).
And the lock got a switch, `[node] lock_code_in_memory`, still on by
default, for a fleet of small machines where 100 MB is 5% of everything
and the operator would rather have the occasional slow turn.

The lock runs in `main`, before the tokio runtime exists, but the node
config is read later, inside the async `run_agent`. Rather than move the
lock after the runtime starts, `main` reads the config file a first time
just for this one flag:

```rust
pub fn wanted_by(config: Option<&std::path::Path>) -> bool {
    config
        .and_then(|path| crate::config::node::NodeConfig::from_file(path).ok())
        .map(|config| config.node.lock_code_in_memory)
        .unwrap_or(true)
}
```

`Option::and_then` runs its closure only on a `Some` and flattens the
`Option` the closure returns; `.ok()` turns a `Result` into an `Option`,
dropping the error. So no config, an unreadable one and a broken one all
fall through to `unwrap_or(true)`, the default. Dropping that error is
safe only because it isn't the last word: `run_agent` parses the same
file moments later and refuses a broken one with the real message.

Testing "off means no lock" without calling `mlock2` takes one more
seam. `decide(wanted, lock)` takes the locking function as a parameter,
`impl FnOnce() -> Result<LockedCode, LockError>`: any closure that can be
called once and returns that. Bun passes `lock_code`; the test passes a
closure that panics, so the test fails if `decide` ever calls it while
the setting is off. `decide` returns a `Residency` enum (turned off,
unsupported, locked, failed), and `Residency::message` turns that into
the one line Bun writes, so the log text is tested on a Mac as well as on
Linux.

The gated test, `resident_code_is_locked_once_it_has_run`, does the real
thing in its own process under `make test-linux`: it locks the test
binary's code, then reads `/proc/self/smaps`, which breaks each mapping
down, and expects the text mapping's `Locked:` line to be above zero.
The parser's tests run everywhere, on a fixture with a heap, a stack, a
shared mapping and libc in it, to check only the two right lines are
picked.

The same snapshot held a red herring, and we followed it for a while. One
more thread was in `D`, in `fsync` of a command collection's
`retired-commands` directory, and it was named `tokio-rt-worker`. That
reads as a runtime worker doing blocking I/O, the #2565 bug all over
again. It wasn't. `prune_retired_commands` does all its file work inside
`spawn_blocking`, and the rule from the last sections agrees. The thread
was from tokio's blocking pool, which tokio names exactly as it names its
workers. The snapshot listed 109 threads named `tokio-rt-worker`. The two
workers were the first two by thread id; the other 107 were the pool.

A diagnostic that can mislead you is worse than none, so Bun now names
its own threads. `src/bun/runtime_threads.rs` builds the runtime with
`thread_name_fn`, a closure tokio calls once per thread it starts:

```rust
let named = Arc::new(AtomicUsize::new(0));
tokio::runtime::Builder::new_multi_thread()
    .worker_threads(workers)
    .thread_name_fn(move || {
        if named.fetch_add(1, Ordering::Relaxed) < workers {
            WORKER_THREAD_NAME.to_string()
        } else {
            BLOCKING_THREAD_NAME.to_string()
        }
    })
```

Tokio starts every worker while the runtime is being built, before any
task exists to reach the blocking pool, so the first `workers` names go
to the workers and everything after is the pool: `tokio-rt-worker` and
`tokio-blocking`. The closure must be callable from any thread and more
than once (`Fn + Send + Sync`), so the counter lives in an `Arc` and
changes through an atomic, not a `mut` variable. `move` hands the closure
its own clones of `named` and `workers`.

That was the first version, and the same day a coverage run caught one
`spawn_blocking` closure on a thread named `tokio-rt-worker` (#2771).
The name counting was right. The assumption under it wasn't. Tokio
doesn't start a worker on a thread of its own: it queues the worker's
start task on the blocking pool, and it names the thread it starts for
that task. But the pool has one queue, and any idle pool thread may take
whatever is at its front. If the second worker's thread is slow to get
going, and a `spawn_blocking` closure starts a third thread in the
meantime, the third thread, named `tokio-blocking`, can reach the queue
first and take the worker's start task. The slow thread then wakes up
with a worker's name and nothing left in the queue but the closure. A
name says which task a thread was started for, not which one it took.

A loop of 2,000 fresh runtimes on the Mac got it wrong in 778 of them,
both ways round. So `build` now waits for the workers before anyone else
can touch the runtime:

```rust
thread_local! {
    static REPORTED_AS_WORKER: Cell<bool> = const { Cell::new(false) };
}

    .on_thread_park(move || {
        if !REPORTED_AS_WORKER.with(|reported| reported.replace(true)) {
            let _ = started.send(());
        }
    })
    // ...
for _ in 0..workers {
    let left = deadline.saturating_duration_since(Instant::now());
    if worker_starts.recv_timeout(left).is_err() {
        // warn and give up: a misnamed thread is cosmetic
        break;
    }
}
```

`on_thread_park` is a hook tokio calls on a runtime worker just before
it goes to sleep, and only on workers: blocking-pool threads never park
that way. A freshly built runtime has no tasks, so each worker parks as
soon as it is running, which makes its first park the sign that it has
taken its start task. Until `build` returns, nobody else holds the
runtime, so nothing can queue a `spawn_blocking` closure, and the only
threads that exist are the ones started for workers. Once every worker
has reported, the worker tasks are gone from the queue, and every thread
started after that is named `tokio-blocking` and can only ever run
blocking work.

`thread_local!` gives each thread its own copy of a value, here a
`Cell<bool>` saying whether this thread has reported yet; a worker parks
thousands of times, and it should say so once. `Cell` is the simplest
way to change a value behind a shared reference when only one thread
can see it, which a thread-local guarantees. The channel is the standard
library's `std::sync::mpsc`, not tokio's: `build` isn't async, so it
blocks on `recv_timeout` like any other function would. If a worker
hasn't reported within ten seconds, `build` says so on stderr and hands
the runtime over anyway. A wrong name is a nuisance; a node that won't
start over one is a bug.

We'd considered renaming the threads after the fact instead. A worker
could set its own OS name from the park hook with `pthread_setname_np`,
which is what the snapshot reads from `/proc/self/task/<tid>/comm`. That
needs `unsafe` FFI, it leaves Rust's own idea of the thread's name
(`std::thread::current().name()`) stale, and a worker busy from its
first moment would wear the wrong name until it next parked. Waiting a
few microseconds at startup is simpler.

Three tests check it. Two run tasks and `spawn_blocking` closures on a
two-worker runtime and check each ran on a thread with the right name.
The third builds 64 runtimes in a row and checks every pair; on the old
code it failed on the first try, and it takes a fraction of a second.
The one way round all of this is `block_in_place`, which hands a
worker's queue to a fresh pool thread; Bun's code doesn't call it.

And the snapshot now says the rest in so many words. Each thread line
carries `majflt=N` from its `stat`, the major faults it has taken, each
one a page it waited for from disk. The block opens with
`/proc/pressure/memory` and `/proc/pressure/io`, the kernel's pressure
stall information: the share of the last 10, 60 and 300 seconds in which
some (or all) tasks were waiting for memory or for I/O. A worker in
`filemap_fault` with a climbing fault count, under memory pressure, is
paged-out code. We'd rather the next one says so than leaves us reading
`el0_ia` out of a stack.

#### The first touch

The 0.3.6 release gate's 8-hour jobs final failed on one slow turn, and the
snapshot had all the new instrumentation in it:

```
pressure io:     some avg10=32.70 avg60=43.56 avg300=46.17; full avg10=0.00 avg60=10.90 avg300=14.37
tid 3961127 tokio-rt-worker S majflt=4 wchan=futex_do_wait
tid 3961128 tokio-rt-worker D majflt=2 wchan=__wait_on_buffer syscall=not in a syscall [ran the agent loop]
    __wait_on_buffer
    ext4_read_bh
    __read_extent_tree_block
    ext4_find_extent
    ...
    do_sync_mmap_readahead
    ... 13 more
```

A worker in a file fault again, with the lock in place and working
(`Mlocked:` 100 MiB on that node, and Bun's file-backed memory never fell).
So it wasn't an evicted page. To find the page's disk block, ext4 had to
read an extent-tree block, which only a file with more than four extents
has. The small libraries fit in their inode; Bun's 127 MB binary, written
fresh by an upgrade an hour before, doesn't. The page was Bun's own code,
and it had never been read in at all.

That is what `MLOCK_ONFAULT` promises, read the other way. A page is
locked once it has run, so a page that hasn't run yet comes from the
disk the first time it does. Bun had been killed and restarted 33
minutes earlier by the soak. Three seconds before the stall, the new
process ran its first catalogue pulse, which drives volumes, ingress,
firewall and secrets: code this process had never touched. The old
process had touched it, but its lock ended with it, and on a node with
70 MB free the kernel had long since reclaimed those pages. The first
touch queued behind a disk that had spent 46% of the last five minutes
stalled on fsyncs. The other worker was parked on tokio's condition
variable, not on the I/O driver, so nobody ran the timer wheel, and a
turn bounded at 500 ms took 1184.

So we dropped the flag. `mlock2(start, length, 0)` faults in every page of
the range before it returns, and keeps them all. The worry that stopped us
the first time was size, and it was wrong: a release Bun's code segment is
116.6 MiB, not hundreds. `.text` is 87.8 of that, and the rest is
read-only data, unwinding tables and relocations. Bun touches about 85
MiB of it in a day's work. On a Lima VM, a release Bun's mappings came
to 122.7 MiB: 116.6 of code segment, 3.7 of read-only data and 2.4 of
library code. The first version held about 85 MiB of Bun's own pages
(the soak's `RssFile`), so the whole lot costs roughly 38 MiB more.

Reading 120 MiB from a disk takes time, under a second on a healthy one
and much longer on the disk that caused all this. `main` used to lock
before building the runtime, which was fine when locking read nothing.
Now it starts a thread for it:

```rust
pub fn keep_code_resident(wanted: bool) {
    let spawned = std::thread::Builder::new()
        .name("bun-code-lock".to_string())
        .spawn(move || lock_and_say(wanted));
    if spawned.is_err() {
        lock_and_say(wanted);
    }
}
```

`std::thread::Builder` is the long form of `std::thread::spawn`; it lets
us name the thread, so a stall snapshot taken during startup says what
the thread is, and it returns a `Result` instead of panicking when the
OS can't make a thread. The closure takes `wanted` by `move`. A `bool`
is `Copy`, so moving it into the closure copies it, and the fallback
call on the next line can still use the original. With a `String` that
second use wouldn't compile: the value would belong to the closure. We
don't wait for the thread (the `JoinHandle` in `spawned` is dropped,
which detaches it), and it doesn't need to finish before Bun starts
work. Until it does, Bun's code faults in as it always did.

Two holes closed in the same change. The shared libraries' code (libc,
libm, libgcc_s, the dynamic loader) was never locked, and Bun's
file-backed memory did dip by a few hundred KiB now and then on every
node, which is those pages being reclaimed. `code_mappings` now also
takes every `r-xp` mapping of any other file, which is a path starting
with `/`. That leaves out `[vdso]`, the kernel's own page of code mapped
into every process, which can't be locked or evicted. The portable tests
check the selection on a fixture with libc, the loader and a vDSO in it.

And the gated test now asks for all of it, not some of it:
`every_page_of_the_code_is_locked_from_the_start` locks the test binary's
code and reads the `smaps` blocks of its text mapping and libc's. The old
test, `Locked:` above zero, passed on the version with the hole. Our
first try at the new one asked for `Locked:` equal to `Rss:` equal to
`Size:`, and failed on Linux with every page locked: libc showed 127 kB
locked out of 1,640. `Locked:` turns out to be proportional, like `Pss:`
(the proportional set size): a page shared by thirteen processes counts
a thirteenth in each. libc is shared by everything, and under nextest so
is the test binary, whose other tests run from the same file at the same
time. So the test asks three things that don't depend on sharing:
`Rss:` equal to `Size:` (every page is resident), `Locked:` equal to
`Pss:` (every resident page is locked) and `lo` among the mapping's
`VmFlags`.

The snapshot left one question open: the faulting frame was cut off by
`... 13 more`. `parse_stack` kept the top twelve frames, which say what
the kernel was waiting for. The bottom ones say how the thread got into
the kernel: `el0_ia` for an instruction fetch, `el0_da` for a data load.
That one frame would have told us "code" without the extent-tree
detective work. So `parse_stack` now keeps the top twelve, a
`... N more` line, and the bottom three:

```rust
if frames.len() <= MAX_STACK_FRAMES + STACK_TAIL_FRAMES {
    return frames.iter().map(|frame| frame.to_string()).collect();
}
let tail_start = frames.len() - STACK_TAIL_FRAMES;
let mut kept: Vec<String> = frames[..MAX_STACK_FRAMES]
    .iter()
    .map(|frame| frame.to_string())
    .collect();
kept.push(format!("... {} more", tail_start - MAX_STACK_FRAMES));
kept.extend(frames[tail_start..].iter().map(|frame| frame.to_string()));
```

`frames[..MAX_STACK_FRAMES]` and `frames[tail_start..]` are slices: views
into the vector, with no copy, and a range that runs past the end
panics. The early return is what makes them safe. Past it, `frames` is
longer than the head and tail together, so both ranges are in bounds.

#### Locked, and still not there

The lock held for one release candidate. Then the 0.4.0 gate's candidate
3 stalled again, in the V02 fast tier on 17 December (#3012): "agent loop
stalled 778 ms in snapshot". Same picture as before, both tokio workers
in `D` on an instruction fetch (`el0_ia` → `filemap_fault` →
`folio_wait_bit_common`). And the same process had logged "keeping its
code resident: 6 mapping(s), 132 MiB, all read in and locked" ten
minutes earlier.

A page that's locked and mapped can't take `filemap_fault`. So our first
guess was that the faulting code wasn't in the six mappings at all:
glibc's NSS modules, say, which `getaddrinfo` loads on first use, long
after the lock read `/proc/self/maps`. A plausible story. It was wrong.

We reproduced it in a throwaway VM shaped like the gate's quickstart
guest (Ubuntu 26.04, kernel 7.0, 2 GiB, no swap), with the candidate's
own `bun`, a process holding 1.1 GiB, a file bigger than what was left
read in a loop and a writer calling `fdatasync`. `perf record -e
major-faults -d` put every fault inside Bun's locked text mapping, at
addresses equal to the instruction pointer. `/proc/<bun>/maps` never
changed. And `smaps` told the rest: the mapping kept `lo` in its
`VmFlags` and its `Locked:` total, while its `Rss:` fell from 129,392 kB
to 73,136 kB in the first minute. The lock's marks were all still there.
The pages weren't.

What took them was compaction. The kernel moves pages around to make
room for large allocations, and `vm.compact_unevictable_allowed`
decides whether it may move locked ones too. The default is 1: it may.
On kernel 7.0, ext4 keeps an executable in the page cache as large
folios (a folio is the kernel's unit of page-cache memory, one or more
contiguous pages; here 64 KiB to 1 MiB). When compaction can't find room
to move a large folio whole, it splits it, and the split unmaps the
pieces from every process with a flag that ignores `mlock`. Unmapped,
they're ordinary page cache again, and reclaim takes them. The next
instruction that lives there waits for the disk. With the setting at 0,
the same load took less than 1 MB instead of 56, and the faults went from
hundreds to a handful. Not quite none, which we'll come back to.

The fix is one line of configuration in two places. The appliance image
ships it in `/usr/lib/sysctl.d/60-reliaburger-memory.conf`:

```
vm.compact_unevictable_allowed = 0
```

and the quickstart's provisioning script writes the same file to
`/etc/sysctl.d/` and loads it, with `sysctl -e` so that a kernel built
without compaction, which has no such key, doesn't fail the
provisioning. A Python test in `image/tests/` checks the two say the
same thing. Servers set up with `relish setup --ssh` are yours, and setup
doesn't change their kernel settings, so the Linux servers guide tells
you to set it. To make sure nobody misses that, Bun checks after it has
locked its code:

```rust
pub fn compaction_warning(setting: Option<&str>) -> Option<String> {
    (setting?.trim() == "1").then(|| {
        "bun: warning: vm.compact_unevictable_allowed = 1 lets memory compaction unmap \
         its locked code under memory pressure, which can stall the agent loop; \
         set vm.compact_unevictable_allowed = 0 in /etc/sysctl.d/"
            .to_string()
    })
}
```

Two bits of Rust worth a look. `setting?` uses the question mark on an
`Option` rather than a `Result`: in a function that returns `Option`,
`None?` returns `None` straight away, so a missing file (a kernel without
compaction) gives no warning with no `match`. And `bool::then` turns a
condition into an `Option`: `true.then(|| x)` is `Some(x)`, `false.then(|| x)`
is `None`, and the closure only runs when it's needed, so the string is
never built for a well-configured node. The caller reads
`/proc/sys/vm/compact_unevictable_allowed` and passes what it got, which
keeps the decision a pure function that a portable test can feed `"1\n"`,
`"0\n"`, `None` and garbage.

The reproduction turned up a second, smaller gap. Bun was linked with
the linker's default 64 KiB segment alignment, so its file offsets and
its addresses agreed only modulo 64 KiB. A 1 MiB folio could then
straddle a 2 MiB boundary of Bun's address space, and the kernel doesn't
mark a folio mapped like that as locked: in one run, half the text pages
weren't. Aligning the segments to 2 MiB lines offsets and addresses up,
so no folio straddles. On its own it doesn't stop the faults (compaction
still splits), but there's no reason to leave it. The build script does
it:

```rust
fn align_bun_to_2_mib() {
    println!("cargo:rustc-link-arg-bin=bun=-Wl,-z,max-page-size=0x200000");
}
```

A build script talks to Cargo by printing `cargo:` lines to stdout. This
one hands an argument to the linker for one binary target, `bun`, and
only when Cargo's target OS is Linux. We could have put the flag in
`RUSTFLAGS` or a `rustflags` setting instead, but Cargo takes those from
one source and ignores the rest: the profiling build's own `RUSTFLAGS`,
or the arm64 `make test-linux`'s target flags, would replace ours. A link
argument from `build.rs` survives both. The
release smoke test now runs `scripts/release/elf_alignment.py` on each
release `bun`, which reads the program headers itself and refuses any
`PT_LOAD` segment aligned below 2 MiB.

Last, the test, which is the part that missed this. Our gated test locks
the test binary and checks its `smaps` straight away, and at startup the
lock always looks right. The loss only shows under pressure, and only
with the kernel setting at 1. `make test-linux` runs on a VM shared by
everyone, whose sysctls nobody may change, and its run isn't the place
to hold most of a machine's memory for a quarter of an hour. So the
check is a qualification script, `scripts/release/qualify-resident-code.sh`,
for a throwaway VM: it starts Bun, applies the same pressure, and every
30 seconds runs `resident_code.py` on Bun's `smaps`. It refuses to run
with the setting at 1, unless you pass `--expect-loss`, which turns the
check around: on a VM left at the default, it passes only if the
pressure did unmap locked code. That's how we know the pressure is heavy
enough for a pass to mean something.

Our first version of the check asked for `Rss:` equal to `Size:`, and
the fixed build failed it, by 180 kB in its first run. Those were 40 pages at the very
end of the text mapping and two pages of RELRO data (the relocated
read-only data the loader write-protects after it's done). The kernel
counts a large folio as locked only when the whole folio is mapped in
the locked range. A folio that runs past the end of the mapping isn't,
and nor is a RELRO folio that copy-on-write has partly replaced, so no
`mlock` can hold them. So the check judges by what hurts instead: Bun's
threads may take no major fault while it presses, and no locked mapping
may be short by more than 512 kB. Here's what it saw, in a 2 GiB VM over
15 minutes (two runs each for the last two rows):

| Bun | Setting | Locked code lost | Major faults |
|---|---|---|---|
| 0.4.0 candidate, 64 KiB-aligned | 1 | 56 MB | 611 |
| 0.4.0 candidate, 64 KiB-aligned | 0 | 0.5 to 1 MB | 1 and 18 |
| This fix, 2 MiB-aligned | 0 | 32 to 180 kB | 0 |

So the setting does most of the work, and the alignment does the rest.

What we didn't do: Bun could re-run `mlock2` over its code every minute,
which would fault the lost pages back in. That repairs the damage after
the stall, not before it, so we've left it unless the setting turns out
not to be enough. The few hundred kB that no lock can hold stays pageable: the
end of `.gcc_except_table`, which only the unwinder reads, when something
panics, and a couple of pages of RELRO.

#### The lock that went to the back of the queue

The 24-hour memory run of the published 0.2.6 (#1417) logged a different
slow turn on the morning of 6 November:

```
08:27:24 bun: agent loop turn took 1805 ms in follow_up (consumer_sync/journal): journal write 225 ms, kernel lock wait 1579 ms, view install 1579 ms, firewall sync 0 ms
```

This is the line #890 built the meter for, and it points at one thing:
the view install spent its whole time waiting for the eBPF handle's lock.
So who held it? Outside the agent loop, three kinds of task take it. Job
tasks do, through `TaskNamespacePolicy`, to bind a task's cgroup to its
namespace, check the binding is still there, record its run identity and
lift it all again on retirement. Path traces do, to read the live maps.
And every one of them holds it for a map read or write or two, a few
system calls, with no `.await` and no file I/O inside. The only holders
that do more, the egress allowlist writes that scan every entry of four
maps, run only for jobs with an `egress` allowlist, and the soak has none.

Nobody held the lock for 1.6 seconds. What took the time was the queue.
Job tasks take the lock thousands of times a second on a busy node, and
tokio's `Mutex` is fair: waiters get it in the order they asked, and on
release the lock passes straight to the next waiter, which keeps it until
the scheduler gets round to polling that task. On a loaded host, the same
one whose discovery journal writes took up to 1.4 s that hour, each of
those hand-offs takes a while. And `install_view` took the lock once per
service:

```rust
for entry in services {
    self.publish_backend_kernel(&ServiceId::new(&entry.namespace, &entry.app_name), &map)
        .await?;
}
```

Each call locked, wrote one entry and unlocked, then went to the back of
the queue for the next service. The soak's view has about a dozen
services, so the install queued about a dozen times. In Go you'd see the
same with a `sync.Mutex` in starvation mode, which also hands off in
order; a C `pthread_mutex` usually lets the releasing thread grab the lock
straight back, which is fast and unfair.

`publish_backends_kernel` (#1622) now takes the lock once for all of a view's
services and writes every entry under that one guard, stopping at the
first write that fails, as the loop did. `publish_backend_kernel`, for one
service, calls it with `std::slice::from_ref(id)`, which views a single
`&T` as a one-element `&[T]` without copying. How do we test the number
of holds on a Mac, with no eBPF? The same way the withdrawal tests do:
without the data path, the agent records the services each hold would
have written in a thread-local, and
`a_view_install_takes_the_kernel_lock_once_for_all_its_services` publishes
a view of 20 services and expects exactly one hold of 20. Before the fix
it saw twenty holds of one.

That doesn't make the queue shorter. A job-heavy node still sends every
task through the same lock a few times, and the reusable executors' policy
check, every 100 ms per running command, adds to it. Splitting the kernel
handle so job tasks stop sharing a lock with the agent loop is a bigger
change, and we'd want a soak's numbers before making it. What the fix does
is make a view install pay for the queue once, not once per service.

The firewall sync already took the lock once. Its problem was what it did
with it. Every sync rebuilt the three maps that namespace isolation reads
(which namespace each cgroup is in, which cross-namespace grants exist,
and who owns each real destination address) and wrote every entry,
changed or not, one `bpf` system call each, before deleting the departed
ones. On a job-heavy node the sync runs on most ticks, because every task
that starts or ends changes the delegated network, and almost every entry
it writes is the one already there. All that time, every job task waiting
for the lock waits for the sync.

So the reconcile now remembers what it wrote. `WrittenValues` holds the
value of each write that succeeded, and `write_changed` skips an entry
whose value matches:

```rust
for (key, value) in desired {
    keys.insert(key);
    if written.values.get(&key) == Some(&value) {
        continue;
    }
    written.forget(&key);
    write(key, value)?;
    if remember(&value) {
        written.values.insert(key, value);
    }
}
```

The order matters. The key goes into `keys`, the set of keys this node may
own, before the write is tried, so a failed system call never makes Bun
forget a key it might have written. The old value is forgotten before the
write too: if the write fails, nobody knows what the kernel holds, and the
next pass must write it again rather than skip it. `write` is an
`impl FnMut(K, V) -> Result<(), E>`, a closure that may change what it
captures, which here is the `&mut aya::Ebpf` handle. That's how the same
function runs against the kernel in production and against a counter in
the tests: `a_reconcile_writes_only_the_entries_that_changed` reconciles
200 grants, then the same 200 again and expects no writes at all, then a
view with one grant changed, one gone and one new, and expects two writes
and one delete.

A cache of what's in the kernel is only as good as its idea of who else
writes there. The agent itself does, outside the reconcile: an egress
binding writes its source's namespace and grants, retiring one deletes
them, and withdrawing a service deletes every grant to it. Each of those
now forgets the keys it touched, so a service that's withdrawn and comes
back with the same grants gets them written again. Job tasks write their
own task addresses into the destination map, and two owners claiming one
address produce a "contested" entry that the connect hook refuses. A task
can write its own value over that, so `remember` is `uncontested` for the
destination map: a contested entry is written on every pass, as before.
And the minute-by-minute kernel sweep clears the whole cache before its
reconcile, so anything we didn't think of comes back within a sweep.

#### A 503 is an answer, not a verdict

Candidate 7's jobs soak failed a pulse on one line: `deploy_from_cluster_registry`
got "blob upload POST returned 503 Service Unavailable". No fault was active.
The two registry cases just before it had pushed fine, nine seconds earlier.
The journals said why. Starting a blob upload in a leased repository claims
the repository through the council leader, and the leader answers a forwarded
proposal only after `ensure_linearizable` confirms it's still the leader. For
about a minute the leader, under the pulse's load, sometimes heard only itself
back from its heartbeat round, so it refused, and Pickle passed the refusal on
as 503. That's the registry failing closed, as designed: nothing was accepted,
and asking again is safe. Why a healthy leader misses its heartbeat round is a
product question, and it's issue #928's. The test's mistake was treating the
answer as a verdict.

`relish test` already knew this for leases: lease creation retries a 503
"retry shortly" for 30 seconds. The registry pushes in `testkit::oci` now do
the same. Each step reports how it failed:

```rust
enum WriteFailure {
    Unavailable(String),
    Refused(String),
}
```

and one helper runs a whole write again while it's `Unavailable` and the
window is open:

```rust
async fn retry_unavailable<F, Fut>(retry: RegistryRetry, mut write: F) -> Result<(), String>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(), WriteFailure>>,
```

The `where` clause says what the generic types must be. `F` is something we
can call more than once (`FnMut`) that returns `Fut`, and `Fut` is a future
that resolves to the attempt's result. An `async fn` call is exactly that kind
of value, so a blob push passes `|| push_blob_once(http, base, repo, data,
digest, lease_id)`, and each call starts a fresh attempt. A blob starts again
from its POST rather than resuming. The registry's TTL reaper retires the
abandoned session, and pushing the same digest twice stores it once.

The step code barely changed. It already built its errors as `String`s with
`?`, so `impl From<String> for WriteFailure` makes every one of those a
`Refused`, and only an explicit 503 becomes `Unavailable`. A 403, a quota
refusal or a broken `Location` header fails the case on the first attempt, as
it should. `a_registry_write_refused_as_unavailable_is_pushed_again` runs a
fake registry that refuses the first two upload starts and the first two
manifest PUTs. It failed with the soak's exact message before the change.

#### A test that raced the clock

One more from the same week, outside the loop. `exec_request_is_sent_again_until_the_owner_listens`
failed once on a coverage run: delivery gave up with "connection refused".
The product retries a refused exec request ten times, 20 ms apart, about
180 ms in all. That's sized to the process owner's 100 ms read timeout, the
time it takes to drop one slow client, and it's right. The test was the
problem. Its fake owner started a thread, slept 50 ms, then bound a socket
and renamed it into place, and on an instrumented, loaded runner that took
longer than 180 ms. We couldn't make it fail on a laptop under 24 copies of
`yes`, which tells you how narrow the window was. It wasn't zero.

The fix takes the clock out. The live listener is bound before delivery
starts, under another name, and delivery takes a hook that runs just before
each retry:

```rust
deliver_exec_request_observed(&socket, "exec\n", |_| {
    retries += 1;
    if retries == 1 {
        std::fs::rename(&listening, &socket).unwrap();
    }
})
```

The closure borrows `retries` mutably, which is why the parameter is
`impl FnMut(u32)` rather than `Fn`. `FnMut` is the trait for closures that
change what they capture. The first attempt is refused, the hook swaps the
live socket in, and the second attempt connects. There's no sleep left to
lose a race with, and the production path calls the same function with
`|_| {}`.

### Two commands, two answers

Issue #241 had one more complaint in it. With three replicas of `hello`
running, `relish inspect hello` listed two, while `relish wtf` said all three
were fine. Both were telling the truth. `inspect` asked only the agent it was
connected to, and that node ran two of the three. The third lived on node 2,
and nothing in the output hinted that anyone else had been asked, because
nobody had.

`inspect` now asks the cluster the same way `wtf` does: every node's
`/v1/status` through the entry node's relay, and the desired replica count
from the leader's `/v1/diagnostics/apps`. What each node said is a small enum:

```rust
pub enum NodeAnswer {
    Answered(Vec<InstanceStatus>),
    Silent { reason: String },
    Down { state: String },
}
```

The three variants are the three things that can be true about a node, and
`match` makes the renderer handle each one. A `Silent` node gets a warning
line, and so does a `Down` one (gossip has already declared it dead, so we
don't spend a timeout asking). Either way, the output says which instances it
can't show instead of quietly showing fewer:

```text
App: hello (namespace default)
  Replicas:  3 desired, 2 running
  Placed:    node-1 2, node-3 1
warning: node node-3 did not answer (timed out after 10s); its instances are not listed

Instance: default__hello-0
  Node:      node-1
  ...
```

Why not call the cluster-wide `/v1/status?cluster=true` that the TUI uses?
It fans out server-side and fails the whole answer when any peer is silent,
which is the right contract for a dashboard that refreshes every second and
the wrong one for the command you run when something is already broken. The
per-node relay keeps each node's failure separate.

The collection and the rendering are separate functions, which is what makes
the tests cheap. `every_replica_is_listed_with_its_node_not_just_the_local_ones`
serves a fake entry node whose own `/v1/status` holds two of three replicas
(exactly what the old command saw) and whose relay answers for node 2 and
refuses node 3. The output has to list all three instances with their nodes
and the `3 desired, 3 running` line. Its siblings check the warning for the
silent node, the dead node that isn't asked at all, and a standalone agent,
which answers for itself as `local`.

`inspect` and `wtf` were careful to ask the leader for desired state. Other
callers weren't. `relish status` asks whichever node it's connected to, and
so does the dashboard, and an audit (#436) caught what a worker said back. A
worker outside the council runs a Raft state machine that nothing replicates
into, so its desired state is empty, and `/v1/diagnostics/apps` answered
`200 []`: no apps, nothing blocked, nothing waiting. That's worse than an
error, because it looks like an answer.

Now only a leader that can still confirm its quorum answers from its own
state. Every other node forwards the read to the leader, found through the
gossip directory (the same one upgrade calls use), and passes the leader's
answer back. With no leader to ask, the node answers `503` and says so. A
forwarded read carries an `x-reliaburger-desired-apps-forwarded` header, and
a node that receives one and isn't the leader refuses it rather than
forwarding it again, so two nodes that each think the other leads can't
bounce the request between them. Council followers forward too, even though
their state is replicated: a follower can lag, and a quota reason or a volume
home that changed a second ago is exactly what someone running `relish
status` wants to see.

### Is everyone running the same build?

The same issue started with a harder question: were the three nodes even
running the same `bun`? Chapter 14 ("Which build is this?") taught every
binary to name its commit. `wtf` now asks each
node's `/v1/version` through the relay (the one new path on its allow list)
and compares the answers.

The interesting part is deciding what "the same build" means. The version
string alone isn't enough; that was the whole problem in #241. The binary's
SHA-256 is too much: one commit built for arm64 and for x86_64 produces two
different hashes, and a mixed-architecture cluster isn't skewed. So the
identity is the version plus the commit, falling back to the hash only when
a build doesn't know its commit:

```rust
fn build_identity(build: &BuildObservation) -> (&str, Option<&str>) {
    (
        build.version.as_str(),
        build.commit.as_deref().or(build.binary_sha256.as_deref()),
    )
}
```

`as_deref` turns an `&Option<String>` into an `Option<&str>`, borrowing the
string inside rather than copying it, and `or` picks the first of the two
that's `Some`. The tuple borrows from `build`; Rust's lifetime elision rules
tie the returned references to the one reference argument, so we didn't have
to write a lifetime by hand.

`wtf` groups the nodes by that identity in a `BTreeMap`. One group is an OK
row that names the build. More than one is a warning, and when one build
clearly has the most nodes, the warning names the odd ones out:

```text
WARNING (1)
  [version-skew] node-3 runs a different bun build from the other 2 nodes (cluster)
    node-1: bun v0.1.1 (3fcb1fd), sha256 aaaa1111bbbb
    node-2: bun v0.1.1 (3fcb1fd), sha256 aaaa1111bbbb
    node-3: bun v0.1.1 (9e1d2c3), sha256 5c0ffee12345
    next: bring every node to one build with `relish upgrade`, then re-run `relish wtf`
```

On a tie there's no majority to be wrong against, so the title just says how
many builds there are and the details list every node. A node whose version
can't be read makes the `builds` source UNKNOWN, as every other source does.
The tests pin each of those cases: a uniform cluster, one odd node, a
different version with no commits at all, one commit on two architectures,
two commit-less builds told apart by their hashes, and an unreadable node.

That last case had a wrinkle, and the 0.1.2 tour recording caught it. With one
node dead, the evidence came back *degraded*: two builds read, one node
silent. The generic unknown sweep saw the degraded source and filed an
UNKNOWN row. Then `check_builds` saw two matching builds and filed an OK row,
"all 2 nodes run bun v0.1.2". The same check, twice, under two verdicts that
contradict each other. So `check_builds` now owns its unknowns. A uniform
build with a silent node becomes one UNKNOWN that carries both halves:

```text
UNKNOWN (1)
  [builds] cluster: the 2 nodes that answered run bun v0.1.2 (3fcb1fd), sha256 aaaa1111bbbb; node node-3: version: timed out after 10s
```

Skew with a silent node stays one warning, with a `not read:` line in its
details. Picking the description uses a *match guard*, an `if` after a
pattern that must also hold for the arm to match:

```rust
let description = match builds.as_slice() {
    [only] => format!("{} runs {}", only.node_id, describe_build(only)),
    [first, ..] if unread.is_none() => {
        format!("all {} nodes run {}", builds.len(), describe_build(first))
    }
    [first, ..] => format!(
        "the {} nodes that answered run {}",
        builds.len(),
        describe_build(first)
    ),
    [] => return,
};
```

When the guard fails, Rust falls through to the next arm, so the second
`[first, ..]` catches exactly the degraded case. Go's `switch` with `case`
expressions does something similar, but here the compiler still checks that
the arms cover every slice length.

## Walk the path you actually care about

Say `web` can't reach `redis`. Checking Bun's own DNS and TCP access might tell
us that the node works. It says very little about `web`. The application has
its own network namespace, cgroup identity, firewall decision and DNS setup.
The useful question is therefore: can *this workload* make the connection?

The command that answers it is `relish path`. It was called `trace` until
shortly before 0.1.0, and the old name was a trap. To an SRE, "trace" already
means distributed tracing: OpenTelemetry spans, a Jaeger waterfall, one request
followed through a dozen services. Anyone reaching for a command called `trace`
would expect that and get a network probe instead. This command doesn't follow
requests. It walks the network path between two apps, hop by hop, and asks each
layer what it sees. So it's `path`. Nothing had shipped yet, so we renamed it
outright, with no alias left behind for the old name.

`relish path web --to redis` starts by asking every reachable node for status.
It chooses a node with a running `web` instance, then sends a strict request to
that node's authenticated `/v1/path` endpoint. Bun doesn't accept a shell
command. It accepts application names, namespaces, a destination and an
optional port.

The distinction matters. Bun's DNS probe always runs the same script:

```sh
output=$(nslookup "$1" 2>&1)
status=$?
printf '%s\n' "$output"
printf '__RB_TRACE_DNS_STATUS__=%s\n' "$status"
```

The requested name becomes `$1`, a positional argument. It never becomes part
of the script. The TCP probe does the same with `nc -z -w 3 "$1" "$2"`.
Quoting the positional parameters lets the shell pass each value as data even
if it contains punctuation. The API also validates internal names as DNS
labels, but that isn't our only command-injection defence.

Both commands execute through the runtime's `exec()` implementation. On runc
and Apple Container that means they run inside the selected workload. The
image must contain a POSIX shell, `nslookup` and `nc`. If it doesn't, `relish path`
says `Unknown`. A missing debugging tool isn't proof that the network failed.


One more lesson came from qualifying the release. The staged-install script ran the homepage tour exactly as written: `relish apply`, `relish status`, `relish path frontend --to redis`. Two fresh clusters in six failed the last step with "0 of 0 backends healthy". Nothing was broken. Every instance said `running`, but Redis hadn't passed its first health check yet, or the new catalogue hadn't reached the frontend's node. A person typing the tour takes longer than a script does, but not always long enough. So `path` now waits up to 30 seconds when the only problem is a destination with no healthy backend in the source's view, and prints that it's waiting. A name that shows no instances anywhere after six seconds is almost certainly a typo, and fails straight away rather than making you wait the full half-minute.
## Don't stop the control plane to debug it

A DNS query can wait. A TCP connect can wait too. Each workload operation has
an eight-second outer timeout, but awaiting those operations in Bun's command
loop would still delay status, shutdown and every command queued behind it.

The agent therefore builds a `PreparedTrace<G>`. It contains owned copies of
the runtime handle, request, source instance and service state needed by the
probe. The command arm moves that value and the response channel into a new
task:

```rust
tokio::spawn(async move {
    let _ = response.send(trace.run().await);
});
```

We saw `move` closures earlier. An `async move` block applies the same rule to
an asynchronous block: it owns every captured value rather than borrowing the
agent's stack frame. Tokio requires spawned futures to be valid independently
of their caller. Ownership makes that requirement visible in the type system.
It also gives us a useful test. The mock runtime holds `exec()` in flight while
the test asks Bun for status. Status still returns before the probe is
released.

Spawning doesn't make capacity free. Bun owns a semaphore with eight probe
permits. `try_acquire_owned()` moves one permit into `PreparedTrace`; dropping
the probe returns it automatically. If all eight are occupied, the ninth
request gets HTTP 429 immediately. We test that refusal while all eight mock
`exec()` calls are held. A bound that merely queues an unlimited number of
waiting tasks isn't a resource bound.

`PreparedTrace` also owns a clone of Bun's cancellation token. Each probe
selects between runtime execution, its timeout and shutdown. Cancelling Bun
drops an in-flight probe immediately, returns the semaphore permit and reports
Unknown if the caller is still listening. A separate held-`exec()` test proves
that path; graceful shutdown doesn't wait for a diagnostic timeout.

## Five steps, three kinds of evidence

An internal path probe reports five layers:

1. A real `nslookup` from the source workload for
   `<destination>.<namespace>.internal`. The answer must contain the VIP from
   live service state.
2. The live userspace service map and its healthy backends. On Linux with
   Onion attached, Bun also reads the actual eBPF `backend_map`.
3. The live firewall decision. Bun resolves the source PID to its cgroup, reads
   `cgroup_namespace_map` and `firewall_map`, then applies the same rule as the
   eBPF connect hook.
4. The active faults on this path (see "A path that knows about faults"
   below).
5. A real TCP connect from the source workload to the service VIP and port,
   repeated with `--count`.

Portable builds don't have attached kernel maps. They can still observe DNS,
userspace service state and TCP, but they can't claim to have inspected eBPF.
`TraceEvidence` makes that difference part of the response:

```rust
pub enum TraceEvidence {
    Observed,
    Inferred,
    Unavailable,
}

pub enum TraceVerdict {
    Pass,
    Fail { reason: String },
    Unknown { reason: String },
    Degraded { reason: String },
}
```

Evidence answers "how do we know?" A verdict answers "what did we learn?" A
healthy userspace service map without an attached backend map is inferred but
can pass that layer. A firewall map we can't read is unavailable and therefore
unknown. A live map with no allow entry is an observed failure. `Degraded`
means the path works, worse than it should: a delay or partial drop sits on it,
or only some connects succeeded. Overall, Fail wins, then Degraded, then
Unknown, then Pass. Degraded outranks Unknown because it's a positive
observation (usually of a fault somebody injected on purpose), which is more
useful to report than a gap in the evidence. Missing evidence still can't
quietly turn green.

Relish preserves that contract in human, JSON and YAML output. Pass exits 0,
Fail exits 1, and Unknown and Degraded exit 3, matching `wtf`'s warnings. The JSON schema is versioned
and rejects unknown top-level fields so automation doesn't silently interpret
a changed response as the old one.

External probing has a narrower safety boundary. The caller supplies `--port`
and must be an Admin. The server must grant `probe_external_destination`, the
protected-cluster gate must allow it where applicable, and
`external_probe_allowlist` must contain the exact `host:port`. No wildcard or
CIDR matching. When live egress enforcement is active, the TCP result is still
observed, but the current kernel map stores resolved addresses rather than the
requested hostname relationship. `relish path` calls that firewall evidence
Unknown.
Honest again. Slightly annoying again. You can probably see the pattern by
now.

## A path that knows about faults

Chapter 8's network faults made the tour's best moment possible: inject a
300 ms delay between the frontend and redis, then *walk* the path and watch
the tool point at it. The first attempt was a let-down. The probe passed, its
latency figure timed the whole `runc exec` rather than the connect, and
nothing in the output hinted that an experiment was running.

Three changes fixed it. First, a new step lists the faults that act on this
source's calls to this destination. Bun already knows them: it filters its own
registry with the same `applies_to_caller` rule the fault installer uses, so
the probe and the kernel can't disagree about scope. Where it can, the step
adds live evidence (the `fault_connect_map` entry the connect hook would find
for this source's cgroup, and the netem delay on the source's interface), and
labels the listing `inferred` when it can't. A partition, an NXDOMAIN or a
100% drop fails the step; a delay or a partial drop degrades it.

Second, the TCP step measures the connect *inside* the container. The probe
script reads the clock either side of each `nc -z`, so exec overhead isn't in
the figure. Reading the clock turned out to be the tricky part. `date +%s%N`
gives nanoseconds with GNU date, but podinfo's Alpine BusyBox prints whole
seconds, which a naive parser reads as "0 ms". So the script also reads
`/proc/uptime` (good to 10 ms), and the parser only trusts a `date` value that
is plausibly nanoseconds since 1970:

```rust
const PLAUSIBLE_EPOCH_NS: u128 = 1_000_000_000_000_000_000;
let nanos = |text: Option<&str>| {
    text.and_then(|text| text.parse::<u128>().ok())
        .filter(|value| *value >= PLAUSIBLE_EPOCH_NS)
};
```

`u128` is a 128-bit unsigned integer, native in Rust, so nanoseconds since
1970 and their differences fit without a second thought. `Option::filter`
keeps the value only if the closure says yes, turning an implausible reading
into `None` without an `if`. When the coarse clock was used, the output says
"10 ms clock" rather than pretending to precision it doesn't have.

Third, `--count N` repeats the connect (up to ten times) and reports "7/10
connects succeeded" with the minimum and median connect time. One connect
through a 30% drop tells you nothing; ten tell you the path is flaky.

On the podinfo demo the whole story reads the way the tour wants it to. Under
`relish fault partition redis --from frontend` the path fails with `fault 1
(partition from frontend) blocks this path`, the live map entry shows the
partition for the frontend's cgroup, and 0/5 connects succeed. Under `delay
redis 300ms --from frontend` it's `DEGRADED`, the netem qdisc is listed, and
5/5 connects succeed at a median of 300 ms. Clear the fault, and it's a clean
pass again. The same step also names the backend the VIP picks, and the DNS
step shrank from nslookup's full output to one line: the name, its answer and
the resolver.

The remaining acceptance work needs a real three-node environment and the
rootful runc and Apple Container profiles. The implementation sandbox used for
this tranche couldn't launch a live Bun process, so the checked evidence is
the pure contract, API/authentication tests and mock-runtime orchestration. We
don't turn that platform limitation into a production claim.


## Release checks: listening isn't ready

Imagine running setup while an unrelated web server occupies port 9117. It
returns a perfectly valid HTTP 404. Our original client treated any completed
HTTP request as success, so setup congratulated you on your new node. There
wasn't one.

The liveness check now requires a successful HTTP status and Bun's JSON
`{"status":"ok"}` response. It bounds the response body as well: a health check
has no reason to download megabytes. This preserves the existing liveness
protocol, but liveness still doesn't prove that the node can do useful work.

The new `relish::readiness::wait_for_node` checks liveness, a parseable node
version and authenticated subsystem readiness. An empty critical-subsystem
list isn't enough, even if the response claims `ready = true`. Every critical
subsystem must report `Ready`. Setup returns an error, including the log path,
when those checks don't succeed.

All requests and retry delays share one `tokio::time::Instant` deadline.
`timeout_at(deadline, future)` polls the future until that absolute instant;
when time runs out, dropping the future cancels that attempt. Creating a fresh
30-second timeout for every request would let a multi-step operation take
several minutes. One deadline means what it says.

The tests run real HTTP listeners on ephemeral loopback ports. They reject
404/500 responses, unrelated HTML, invalid version evidence and a live node
whose subsystems are still starting. A deliberately hung handler proves the
whole operation respects its deadline. This is a node-startup check; cluster
quorum and a successful workload request still need their own acceptance
checks before we call a laptop cluster ready.

### Text doesn't arrive one character at a time

A deployment error containing `café` can arrive with the first byte of `é` at
the end of one network chunk and its second byte in the next. Decoding each
chunk separately replaces those bytes with invalid-character markers. The
connection succeeded; the diagnostic was still wrong.

Relish now retains a `Vec<u8>` (a growable byte vector) until an entire SSE event
has arrived. Only then does it decode the text. Deployment progress, rollback
and followed logs use this ordering. The regression test serves an error over
HTTP with a deliberate pause inside the UTF-8 character, then checks the exact
message returned by both public deployment methods. The old client failed it;
the corrected client preserves the message.

### A broken client configuration is an error, not a different configuration

If a user supplies an unreadable CA file, continuing with public trust roots
changes what the client trusts. If a bearer contains an invalid HTTP header
character, dropping it turns an authenticated request into an anonymous one.
Neither is the operation the user requested.

The client now retains construction failures as a `Result` and returns them
before making a request. Existing constructors keep their return type, but the
HTTP accessor returns `Result<&Client, RelishError>`, so callers use `?` to
propagate configuration errors. The new explicit-CA constructor validates at
construction time for managed cluster setup. Tests reject invalid CA material
and malformed bearer headers; the existing live TLS tests still verify that a
cluster-pinned client refuses unrelated trust roots.

The first hosted release build also caught two issues a local build hadn't:
RustSec reported a newly patched Rustls advisory, and Ubuntu 22.04's compiler
rejected a C label directly before a declaration in the eBPF source. We updated
the locked dependencies and added the empty statement required by the older C
rules. Release builds need their own gate because local source tests can't prove
that every supported build environment produces a usable artefact.

### A failed query isn't an empty cluster

The test context used to skip nodes whose status request failed and return the
remaining rows. A test waiting for zero instances could pass because the node
holding those instances wasn't answering. Collection now returns the failing
node's name instead of an incomplete success.

The whole collection, including discovering peers, runs under the case's
existing absolute deadline. Giving each node a fresh request timeout could make
a supposedly short test wait many times its budget. Polling sleeps also stop at
the remaining deadline. A timed-out wait reports the last query error alongside
the last observed states.

Two HTTP regressions exercise this: one server immediately returns 503, and one
stalls longer than the case's budget. Neither may satisfy an empty-instance
predicate. Cleanup retains its separate deadline, so an exhausted test budget
doesn't prevent the runner from attempting to remove its own workloads.

The test HTTP server's startup methods now return `std::io::Result` too. Tests
can unwrap an ephemeral bind they expect to succeed, while `bun testapp` and the
standalone executable add the requested port to an ordinary error and exit
non-zero. A port already in use no longer produces a panic. The regression
holds a real listening socket and attempts a second bind to the same port.

A test called `deploy_history_records_each_version` used to accept any completed
entry after two deployments. The first deployment alone could satisfy it. We
now wait for the first command to appear in completed history, deploy the changed
command, then require both distinct commands in the collected history. Collection
visits every node because deployment history is currently local to the node
which performed the work. Every query and poll shares the case deadline.

The regression runs the public catalogue case against a controlled HTTP server.
One server deliberately records only the first version; another records both.
The first must fail and the second must pass. This checks the test's verdict,
not just the implementation it claims to test.

Ingress acceptance needs a known answer. The container fixture now creates its
own response file and uses absolute BusyBox commands; it no longer assumes the
image has a `PATH` or `/etc/hostname`. The test polls until both status and body
match, sharing the case deadline with deployment. Stopping an app removes the
desired route, so that case expects 404 after convergence. A configured route
with an unreachable backend still has its separate 502 integration test.

The probe also needs a different HTTP client from the control plane. `BunClient`
adds the cluster bearer to requests. Reusing it against ingress could send that
credential to a workload. `TestContext::workload_http_client` carries no bearer,
disables redirects and ambient proxies, and bounds requests. Its regression
sends a request to a controlled server and checks that no Authorization header
arrives, even when the context's API client has an administrator credential.

The first live run passed its ingress request, then labelled the next two cases
unknown. Their capability snapshot had expired while they waited in the queue.
We already refreshed before chaos cases; ordinary queued cases now also refresh
when required evidence is unknown or stale. A failed refresh remains unknown,
not a pass or a skipped prerequisite. The capability request consumes the same
case deadline as the lease and workload operations. A controlled-server test
covers both ordinary and chaos cases starting with expired evidence.

Each ingress case also gets a hostname derived from its own namespace. Sharing
one hostname across concurrently deployed test apps lets one case accidentally
route to another case's backend. Namespace isolation must extend to the ingress
name, not just the app record.


## Don't let the internet grade your tests

One release candidate failed on a line we'd never touched:
`registry read deadline exceeded`, while staging BusyBox from ECR. Nothing in
Reliaburger was broken. A CDN edge had a slow minute. Two fixes, one for users
and one for us. Chapter 5 covers the product side: stalled reads now retry
inside a bounded total, and digest-pinned images can come from a mirror.

The harness side uses that same mirror feature. Every public image the Linux
suites run is pinned by digest in `testkit::pinned_images`. A small
standard-library Python script fetches them once, with retries, into a
content-addressed cache and serves it as a read-only registry on loopback.
`make test-linux` runs nextest under it, and the tests hand
`[images] mirrors` to every Bun they start. Why a mirror rather than, say,
copying files into Bun's image store? Because the mirror goes through exactly
the code users run: the same client, the same index resolution, the same digest
checks. Pre-seeding the store would test a path nobody takes. And because the
content is addressed by digest, the mirror can't lie: bad bytes fail
verification and Bun falls back to the real registry.

The proof we wanted was blunt. Warm the cache, cut the VM's uplink, run the
image-pulling suites. They pass.

## Pulling the plug

The exporter's checkpoint is written with the full ritual: a private temporary
file, `sync_all`, an atomic rename, then a sync of the directory. The lease
store does the same. Every unit test agrees. None of them proves anything about
a power cut, because a process that dies still leaves the kernel's page cache
behind, and the page cache is exactly what a power cut throws away.

So the storage fixtures in `tests/power_cut.rs` copy the shape of the reboot
fixture from Chapter 1: two phases, driven by
`scripts/release/qualify-storage-power-cut.sh` against a disposable Lima VM.
The prepare phase doesn't do the work itself. It starts workers, and the
workers are the test binary again:

```rust
let child = Command::new(std::env::current_exe().unwrap())
    .args(["--ignored", "--exact", test, "--nocapture", "--test-threads=1"])
    .env(DIRECTORY, directory)
    .env(ROLE, role)
    .process_group(0)
    .spawn()
    .unwrap();
```

A Rust integration test compiles to an ordinary executable, and libtest accepts
the name of one test to run. Re-executing ourselves with a `ROLE` variable gives
us a worker that links the real library, with no extra binary to build or ship.
The test function checks `ROLE` first and, if it's set, loops forever instead of
running a phase. `process_group(0)` (from Chapter 12) detaches the worker from
the shell session that ran prepare, so it keeps writing after prepare returns.

For the exporter there are four workers. A generator flushes real Parquet
through `LogStore` and publishes each file into the exported directory. Three
exporters share one checkpoint and its cross-process lock: one behaves like
`relish logs-export`, two like Bun's disk-pressure tick, which exports and then
prunes. For leases there are three workers, each creating, renewing and
releasing leases in its own store file, all in one directory.

How does verify know what *should* have survived? Every worker keeps a ledger,
and a ledger line is a promise:

```rust
fn record(&mut self, line: &str) {
    self.0.write_all(format!("{line}\n").as_bytes()).unwrap();
    self.0.sync_data().unwrap();
}
```

`sync_data` is `fdatasync`: it flushes the bytes and the file size, and skips
metadata such as timestamps that nobody will read. The worker records an
operation only after the store said it was done, so every complete line names
an operation the store acknowledged. The last line may be torn by the cut, and
verify ignores anything after the final newline. A lease worker also writes a
`begin` line before each operation, which lets verify accept exactly two
outcomes: the state after every acknowledged operation, or that state plus the
single operation that was in flight.

The driver waits for prepare, sleeps a random 0–20 seconds and runs
`limactl stop --force`. Verify first checks that the boot ID changed (a pass
without a new kernel proves nothing), then works through the ledgers.

The lease store passed. The exporter didn't, on its first run, or on the next
three. Every export the workers had acknowledged was at the destination with
the right name and zero bytes, and the pruners had already deleted most of the
sources: 162 of 171 files gone for good in one run. The checkpoint was durable;
the data it vouched for wasn't. The `object_store` crate's local filesystem
backend doesn't `fsync` what it writes unless you ask
(`LocalFileSystem::with_fsync`), and `object_store::parse_url` doesn't ask. A
checkpoint that promises "this is safely elsewhere" is a licence to prune, so
the promise has to be at least as durable as the licence.

The exporter wasn't the only caller. Metrics, volume-snapshot upload and
council backups all opened their destinations with the same `parse_url`, and
each of them acts on a write once it returns. So the fix isn't four lines in
the exporter. It's one function that everybody goes through:

```rust
pub(crate) fn open(url: &url::Url) -> Result<(Box<dyn ObjectStore>, Path), object_store::Error> {
    let (store, prefix) = object_store::parse_url(url)?;
    if url.scheme() == "file" {
        return Ok((Box::new(LocalFileSystem::new().with_fsync(true)), prefix));
    }
    Ok((store, prefix))
}
```

`Box<dyn ObjectStore>` is Rust's spelling of "some type that implements the
`ObjectStore` trait, decided at run time". `dyn` marks a trait object (roughly
a Go interface value), and the `Box` puts it on the heap, because the compiler
can't know how big an unknown type is. That's why we can hand back either the
`parse_url` result or our own `LocalFileSystem`: both fit behind the same
pointer. Cloud schemes passed through untouched, because S3 and GCS don't
acknowledge a write until they've stored it.

"Untouched" turned out to be the next bug (#695). `parse_url` builds an S3
store with `AmazonS3Builder::new()`, and `new()` reads nothing from the
environment; that's what `from_env()` is for. So `AWS_REGION`,
`AWS_ACCESS_KEY_ID` and the rest, which the manual told you to set, did
nothing. S3 fell back to the instance metadata service in `us-east-1`, which
works on exactly one kind of machine in exactly one region, and no test
noticed, because no test could talk to S3. Now `open` builds the cloud stores
itself:

```rust
pub(crate) fn open(url: &url::Url) -> Result<(Box<dyn ObjectStore>, Path), object_store::Error> {
    open_with_env(url, std::env::vars())
}

pub(crate) fn open_with_env<I>(url: &url::Url, env: I) -> Result<(Box<dyn ObjectStore>, Path), object_store::Error>
where
    I: IntoIterator<Item = (String, String)>,
{
    let (scheme, prefix) = ObjectStoreScheme::parse(url)?;
    let store: Box<dyn ObjectStore> = match scheme {
        ObjectStoreScheme::Local => Box::new(LocalFileSystem::new().with_fsync(true)),
        ObjectStoreScheme::AmazonS3 => Box::new(s3_builder(url, env).build()?),
        ObjectStoreScheme::GoogleCloudStorage => Box::new(gcs_builder(url, env).build()?),
        _ => return object_store::parse_url(url),
    };
    Ok((store, prefix))
}
```

Why not just call `from_env()`? Because then the only way to test it is
`std::env::set_var`, and in Rust 2024 that function is `unsafe`. Setting an
environment variable while another thread reads the environment is undefined
behaviour in C's `setenv`, and the test runner runs tests on many threads.
Taking the environment as an argument sidesteps the whole question: the real
call passes `std::env::vars()`, the tests pass a `Vec` of pairs, and the
builders' `get_config_value` shows what they picked up. `s3_builder` keeps
only `AWS_*` variables and `gcs_builder` only `GOOGLE_*` (plus the bare
`SERVICE_ACCOUNT` the crate's own `from_env` honours), so an S3 store never
reads a Google setting that happens to share a lowercase name.

`I: IntoIterator<Item = (String, String)>` is a generic bound: `env` can be
any type that turns into an iterator of string pairs. `std::env::vars()`
returns an iterator, a `Vec<(String, String)>` can become one, and the
compiler generates a copy of `open_with_env` for each. It's the closest thing
Rust has to Python's duck typing, checked at compile time.

The fourth fixture, added in 0.3.2 for #287, cuts the power under volume
snapshots. Bun snapshots every managed volume on a timer, ships each snapshot
to an object store as a tarball, records a receipt in the snapshot's
metadata, and prunes past the retention count. The receipt is another licence
to prune, so it gets the same treatment as the exporter's checkpoint. But a
snapshot needs Btrfs, and Bun only makes Btrfs subvolumes as root. So the
harness runs this one fixture under `sudo`, and prepare makes its own
filesystem: a 1 GiB file, `mkfs.btrfs`, and `mount -o loop` as the volumes
directory. A loop device turns the filesystem's cache flushes into an
`fsync` of its backing file, so a flush Btrfs relies on still reaches the
VM's disk before the cut.

Two workers share the volume. A writer fills it the way an application with
durable writes would: each 4 KiB record goes to a temporary name, is synced,
renamed into place, and the directory is synced too. Only then does the
ledger get a line. A sweeper calls the real `snapshot_tick` in a loop, and
after each sweep it records every snapshot whose metadata shows a receipt.
A ledger line looks like this, and verify takes it apart with a slice
pattern:

```rust
let fields: Vec<&str> = line.split(' ').collect();
let ["exported", snapshot, sha256, archive, manifest] = fields.as_slice() else {
    panic!("unexpected sweeper ledger line {line:?}");
};
```

`fields.as_slice()` borrows the vector as a `&[&str]`, and the pattern
matches only a slice of exactly five elements whose first is the literal
`"exported"`. Each other name binds one element. It's the let-else from
Chapter 1, with a pattern that checks the length and a word at the same time.

After the cut, verify runs `btrfs check --readonly` on the image before it
mounts it. Then it checks that every acknowledged record is in the live
volume, whole. Every acknowledged archive must be at the destination, with
the SHA-256 its receipt names and its manifest beside it. Each archive must
unpack to records that run from 0 with no gap: a Btrfs snapshot is one
instant of the volume, and the writer renames records in order, so a gap
would mean the snapshot wasn't atomic. A snapshot still on disk must keep
its receipt. Last, verify runs one more sweep, as Bun does when it boots. That
sweep must settle any snapshot the cut interrupted (#695's intent files), find
no subvolume without metadata, and leave everything exported and within
retention.

It passed 20 cuts out of 20 on its first run
([record](../qualification/2026-11-23-power-cut-volumes.md)). The record also
says what the cuts didn't reach. A snapshot takes milliseconds, so no random
cut landed inside one; that case stays with the unit tests.

The unit tests never talk to a cloud. `make test-s3` does: it exports logs to
a bucket and round-trips a council backup through it, put, list, prune and
restore. Until 0.2.6 it needed real AWS credentials, and the
qualification Mac had none, so 0.2.5 shipped without it. A test nobody can
run doesn't gate anything.

So now `make test-s3` brings its own bucket. With no `RELIABURGER_TEST_S3_URL`
it downloads a pinned [SeaweedFS](https://github.com/seaweedfs/seaweedfs)
binary, starts `weed mini` on free loopback ports with a random bucket and
random credentials, runs the two tests and deletes the lot afterwards. CI
runs the same script, the same way, on every change to the S3 client, log
export or council backups. We picked SeaweedFS because MinIO's
community edition stopped shipping binaries, and because SeaweedFS checks
every request's signature: a mock that accepts anything would pass a client
that AWS would refuse. The [testing guide](../testing.md#s3-in-ci) has the
rest, including when a real bucket is still worth the trouble.

Nothing in Reliaburger changed to make this work, and that's the point of
`open_with_env`. The script exports `AWS_ENDPOINT=http://127.0.0.1:<port>`
and `AWS_ALLOW_HTTP=true`, and `s3_builder` hands them to `object_store`
like any other `AWS_*` variable. One new unit test pins down what the local
server depends on. An endpoint without `AWS_VIRTUAL_HOSTED_STYLE_REQUEST`
means path-style requests, `http://127.0.0.1:18333/council-backups/...`,
because a loopback address has no `council-backups.127.0.0.1` subdomain to
resolve. The test checks the builder's config values and then the built
store's `Debug` output, which shows the bucket in the path after the
endpoint.

The regression tests are less satisfying than we'd like. Nothing a unit test
can observe changes when an `fsync` is missing, so each caller's test checks
the store's `Debug` output for `fsync: true`, and the power-cut fixtures carry
the real proof.

Council backups got a fixture of their own, because they have the same shape:
upload a new backup, then delete everything but the newest three. Before the
fix, three runs out of three ended the same way. Three backup files survived,
all empty, and retention had deleted every older, intact one. The cluster had
been told, every few milliseconds, that it had a backup. After a power cut it
had nothing to restore from. With the shared helper, the fixture passes. The
[qualification record](../qualification/2026-09-25-v02-power-cut.md) has both
sets of runs.

Then we stopped running them. They need a VM you're willing to switch off, so no
workflow could, and nothing on the release checklist said to. By 0.2.0 the last
record was a fortnight older than the change that rerouted every file lock in the
programme. Nothing had broken, as it turned out: the [rerun](../qualification/2026-10-11-power-cut-reboot.md)
passed 25 power cuts per lane. But a check that only runs when someone remembers
it isn't a gate. Now it's a numbered step of the release runbook.

A numbered step done by hand is still easy to get subtly wrong, though. For
0.2.0 it meant a hand-written VM template, a hand-made checkout of the
candidate and a scratch loop, and any of those could quietly undermine the
result: a writable mount lets a build change what's under test, a checkout at
the wrong commit tests the wrong code, and a VM without swap loses the linker
to the OOM killer before a single power cut. So
`scripts/release/qualify-power-cut-reboot.sh` does the whole step. It makes a
clean detached checkout of the candidate, creates a VM from a checked-in
template, `power-cut-vm.yaml`, with that checkout as its only mount, and
then distrusts its own work: before any lane it asks the guest how much swap
it has, whether it can write to the checkout and what else is mounted. What
Lima was asked for isn't proof of what the guest got. Then it runs the five
lanes in order, stops at the first failure, writes the record and deletes the
VM. Its tests run it against a fake `limactl` that logs every call, and one
of them checks that the development VM's name never appears in that log.

The swap bought about two months. The crate kept growing, and during 0.4.1's
rehearsal the kernel killed GNU ld anyway, while it linked `bun` in a guest
with 6 GiB of memory and 6 GiB of swap. We could have given the VM more
memory, but then it would stop behaving like a small node, and the next
growth spurt would bring the same failure back. A linker that needs less was
the better fix. rustup ships one: `rust-lld`, LLVM's linker, sits inside the
toolchain next to a wrapper directory called `gcc-ld`. Rust on Linux doesn't
call the linker itself. It calls the C compiler driver, `cc`, and lets that
find a linker, so two `-C link-arg` flags do the switch: `-B<dir>` tells `cc`
to look for its tools in the toolchain's `gcc-ld` directory first, and
`-fuse-ld=lld` tells it to pick the one named `ld.lld` there. If you know
`CFLAGS` and `LDFLAGS` from C, these are arguments Rust passes through to the
link step unchanged. The lanes set them through
`CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS`, cargo's environment
variable for "compiler flags for this one target", from a small snippet,
`scripts/release/guest-rust-lld.sh`, which all three lane scripts source
inside the guest. `make test-linux` already linked this way on arm64 Linux,
for a different reason: there GNU ld couldn't reach across a test binary with
more than 128 MiB of code.

The first full run with the new linker then failed one lane in three, and
this time the lane was wrong. The discovery lane deploys an app, copies
Bun's `discovery.json`, cuts the power, and after the boot expects the file
to equal its copy: "reboot erased durable discovery obligations" if not. The
two differed in one field. The backend's `healthy` was `false` in the copy
and `true` on disk. Nothing had been erased. An app with a port starts out
unhealthy, Bun probes the port, and the first probe that connects is
journalled as `healthy: true`. The lane took its copy as soon as the workload
wrote its marker, so the probe's write sometimes landed after the copy and
before the cut ([#3200](https://github.com/reliaburger/reliaburger/issues/3200)).

We could have made the lane wait for the backend to be healthy before it
copied. That would have kept the byte-for-byte comparison, but it would also
have kept the wrong claim. A health check's result isn't a promise the node
has to keep across a reboot. After one, Bun withdraws the service, starts a
new instance and probes it from scratch, and the journal's own rules already
let `healthy` change freely while they refuse a changed address or a
vanished service. So the lane now compares what the name says: the
obligations. `durable_obligations` returns the checkpoint without each
backend's `healthy`, and the comparison runs on that:

```rust
pub fn durable_obligations(checkpoint: &serde_json::Value) -> serde_json::Value {
    let mut obligations = checkpoint.clone();
    let services = obligations["inventory"]["services"].as_array_mut();
    for service in services.into_iter().flatten() {
        let backends = service["entry"]["backends"].as_array_mut();
        for backend in backends.into_iter().flatten() {
            if let Some(fields) = backend.as_object_mut() {
                fields.remove("healthy");
            }
        }
    }
    obligations
}
```

`serde_json::Value` is serde's type for JSON whose shape you don't know at
compile time, like a Python dict or Go's `map[string]any`. Indexing one with
a key that isn't there gives `Null`, not a panic, and `as_array_mut` returns
an `Option`, which is `None` for anything that isn't an array.
`.into_iter().flatten()` on that `Option` walks the array's elements if there
is one and nothing otherwise, so the function needs no `if let` per level.

The lane needs a VM we can switch off, so it only runs at the gate. A
comparison that only runs at the gate can go wrong in the other direction
unnoticed, by ignoring too much. So the function lives in `tests/support/`,
and the portable suite includes the same file and tests it on every push. A
copy that says unhealthy must equal a disk that says healthy, and a missing
service, backend or reference, or a changed address, generation or phase,
must still differ.

Could an ordinary test have caught this? Not honestly. Every file was fine
until the kernel went away, and no amount of killing processes reproduces
that. The snapshot uploader still needs its own fixture: it needs Btrfs
volumes. Its export receipts are written atomically and durably now, and an
upload is only receipted once the destination has confirmed the archive.

One more assumption in that template went unexamined for longer than the
swap did. It installed Rust with `--default-toolchain stable`. That reads
like a version, but it's a moving name: rustup resolves `stable` to whatever
the newest release is on the day the VM is created. Release builds don't work
that way. `build.yml` pins Rust 1.98.0, so every binary we ship comes out of
that compiler. On 24 December 2026 a fresh power-cut VM got rustc 1.100.1,
two releases ahead, and the gate's most expensive step tested code the
release compiler never produced
([#3201](https://github.com/reliaburger/reliaburger/issues/3201)).

Does that matter? Most days, no. The lanes test what Bun leaves on disk, and
a compiler two releases newer almost certainly leaves the same bytes there.
But a gate exists for the days when "almost certainly" is wrong. A newer
compiler can hide a bug the pinned one has, or bring one of its own, and
either way the record would describe a build nobody ships. It also made the
runs impossible to compare: two runs of the same commit a month apart could
use different compilers, and nothing in their logs said so.

The lanes now source a second snippet, `scripts/release/guest-rust-toolchain.sh`,
before the linker one. It exports `RUSTUP_TOOLCHAIN=1.98.0`. The `rustc` and
`cargo` on your `PATH` aren't the compiler and the build tool themselves:
they're rustup's proxies, small programs that pick a toolchain and run its
binary, and that variable tells them which, the way `GOTOOLCHAIN` does for Go
or `PYENV_VERSION` does for pyenv. If the VM doesn't have that toolchain yet,
the snippet installs it. Then it prints `rustc --version` and
`cargo --version` into the lane's log. The order matters: the linker snippet
asks `rustc --print sysroot` where the toolchain lives and takes `rust-lld`
from there, so it has to ask the pinned compiler, not the default one. The VM
template installs the same version, so a fresh VM downloads one compiler, not
two.

That leaves the version written in three places: the workflow, the snippet
and the template. Three copies drift, so a test reads all three and fails
unless the snippet and the template name the compiler the release build job
pins. Bump the baseline in `build.yml` alone and `make test-ci-scripts` tells
you what you forgot.

### What does pulling the plug on a VM actually pull?

Every one of those records says "a VM forced off isn't a real power loss",
and for a long time nobody could say exactly how it differed. When we started
planning a run that cuts power thousands of times
([#2067](https://github.com/reliaburger/reliaburger/issues/2067)), that
stopped being good enough. If the cut is gentler than a real one, a thousand
passes prove less than they seem to.

So before building anything, we measured. `scripts/release/power_cut/calibrate.sh`
creates a throwaway Ubuntu VM, the size of a quickstart node, and runs a
writer in it with three threads. Each thread writes numbered 4 KiB records
into its own file and prints `ACK n` once a record has gone as far as its mode
takes it:

- **fsync**: a buffered write, then `fdatasync`. As far as the guest can
  tell, it's on stable storage.
- **direct**: an `O_DIRECT` write and no flush. The virtual disk has the
  record, but nobody asked it to make the write durable.
- **buffered**: a plain write. It's in the guest's page cache and nowhere
  else.

A few seconds in, the script cuts the power, brings the VM back, and asks how
many acknowledged records each file still holds. Every record carries the
run's id, its number and a CRC, so a stale record from an earlier run, or one
half written, never counts as a survivor. It does that 50 times for each of
three ways to cut: `limactl stop --force`, a `SIGKILL` straight to the
Virtualization.framework process that holds the disk, and `echo b >
/proc/sysrq-trigger` inside the guest, which reboots the kernel on the spot
with no sync.

The answer looked the same for all three. Every `fsync` record and every
`O_DIRECT` record survived every cut, and every buffered record the cut
caught was gone. Our first reading was that the line falls between the
guest's page cache and the virtual disk, not at the flush: whatever the guest
handed to the disk is safe, flushed or not. A review caught the hole in that.
The three threads wrote to the same disk at once, and every `fdatasync` sends
the disk a flush that covers *every* write it has completed, whichever thread
made it. With about 85 of those a second, plus ext4's own journal commits, an
`O_DIRECT` record almost never went into a cut without someone else's flush
behind it. Its surviving proved only what the `fsync` records proved: flushed
writes survive.

What we can say is narrower. All three cuts lose the guest's page cache and
keep what a flush covered. `sysrq b` goes further by construction: the VM's
process lives through it, so nothing the virtual disk completed can be lost,
flushed or not. That's a disk without a volatile write cache, fault model 1:
fair for a good SSD, generous for an SD card, which is exactly what an edge
site runs on. Whether a forced stop or a killed VZ process keeps a completed,
unflushed write, or whether VZ holds it somewhere a kill loses, is still
open. The experiment that settles it is written and waiting for a quiet
host: `calibrate.sh --raw` gives the VM a second disk with no filesystem, so
the only writer on it is ours, reads the disk's flush counter from
`/sys/block/<disk>/stat` before every record, and counts a cut only if some
acknowledged record had no flush after it. Either way, a store that forgot
an `fsync` and wrote with `O_DIRECT` can pass a hypervisor cut, so the cuts
we've run can't vouch for it.

There's a second loose end in the numbers: in 27 of the 150 cuts,
`fdatasync` ran at over a thousand a second, which a flush that really waits
for a disk shouldn't. We haven't found out why, and the record says so
rather than calling it occasional.

`sysrq b` had one surprise: the VM doesn't stop. Virtualization.framework
treats the guest's reset as a reboot, so the VM stays running and the guest is
back in about ten seconds. That makes it the cut to use when timing matters,
since it fires from inside the guest within milliseconds of whatever it's
watching for.

To get the harsher cut, we need to lose what the disk hadn't flushed, and the
kernel can already record that. `dm-log-writes` is a device-mapper target
that passes every write through to the real device and logs it, with every
flush and every named mark, on a second device. The detail that matters is
*when* it logs a plain write: only once a later flush completes. Until then
the write sits on a list in memory, just like a drive's write cache. So a
copy of the log taken at the moment of the cut, replayed from the start onto
the disk as it was when logging began, gives exactly the disk a drive with a
volatile cache must have kept. We expected to need to find the last flush in
the log and replay up to it. We don't: the log has already done it.

The proof runs in the same guest. It puts ext4 on a `dm-log-writes` device,
writes one file and syncs it, writes a second with `O_DIRECT` and no flush,
writes a mark, and copies the log. Replayed, that copy has the first file and not the
second's bytes, though the real device has both, and `e2fsck` calls it clean.
A copy taken after one more `sync` has both. Ubuntu doesn't package
xfstests' `replay-log`, so `logwrites.py` reads the log format straight from
the kernel's `drivers/md/dm-log-writes.c` with nothing but `struct`. There
was one false start: `mkfs.ext4` zeroes its inode tables lazily, in the
background, after the mount, and those writes bring their own flushes. Any
one of them can legitimately make the "unflushed" file durable halfway
through the proof. `-E lazy_itable_init=0,lazy_journal_init=0` does the
zeroing up front instead.

The mark matters more than it looks. The log's first block counts its
entries, and the kernel only rewrites that count at a mark or a FUA write. A
real cut doesn't announce itself, so a copy taken then can hold entries the
count doesn't include, and a reader that trusts the count drops them.
`logwrites.py --walk` reads on past the count while each block still looks
like an entry the kernel would write: flags it knows, a mark name that fits,
and all of its data present. The format has no checksum, so the walk only
works on a log device that started zeroed. It's tested against hand-built
logs; the proof against a live log used the mark.

The [calibration record](../qualification/2026-11-18-power-cut-calibration.md)
has the numbers. What it changes is the wording of every power-cut record we
publish from here on: a hypervisor cut tests "lose the page cache", and the
write-cache cut built on `dm-log-writes` is what earns the stronger claim.

### A check that can't fail isn't a check

The first piece of the endurance run is deliberately small: one node, one
kind of cut, five invariants. `qualify-power-cut-endurance.sh` installs a
published release, starts the soak's two data-bearing workloads, and cuts the
power every few minutes. The writer appends 1, 2, 3, ... to `/data/seq`,
`sync`s, and only then prints `ACK n`. Just before each cut the harness reads
the highest `ACK` from the writer's log. After the cut it waits for the
cluster to settle and checks that the file runs 1..N with nothing missing and
N at least that `ACK`.

Our first smoke run passed five cuts out of five. Then we read the evidence.
At the first cut the host had seen `ACK 428`; the file held 464 lines. Fine?
Look at what the writer does when it starts: it drops a torn last line and
carries on from the last whole one. Suppose the cut had lost lines 401 to
428. The writer would come back, find 400, and append 401, 402, ... at ten a
second. The cluster took 118 s to settle, and long before then the file
would run unbroken past 428. The check would pass. It could
*never* fail for a loss smaller than the settle time's worth of writes, and
the Redis counter had the same blind spot.

The fix is to look at the moment that matters, the restart, rather than at
the state long after it. Each start of the writer now appends the number it
resumed from to `/data/resumes` and syncs it before writing anything else;
each start of the Redis client reads the counter and pushes that value onto
a list before its first `INCR`. I1 passes only if there's a new start since
the last cut and every start since then resumed at or past the `ACK`. Every
one, not the latest: if the writer resumes at 90 after the cut and then
restarts again during the settle, at 400, the second start is past the `ACK`
and the first one still lost writes. The unit tests are the exact scenarios:
a file that's whole to 500 and a resume point of 90 against an `ACK` of 100
must fail, and so must resume points 90 then 400.

Three nodes need a second look at that rule. When only one of them loses
power, the writer may sit on another and never stop. "There's a new start
since the cut" would then fail a cluster that did everything right, so the
check first asks where the app ran. The Redis client has the opposite
trouble: Redis's node goes down, the client lives on, and no start of its own
records what it found when Redis came back. It compares each answer with the
one before, and writes down any that didn't go up.

What can such a cut show at all? A killed VM forgets only what Linux hadn't
written back yet, which is the last few seconds. If the last change to the
cluster was ten minutes earlier, a store that never calls `fsync` passes. So
half of the three-node cuts come within seconds of an acknowledged change, and
every cut notes how long ago its last writes were.

The same review found two more ways for the run to pass without checking
anything. If the log read before a cut failed or held no `ACK`, the harness
took the last `ACK` as 0, which every resume point beats; now it refuses to
make that cut and stops the run. And powering back on with `relish local
start` counted as a failure whenever Bun took more than the command's own
45 s to get ready, which made the harness force the VM off and start it
again: a second power cut, mid-recovery, that the record never mentioned.
Now the harness runs `limactl start` alone, retries only Lima's one known
refusal (the VM never booted then), and leaves a slow Bun to I6. The lesson isn't new, but it's worth
repeating every time you write an invariant: make it fail on purpose at least
once, or you don't know what it checks.

### And a check that fails when nothing's wrong

Then the opposite happened. Nineteen runs and 968 cuts later, a handful of
runs had stopped on a violation, and we went through every one. None had
lost an acknowledged write. Every one was the checker or the environment:

- **A start that hadn't happened yet.** "Settled" means every instance is
  running. The Redis client still has to reach Redis before it can push its
  start onto `soak:starts`, and the harness read the list a few seconds after
  settling. Usually the client was a few `INCR`s ahead; three times it
  wasn't, and the cut was "no new start". Now the harness polls both records
  for up to 60 s before it says so.
- **A start in the wrong window.** In one run, unattended-upgrades upgraded
  libc in the guest during the work period and needrestart restarted Bun. The
  writer started again between two cuts and resumed past the *previous* cut's
  `ACK`, but the checker held it to this cut's, which came later. Now the
  harness counts each record's starts just before the power-off: a start
  before that is held to the previous `ACK`, a start after it to this one.
  And the guest's automatic updates are masked, because cutting power
  mid-dpkg can break the guest in ways that aren't ours to answer for.
- **Somebody else's port.** Lima couldn't forward the API port because a
  cargo test binary on the same host held it: the harness's ports sat in the
  test suites' range. They now live in 31000–32767, above every port a test
  takes and below the first ephemeral port Linux hands out. Why not 50000?
  On a Mac that's inside the ephemeral range, where any outgoing connection
  can grab it.

- **Lima's own bad boot.** About one boot in 1,500, Lima 2.2.1's host agent
  came up with its vsock SSH forwarder spinning on `accept: bad file
  descriptor`. The guest and Bun were fine, but SSH was refused, the port
  forwards never went in, and the agent wrote 9 GB of logs in five minutes.
  The harness now spots that line in the start log within seconds, forces
  the VM off and starts it again. It also records that forced stop as an
  extra power cut, because the guest had booted, and caps both logs. At
  first it kept timing I6 from the first power-on, so the spin, the forced
  stop and the second boot all counted against Bun, and two runs stopped on
  a 314 s "slow recovery". The clock now starts again with the start that
  booted ([#2542](https://github.com/reliaburger/reliaburger/issues/2542)).
- **A writer nobody could read.** Twice Bun never answered after a cut, so
  the harness couldn't read `/data/seq` at all. I6 failed, rightly, but I1
  failed too, as if acknowledged writes had gone. Nothing had been read, so
  nothing was known. I1 now says "undecided" (`"pass": null`), the cut lists
  it apart from its violations, and the summary leaves an undecided cut out
  of the bound: it proved nothing either way.

One more: `--resume` carried a run on past a violation, powering the kept VM
on and overwriting what we'd have diagnosed. It refuses now. And because
the evidence of every old run was still on disk, `--rejudge` runs today's
checker over it offline. Where the old evidence can't settle a cut, such as
the last cut of a run whose late start nobody ever recorded, it says
"undecided" rather than "pass". A checker that cries wolf is less dangerous
than one that can't fail, but only just: after the third false alarm you
stop reading the alarms.

### And then a real one

With the checker trusted, the runs started finding Reliaburger's own bugs.
In run 37, cut 108, Bun came back after the power-on, began re-adopting the
containers that had survived, and exited: `cannot restore workload
ownership: runtime adoption timed out for default__hello-0`. systemd started
it again two seconds later and it recovered, with no data lost, which is why
I1, I2 and I7 passed and only I4 ("Bun started once") caught it. The journal
showed a loaded box: the report worker's snapshots had been timing out for
fifteen seconds before it. Adoption gives each instance 10 s to prove it's
still the launch its record names, and the timeout was written with `??`, so
a slow answer became an error and the error ended startup
([#2541](https://github.com/reliaburger/reliaburger/issues/2541)).

Startup refuses on uncertainty for a reason: an instance Bun can't account
for might still be running, and starting a second copy beside it is worse
than not starting. But a slow adoption is a different kind of uncertainty
from a corrupt record, because Bun can settle it: kill the instance and wait
for the runtime to confirm it has exited. Then the instance is known to be
stopped, and it can be retired like one the runtime refused, to start again
through ordinary reconciliation. So the timeout now gets a `match` of its
own instead of the `??`:

```rust
let adopted = match tokio::time::timeout(
    ADOPTION_TIMEOUT,
    self.supervisor.grill().adopt(&runtime_id, &record),
)
.await
{
    Ok(answer) => answer?,
    Err(_) => {
        self.fence_unanswered_adoption(&runtime_id).await?;
        false
    }
};
```

`tokio::time::timeout` wraps the future's own `Result` in a second one: the
outer `Err` means time ran out, the inner one is the runtime's own error.
`??` unwraps both and returns either error, which treats "slow" and "wrong"
the same. The `match` keeps the runtime's errors as fatal as they were, and
gives the timeout its own answer. If the kill isn't confirmed, startup still
refuses, as it always did.

What about the half-finished adoption? The run left a runc helper process
behind when Bun exited, so it mattered. When a timeout fires, Rust drops the
future it was waiting on, and dropping an async future cancels it at its
last `.await`. That would be a problem if the adoption's runc commands lived
inside that future. They don't: runc's Grill runs every operation on an
instance in a `tokio::spawn`ed task holding that instance's lifecycle lock,
and dropping a task's `JoinHandle` only stops waiting for it. The task runs
on and reaps the commands it started. The fence's kill takes the same lock,
so it queues behind the adoption, which is why the kill gets the adoption's
10 s on top of its usual bound. The test is a mock runtime whose adoption of
one instance takes a minute, under Tokio's paused clock so it doesn't: Bun
must adopt the other instance, kill the slow one after its adoption began,
and remove its record (`an_adoption_past_its_timeout_is_fenced_and_retired_and_bun_starts`).

## A thousand nodes that aren't there

How big a cluster have we actually run? Three VMs. The whitepaper's 10,000-node
target came from benchmarks of single pieces: a gossip simulation, a scheduling
pass over a made-up cluster. Nothing had ever put a real council in front of
hundreds of real agents, and 0.3.0 ("Bare metal in an hour") is where we start
talking about real fleets. So before that, we measured.

Nobody on this project can afford a thousand machines. Kubernetes can't either,
for its own scale tests, which is why it has Kubemark: a real control plane in
front of "hollow" nodes, kubelets with the container runtime cut out. A hollow
kubelet does everything a kubelet does except start containers. We borrowed
the idea ([#1401](https://github.com/reliaburger/reliaburger/issues/1401)).

### What a hollow Bun keeps

A hollow node runs what a worker's `bun --cluster` runs for the council to
see: Mustard gossip, the Raft endpoint every node keeps, the reporting worker,
a real `BunAgent` and its placement reconciler, which pulls placements from the
leader every two seconds. Only the runtime is fake. Remember `Grill` from
Chapter 1, the trait every runtime implements? `HollowGrill` implements it by
doing nothing at all:

```rust
impl Grill for HollowGrill {
    fn runs_containers(&self) -> bool {
        true
    }

    async fn start(&self, instance: &InstanceId) -> Result<(), GrillError> {
        let previous = self
            .instances
            .lock()
            .await
            .insert(instance.clone(), ContainerState::Running);
        self.counters.starts.fetch_add(1, Ordering::Relaxed);
        if previous != Some(ContainerState::Running) {
            self.counters.running.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
    // create, stop, kill and state are as short
}
```

Chapter 1 declared `start` as `fn start(&self, ...) -> impl Future<Output =
Result<(), GrillError>> + Send`, and here we implement it with a plain `async
fn`. That's allowed: an `async fn` *is* a function returning some type that
implements `Future`, so it satisfies the declaration, and the compiler still
checks the `+ Send` bound against the future the body produces. (Holding a
`std::sync::MutexGuard` across that `.await` would fail the check, which is
one reason the map sits behind a tokio mutex.) `runs_containers` returning
`true` is the other half of the trick: the scheduler places image apps on the
node, and no image is ever pulled.

Hundreds of these share one process. The council doesn't: three fully wired
nodes, the same `start_wired_node` the cluster suites use, run in a second
process, which is the test binary started again with `--exact
hollow_council_member` (the re-exec trick from "Pulling the plug"). The
separate process is the point. `ps -o rss=,time=` on its PID gives the
council's memory and CPU on their own, with the fleet's noise in another row.

One thing had to change in the library. The council reconciler seats up to
seven voters from whatever gossip shows it, and hollow nodes have real Raft
endpoints, so four of them would have become voters and the "council" would
have been partly hollow. `ClusterParams` gained `council_size_cap`, which Bun
leaves unset; the harness sets it to three.

### Measuring without blocking

The harness polls a lot: until every node sees every member, until every
replica runs, until the council stops listing a dead node. One helper does all
of it, and its signature is worth a look:

```rust
async fn time_until<F, Fut>(timeout: Duration, every: Duration, mut check: F) -> Option<Duration>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
```

`check` is a closure that returns a future, so a check can await an HTTP call.
Calling it looks like this:

```rust
let view = &*fleet;
report.all_replicas_ms = time_until(wait, Duration::from_millis(100), move || async move {
    view.running().await >= wanted
})
```

Why `move` twice? Each call of the closure builds a new future, and that
future may outlive the call that built it, so it can't borrow from the
closure's own captures. The outer `move` copies `view` (a shared reference,
which is `Copy`, like a pointer in C) and `wanted` into the closure; the inner
`async move` copies them again into each future. Nothing is moved out of
`fleet` itself. Write `|| async { fleet.running().await }` instead and the
compiler refuses with "captured variable cannot escape `FnMut` closure body",
which is the borrow checker noticing exactly that dangling-reference risk.

The resource sampler goes the other way: `ps` blocks, so it runs on a
`std::thread` of its own rather than on the runtime, and hands its readings
back when it's joined. Every second it also reads the host's load average, and
the run stops if it goes over 40. This Mac is shared, and a run on a host busy
with someone else's build measures that build.

### What we found

Twenty nodes is a check (`make test-hollow`), and so, later, was a hundred nodes holding a
thousand apps, against the cluster summary's 1 s budget. For a while nobody ran either. The
ignored-test owner check was satisfied, because the reason names a `make` target that exists,
and the design doc said "Manual", but no document said whose hand and when
([#2489](https://github.com/reliaburger/reliaburger/issues/2489)). "Manual" without a name is
"never". The target now has a row in `testing.md`'s table of manual gates, with the maintainer
as owner and the changes that call for a run, and a test fails when a `make` target that runs
ignored tests is in neither a workflow nor that table. Putting it in CI is the better answer,
but the hundred-node budget has never been timed on a hosted runner, and a 1 s budget measured
on a Mac Studio is a guess about a two-core VM. The measured runs went through
`scripts/release/qualify-hollow-nodes.sh` on an M1 Max with 64 GB, one size at
a time ([record](../qualification/2026-10-28-hollow-nodes.md)):

| | 100 nodes | 500 nodes | 1,000 nodes |
|---|---|---|---|
| Every node sees every member, after the last joins | 16 s | 139 s | not within 6 min |
| One apply → a replica running on every node | 5.9 s | 12 s | 124 s |
| Small apply, median | 32 ms | 34 ms | 2.6 s |
| Raft commit, median | 25 ms | 24 ms | 25 ms |
| Council CPU (one core = 100%) / memory | 5% / 136 MB | 52% / 517 MB | 58% / 1 GB |
| 10% crash: lost replicas running again | 10 s | 30 s | not within 6 min |

The council held up better than its neighbours. At a thousand nodes it used
about 60% of one core and a gigabyte of memory, and a Raft commit took 25 ms at
the median, the same as with nobody attached. Raft isn't the bottleneck. What
grew was everything that meets the fleet one node at a time:

- **Reports.** Every node reports straight to the leader, and the leader's
  reporting listener takes 16 connections at a time and refuses the rest. At
  a thousand nodes the fleet logged 879,084 refused reports in 25 minutes,
  about 600 a second, against the 200 a second a thousand nodes send on a
  five-second interval (a refused worker tries again). The planned reporting tree ([#364](https://github.com/reliaburger/reliaburger/issues/364))
  is meant for exactly this; now we know it's needed well before 10,000.
  The refusals themselves are fixed; the next section shows how.
- **The API.** Twenty small applies took 32 ms each at the median at 100
  nodes and 2.6 s at 1,000, while the Raft commits underneath stayed at 25 ms.
  A thousand placement reconcilers polling the leader every two seconds is
  500 requests a second on the same API.
- **Gossip joins.** Every node saw every member 16 s after the last of 100
  joined, and 139 s after the last of 500. At 1,000, no node had a complete
  view within the six minutes the harness waits.

Not all of that is Reliaburger's fault. A thousand agents on ten cores is
nothing like a thousand machines: the fleet process used seven cores, and a
starved node misses probe deadlines that a real one wouldn't. That's why the
record treats the gossip and failure times as upper bounds for real hardware,
not predictions. But a fixed limit of 16 report connections doesn't come from
a slow laptop, and it would have stayed hidden
behind "10,000 (target)" until somebody built that fleet.

### Sixteen connections

The report refusals turned out to be three limits stacked on top of each
other, and only the first was the one the record named
([#1411](https://github.com/reliaburger/reliaburger/issues/1411)).

A worker opens a fresh TCP connection for every message, and every tick sends
two or three: the state report, the capability report and, when the agent has
evidence, readiness. Five hundred nodes on a five-second interval is about 250
connections a second, and nodes that started together tick together, so they
arrive in bursts. The listener read 16 of them at a time and closed the rest
on the spot. That was the first limit.

A connection it did read put its report on a queue for the aggregator, also 16
deep, with `try_send`: a full queue meant no acknowledgement, which the worker
counts as refused. That was the second.

The third was why the queue was full. After every message the aggregator
published its whole view on a `watch` channel, and building the view clones
every node's latest report. That's O(N) work per message and O(N) messages per
interval, so the leader's reporting work grew with the square of the fleet.
Worse, each report also refreshed the freshness table against gossip's member
list with `members.iter().any(...)` inside a `retain`: another N × N, twice per
message. At 500 nodes that's a quarter of a million string comparisons per
report.

A test reproduces it without the rest of the harness.
`five_hundred_workers_report_to_one_leader_without_a_refusal`, in
`tests/reporting_tcp.rs`, starts one aggregator on a real socket, fed a
500-member gossip list, and 500 real `ReportWorker`s with fake agents, all at
once, so their ticks line up the way they do after a leader change, when
every worker re-points and reports at the same moment. Each worker's
transport is wrapped in a `CountingSender` that counts the sends the leader
didn't admit. Wrapping works because `ReportWorker` is generic over the
`ReportingTransport` trait: the test supplies its own implementation and the
worker can't tell. Before the fix, 4,684 of 6,000 sends in 32 seconds were
refused, and 49 nodes never made it into the leader's view at all.

We had four candidate fixes: a cap sized from the membership, backpressure
instead of refusal, long-lived multiplexed connections, or jittered report
ticks. Multiplexing would also save a TLS handshake per message, but it's a
new protocol, and the reporting tree
([#364](https://github.com/reliaburger/reliaburger/issues/364)) will change
who connects to whom anyway. Jitter spreads the steady state but does nothing
for the burst after a leader change. A bigger cap only moves the cliff. So:
backpressure, and stop doing quadratic work.

**Wait, don't refuse.** The accept loop now takes a slot from a
`tokio::sync::Semaphore` *before* it calls `accept()`:

```rust
let permit = tokio::select! {
    _ = shutdown.cancelled() => break,
    permit = Arc::clone(&capacity).acquire_owned() => match permit {
        Ok(permit) => permit,
        Err(_) => break,
    },
};
```

The permit moves into the connection's task and goes back to the semaphore
when the task ends, because dropping an `OwnedSemaphorePermit` releases it
(chapter 5 has the details). With every slot taken, the loop simply stops
accepting. New connections wait in the kernel's listen backlog, and their
senders wait with them, inside the deadlines they already had: five seconds
to connect, ten for the whole send. The limit went from 16 to 64 because
there's no longer anything to gain from keeping it tiny; it bounds memory
(each slot may hold a frame of up to 1 MiB), not admissions. A stalled peer
still can't make the listener spawn a task, which is what the old cap was
for: the unit test that used to check a refusal now holds every slot with
half-written frames, checks that one more report isn't read, frees a slot,
and checks the waiting report goes through.

There was a hole in that. The November 2026 audit
([#2364](https://github.com/reliaburger/reliaburger/issues/2364)) found it in
the 16-slot listener, and the change above kept it: the slot is taken at
accept, before the TLS handshake, so 64 sockets that never send a byte still
hold every slot, and an honest node's report waits behind them
until it times out. Waiting instead of refusing doesn't help when the thing
you wait for never comes. Chapter 11 splits the budget in two: connections
that haven't delivered a whole frame get slots of their own, and the oldest of
them makes room for a newcomer once it has stalled for a second
([#2380](https://github.com/reliaburger/reliaburger/issues/2380)).

The queue works the same way: `tx.send(...).await` instead of `try_send`, so
a report that finds the queue full waits for room. That wait sits inside the
connection's ten-second accept deadline, and only a report that made it onto
the queue is acknowledged. A queue that never drains still can't produce a
false acknowledgement, and
`a_report_that_never_finds_room_is_not_acknowledged` checks exactly that, on
a paused clock so the ten seconds cost nothing.

**Publish once per burst.** The aggregator's `select!` now starts with
`biased;` (chapter 17 explains it: arms are polled in order rather than at
random). The timers and watches come first so a busy queue can't starve
them, then the report queue, then one last arm:

```rust
_ = std::future::ready(()), if unpublished > 0 => {
    self.publish();
    unpublished = 0;
}
```

`std::future::ready(())` is a future that's finished the moment it's polled,
and the `if` guard switches the arm off when there's nothing to publish.
Because it's polled last, it only wins when the report queue had nothing
ready: the aggregator stores everything that's queued, then publishes once. A
long burst still publishes every 256 reports, so nobody waits for the end of
it. Consumers lose nothing, because a `watch` channel only ever holds the
latest value anyway. The membership check builds a `HashSet` once per call
instead of scanning the list once per entry.

That still left the membership check running once per report, a walk over
the whole member list each time: O(N) per message, O(N²) per interval again,
just with a smaller constant. The audit caught it too
([#2440](https://github.com/reliaburger/reliaburger/issues/2440)). The
freshness table only depends on the member list and the leadership epoch, so
now it's reconciled when one of them changes: at construction, in the
membership watch's arm of the `select!`, and when the epoch moves (a cheap
integer comparison on every report notices that). The test that pins it,
`a_report_does_not_rebuild_the_state_once_per_message`, counts work instead
of timing it. A `#[cfg(test)]` field on the aggregator counts publishes and
reconciliations (the attribute compiles the field, and every line touching
it, only into test builds, so production carries none of it). With 200
members and a queued burst of 200 reports it sees no reconciliation at all
and at most two publishes. Two, not one, because tokio makes a task yield
after about 128 channel operations, its *cooperative budget*, so one burst
reaches the last `select!` arm twice.

After the fix the same test admits all 6,000 sends with every node in the
view, and 1,000 workers admit all 12,000. The full harness agrees: on the Mac
Studio, 500 hollow nodes went from 17,223 refused admissions to none
([record](../qualification/2026-11-24-hollow-nodes-report-admission.md)).

A thousand hollow nodes still logged resets, and they taught us where the
next limit is. The leader's process sat at 8% CPU with its listen backlog
full. The slots weren't waiting on the leader; they were waiting on the
clients. A fleet process too starved to keep its own agent loops on time
connects, then writes its frame late, and the slot waits for it. Real nodes
aren't a thousand tasks sharing ten threads, so that's mostly the harness
measuring itself, and splitting the fleet across machines
([#1413](https://github.com/reliaburger/reliaburger/issues/1413)) is how
we'll find out how much.

### The client that timed itself

The API's slowdown at 1,000 nodes
([#1412](https://github.com/reliaburger/reliaburger/issues/1412)) didn't
survive a closer look either, at least not as the leader's. We added an
outside prober, a `curl` loop in its own process sending an apply to the same
leader once a second, and timed the leader's own API layer from a request's
arrival to its response headers. At the same moment the harness said a small
apply took 759 ms at the median, `curl` said 20 ms and the leader said 2 to
55 ms. The harness's client ran on the fleet's tokio runtime, next to a
thousand hollow agents keeping seven cores busy, and a 50 ms sleep in that
process woke up as much as 1.8 s late. The client was timing its own queue for
a worker thread.

So the client moved out. `hollow_api_client` is another test in the same
binary, marked `#[ignore = "subprocess fixture for run_fleet's API client"]`,
and the harness starts it the way it starts the council: the test binary runs
itself with `--exact hollow_api_client --ignored`. The parent writes the
configs into a temporary directory, the child applies them in name order and
prints one `hollow-apply <microseconds>` line each, and the parent reads them
back. The child has a runtime of its own and nothing else on it, and its
startup happens before the clock starts.

The fleet's starvation didn't stop mattering, though; it just stopped hiding.
A task on the fleet's runtime now sleeps 50 ms over and over and adds up how
late each sleep wakes, per phase, into the report's `fleet_runtime_lag`. A
starved fleet now shows up as a starved fleet.

### One node's share

The profile did find real work on the leader that grew faster than the fleet.
Every placement reconciler polls `GET /v1/placements/{node}` every two
seconds, so a thousand nodes send about 500 polls a second. Each poll cloned
the desired state, then walked every app's placements to find the polling
node's, and for every app called `rollout::app_shares`, which works out the
rollout share of *every* node the app is placed on, so that `plan_release`
could plan them all and the handler could keep one. That's O(N) work for one
poll and O(N²) a second. It also held the borrow of the aggregated reports'
`watch` channel through all of it, and checked report freshness with
`stale_nodes.contains`, a linear scan of a `Vec`, reading the clock once per
check.

None of that work depends on which node is asking. So it's done once per
change, in a `PlacementIndex` (`src/cluster/placement_index.rs`) that the API
state keeps behind a `tokio::sync::Mutex`. It holds two things: each node's
apps and their ordinals, and, for each app whose spec is rolling out, the set
of nodes the rollout holds back. A poll looks its node up in both.

The hard part of any cache is knowing when it's stale, and here the types
did most of it for us. The desired state keeps its big collections in
`Shared<T>`, the copy-on-write wrapper from chapter 2: writing through one
calls `Arc::make_mut`, which copies the value first if anyone else holds a
handle on it. The index keeps a handle on every collection it was built from,
so the state machine can never change one in place under it; any change makes
a new allocation at a new address, and `Shared::ptr_eq` comparing two
pointers is a complete change check:

```rust
fn refresh(&mut self, inputs: &PlacementInputs, now: Instant) {
    let nodes_current = self
        .nodes
        .as_ref()
        .is_some_and(|index| Shared::ptr_eq(&index.built_from, &inputs.scheduling));
    if !nodes_current {
        self.nodes = Some(NodeIndex::build(&inputs.scheduling));
    }
    let Some(reports_rx) = self.reports_rx.as_mut() else {
        return;
    };
    // A closed channel keeps its last value, so it never changes again.
    let reports_changed = reports_rx.has_changed().unwrap_or(false);
    let holds_current = !reports_changed
        && self
            .holds
            .as_ref()
            .is_some_and(|holds| holds.is_current(inputs, now));
    if !holds_current {
        self.holds = Some(Holds::build(inputs, reports_rx, now));
    }
}
```

The reports side uses the index's own `watch::Receiver`. Each receiver
remembers the last version it marked as seen, `has_changed()` asks whether
the sender has published since, and `borrow_and_update()` reads the value
and marks it seen in one go. Holding the handle (and keeping the old
pointer alive) costs something: the next write to `scheduling` copies the map
instead of changing it in place. That's one copy per scheduling change,
against 500 walks a second.

Time was the change we nearly missed. A report counts as fresh until its
receive deadline, and nothing publishes when a deadline passes, so a snapshot
can say "fresh" at one poll and "stale" at the next without changing. The old
code read the clock on every check and saw it; a cache that waited for a
publish wouldn't. So the holds remember the earliest deadline among the
reports they read as fresh, and `is_current` returns false once `now` reaches
it. `Option::is_none_or` keeps that a single line:
`self.valid_until.is_none_or(|until| now < until)` is true for `None` (no
deadline to wait for) and otherwise asks the closure.

Building the holds copies each rolling app's node shares out of the reports
inside one short borrow, and plans from the copies once it's dropped. A
`watch::Ref` holds the channel's read lock, and the project's rule (#1273) is
to never sit on one while doing anything else. In steady state no app is
rolling (a scale change keeps the released spec, so `rollout_gate` returns
`None` before anything reads a report), and the leader's placement work comes
down to a hash lookup and a clone of the node's own specs. The handler
stopped cloning the desired state too: it copies what it serves out through
`read_desired`, the closure-taking read from chapter 2, in one snapshot.

The answer had to stay exactly what it was, so the test keeps the old
per-poll function in the test module as an oracle. A proptest generates
histories of up to five steps, each a random desired state (some specs
missing, released and failed rollouts), a random report snapshot (stale
nodes, unhealthy instances, nodes converged on other versions) and a clock
that only moves forward, sometimes keeping the last step's state or reports
so the cache has something to get wrong. One long-lived index answers every
node at every step, and each answer must match the oracle's. To check the
test could tell, we broke the deadline check on purpose, and proptest found a
failing history on its first run.

The other fix was small. `stale_nodes` became a `HashSet<NodeId>`, so
freshness is a hash lookup, and `report_is_fresh_at(node, now)` takes the
caller's clock reading. Two other places that built a temporary `HashSet`
from the old `Vec` on every pass now use the field as it is.

The same run on the same Mac Studio, a few hours apart, before and after:

| | 500, before | 500, after | 1,000, before | 1,000, after |
|---|---|---|---|---|
| Small applies, p50 / p99 | 23 / 45 ms | 19 / 28 ms | 1,465 / 2,145 ms | 30 / 143 ms |
| Council CPU, steady (one core = 100%) | 24% | 20% | 77% | 57% |
| Fleet's 50 ms sleeps, latest wake-up during the applies | not measured | 0.6 s | not measured | 1.7 s |

The applies fell by fifty times at 1,000 nodes, and most of that is the
client leaving the fleet's process: in the same phase the fleet's sleeps woke
up to 1.7 s late, 52 s late in all over 244 sleeps. The council's 20 points of
CPU are the index. The fleet is still a thousand agents on eighteen cores,
which is #1413's problem, and the report listener's connection resets at
1,000 nodes are still there too.

## Files nobody could read

By 0.1.2, `src/bun/api.rs` had grown to 18,351 lines. About 10,500 of them were
the server and the rest were tests. Every route lived in it: apply, logs,
faults, upgrades, tokens, the dashboard. It compiled, it was tested, and nobody
could hold it in their head. Reviewing a change to the log routes meant
scrolling past the upgrade orchestration to find them.

We didn't have to invent a structure. The router already had one: it lists its
routes in groups, and each group's handlers sat together in the file. So each
group became a file, and `api.rs` kept what every group shares, which is the
`ApiState`, the router and a dozen helpers (asking the agent, fanning a read
out to the peers, resolving a node's URL). It's 1,100 lines now. The other
twenty files are things like `api/logs.rs`, `api/faults.rs` and
`api/upgrade.rs`, the biggest at 1,500 lines.

### How Rust finds a module

In Go, a package is a directory and its files share one namespace, so a split
like this is a matter of cutting and pasting. In Python, every file is its own
module and you import across them explicitly. Rust sits in between. A module is
declared by its parent, and the declaration tells the compiler where to look:

```rust
// in src/bun/api.rs
mod logs; // loads src/bun/api/logs.rs
```

A file `api.rs` with a directory `api/` next to it is the 2018-edition layout.
The older one, `api/mod.rs`, still works, but having a dozen files called
`mod.rs` open in an editor gets old fast.

The catch is privacy. An item without `pub` is private to the module that
defines it, and visible to that module's *descendants*. A handler like `async
fn logs_handler` in `api.rs` was visible to all of `api` and its test modules.
Move it down into `api::logs` and it's private to `logs`, so the router can't
see it any more. The fix is `pub(super)`, which means "visible in my parent",
and visibility in a module always includes its descendants. That's exactly the
reach the handler had before, no more. `pub(crate)` would have compiled too,
but it would have quietly opened the whole crate to two hundred functions that
nobody outside `api` calls.

Each new file starts with `use super::*;`. A glob import brings in everything
the parent can name, including the parent's own private `use` lines (a child is
a descendant, so it can see them). That's why the moved handlers compile
without a single change to their bodies: `Json`, `StatusCode`, `ApiState` and
the shared helpers all arrive through the glob. The parent imports back what
the router needs:

```rust
mod logs;
use logs::{logs_handler, ws_logs_handler, /* ... */};
pub use faults::ClusterFaultList;
```

That last line is a re-export. `ClusterFaultList` is a public type that
`relish` names as `crate::bun::api::ClusterFaultList`. `pub use` keeps that
path working, so no caller outside `api` changed. The tests didn't move between
modules either: `mod tests;` now loads `api/tests.rs` instead of an inline
block, so every test keeps its name, and the flake register and CI filters
still find them.

### Keeping it mechanical

A refactor this size is only safe if nobody edits the code while moving it. We
moved whole items by name with a small script, gave the private ones
`pub(super)`, and let the compiler say what was missing. Each route group is
one commit, so a reviewer can check that a commit adds to one file exactly what
it deletes from the other.

One trap is worth knowing about. Moving an inline `mod tests { ... }` into its
own file strips one level of indentation from every line, and the obvious way
to do that is to remove four spaces from each one. But a multi-line raw string
like a test's TOML config is data, not code. Re-indent it and you've changed
the string. TOML doesn't care, but an expected output compared byte for byte
would. So we left the lines alone and let `rustfmt` re-indent the file, because
it never touches the inside of a literal.

The other trap was a test that reads source code. The route matrix (Chapters 4
and 10) checks that every handler asks for its scope and its permission action,
and it did that by finding each handler's body in `include_str!("api.rs")`.
After the split the handlers weren't there, and four tests panicked, the first
with "route /ui/app/{app}/{namespace} dispatches to app_detail_handler, which
we cannot find". That's the right failure. A scan that quietly checked nothing
would have passed. The tests now search the route modules too, from a list.
Add a route module without listing it and the same panic tells you so.

### One type, many files

`src/bun/agent.rs` was the bigger one: 26,126 lines, nearly half of them tests.
The shape was different, too. The API is a pile of free functions, so moving
them is moving files' worth of `fn`s. The agent is one struct, `BunAgent`, and
almost everything is a method on it.

That's less of a problem than it sounds. In Rust, a type's methods don't have to
live in one `impl` block, or in one file. Any module in the same crate can open
another `impl BunAgent<G>` and add methods to it, and they're all methods of the
same type: `self.drive_pending_restarts()` doesn't care which file defines it.
(Go programmers will recognise this; a method can live in any file of the
package. C++ programmers will recognise it as defining member functions outside
the class, minus the header.) The agent had already started down this road during
the loop work earlier in the chapter, where `restarts.rs`, `follow_ups.rs` and
twenty others each took one concern. The split finished the job:

```text
agent.rs          the loop: BunAgent, its constructors, run_loop, the tick
agent/commands.rs        AgentCommand and handle_command
agent/deploy_ops.rs      what a deploy worker asks the loop, and the answers
agent/deploy_worker.rs   the worker that drives a deploy off the loop
agent/launch.rs          admission, image trust, fresh and rolling launches
agent/networking.rs      network references and egress enforcement
agent/routing.rs         eBPF maps, the service catalogue, the routing table
agent/faults.rs          chaos faults on this node
agent/trace.rs           `relish trace`
agent/records.rs         durable instance records and adoption
agent/health_checks.rs   probes and the exits the tick notices
agent/retirement.rs      killing, cleaning up, shutting down
agent/status.rs          the status types the API serves
...and identity, volumes, plus additions to restarts, app_stop, state_sweep
```

`agent.rs` is 1,450 lines now, and the largest file under it is the deploy
worker at about 1,770.

The moved methods get `pub(super)` for the same reason the handlers did. Even
the struct's fields stay private: a child module can read and write its
ancestor's private fields, so `retirement.rs` reaches `self.supervisor` exactly
as it did when it was a few thousand lines further down the same file.

Two more traps showed up. The first was `#[cfg]`. Some helpers only exist on
Linux with the `ebpf` feature, so the parent's import of one has to carry the
same attribute, or the macOS build fails to find something that was configured
out:

```rust
#[cfg(all(feature = "ebpf", target_os = "linux"))]
use trace::backend_addresses;
```

The second was ours: the move script found the end of a method by looking for a
closing brace at method indentation, and `fn reresolve_egress(&mut self) {}`
doesn't have one. It ran on into the next method. `rustfmt` caught it with
an unbalanced brace, which is the best kind of bug, the loud kind.

And then the loop rule from earlier in the chapter. Its walker parses
`agent.rs` and every file directly under `src/bun/agent/`, finds every
`impl BunAgent` block wherever it lives, and follows awaited calls by method
name, so the split didn't break it. "Didn't break it" isn't evidence, though,
so we checked: we had the walker list every method it entered and every leaf
await it judged, before and after the split. The two lists were identical, 162
method bodies and the same leaf awaits. We also closed the gap that would have
fooled it. A child module declared as `agent/x/mod.rs` is perfectly good Rust,
but the walker doesn't look in subdirectories, so its awaits would drop out of
the check without a word. The walker now fails if `agent.rs` declares a module
that isn't one of the files it read.

## Feeding the decoders garbage

A gossip datagram arrives on an unauthenticated UDP port. We can't check its
HMAC until we've decoded it, because the HMAC is inside it. So for one
function call, `decode_datagram` holds bytes from anyone on the network and
nothing else stands between them and our memory. Every unit test we'd
written for it fed it bytes we'd made ourselves, with an encoder we'd also
written. How much does that tell us about bytes an attacker made?

Not much. Hand-written tests check the inputs we thought of. A *fuzzer*
checks the ones we didn't. It calls a function with generated inputs, millions
of them, watches which branches each one reaches, and keeps mutating the
inputs that reached somewhere new. libFuzzer, the one LLVM ships, is very good
at this: a comparison against a magic number or a version byte is something
it learns to pass in seconds, because the compiler instruments the comparison
and tells it what the other side was. If any input makes the function panic,
overflow or read out of bounds, it stops and writes the input to a file.

Kubernetes has run in Google's OSS-Fuzz for years. We had nothing
([#1398](https://github.com/reliaburger/reliaburger/issues/1398)). Nine
decoders read bytes that cross a trust boundary: gossip datagrams, Raft
frames, DNS queries from workloads, backup files, OCI manifests from clients
and from upstream registries, join CSRs, and app and node TOML. Each one now
has a target.

### cargo-fuzz

In Rust the tool is [cargo-fuzz](https://rust-fuzz.github.io/book/cargo-fuzz.html),
a cargo subcommand that wraps libFuzzer. A target is a small binary:

```rust
#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = reliaburger::fuzz::gossip_datagram(data);
});
```

`#![no_main]` (an *inner* attribute, with `!`, so it applies to the whole
file rather than the next item) tells the compiler not to expect a `main`
function: libFuzzer brings its own `main`, which loops, generating inputs.
`fuzz_target!` is a macro from the `libfuzzer-sys` crate that wraps the
closure in the C function libFuzzer calls once per input. The closure takes
`&[u8]`, a borrowed slice of bytes: a pointer and a length, like C's
`const uint8_t *data, size_t size`, except the length travels with the
pointer and every index is bounds-checked.

cargo-fuzz needs nightly Rust, the toolchain that gets new compiler features
before they're stable, because it builds with sanitizer flags (`-Zsanitizer=address`
and coverage instrumentation) that stable doesn't accept. That's a problem for
a project whose CI runs on stable. We dealt with it in three ways.

First, the `fuzz/` crate is its own workspace. Its `Cargo.toml` has an empty
`[workspace]` table, so cargo treats it as a separate project, and `cargo test`,
`cargo clippy` and `make ci` in the root never try to build it.

Second, the target binaries contain no logic. Each body is an ordinary
function in [`src/fuzz/mod.rs`](../../src/fuzz/mod.rs), compiled only for
tests or when the `fuzzing` feature is on:

```rust
#[cfg(any(test, feature = "fuzzing"))]
pub mod fuzz;
```

`cfg(any(...))` is conditional compilation, true if any condition is: the
crate's own tests, or a build that asked for the feature. Only the `fuzz/`
crate turns `fuzzing` on, so no binary we ship carries this code. That's
also why a few decoders became `pub(crate)` (visible anywhere in our crate,
invisible outside it): the fuzz module is a sibling of `onion::dns`, not a
child, and Rust's privacy is per module.

Third, since the bodies are plain functions, stable unit tests run them over
every file in the checked-in corpus, and over a crude mutation loop built with
proptest. `make ci` exercises every assertion a nightly fuzzer would, on
every input we've ever kept. It doesn't search, but it runs on every change.

### More than "didn't crash"

A fuzzer that only waits for a panic finds memory bugs and `unwrap`s. The
bigger prize is a decoder that accepts something it shouldn't, or a decoder
and encoder that disagree. So where there's an encoder, each body does a round
trip:

```rust
pub fn gossip_datagram(data: &[u8]) -> Outcome {
    let Ok(message) = decode_datagram(data) else {
        return Outcome::Refused;
    };
    let encoded = encode_datagram(&message).expect("a decoded datagram re-encodes");
    let again = decode_datagram(&encoded).expect("a re-encoded datagram decodes");
    let reencoded = encode_datagram(&again).expect("a decoded datagram re-encodes");
    assert_eq!(encoded, reencoded, "a datagram changed on its round trip");
    Outcome::Accepted
}
```

(The real one also checks that re-encoding never makes a datagram longer.)
`let Ok(message) = ... else { ... };` is a *let-else*: bind the pattern, or
run the `else` block, which must leave the function. It's the early return
you'd write in Go as `if err != nil { return }`, without a nested scope for
the happy path. And yes, there's `expect` and `assert_eq!` in library code,
which the rest of the book tells you not to write. Here a panic is the
point: it's how libFuzzer knows the input found a bug.

We compare the first and second encodings rather than the original bytes,
because a decoder may legitimately accept more than one spelling of the same
message. The Raft and manifest targets compare `serde_json::Value`s instead
of bytes, since two JSON objects with their keys in a different order mean
the same thing. Other targets check something specific to their decoder. The
CSR target checks that a signed certificate names the node the CA chose and
no other, whatever the CSR asked for. The push target checks that Pickle will
serve a manifest back as the media type the client declared.

### Seeds, and where the runs happen

A fuzzer starts faster from real inputs than from nothing. The seed corpus in
`fuzz/corpus/` comes from the unit-test fixtures: a ping, an ack and a sync
datagram, a vote and an append-entries frame, the DNS queries the resolver
tests build, every app config in `examples/`. A unit test checks each seed is
*accepted*, not just survived, so the round trips always run on real data.
When the protocol version moves, the checked-in gossip and Raft seeds stop
decoding, and `make fuzz-corpus-seed` writes fresh ones.

That test checked the seeds the code builds, though, not the files on disk,
and another test only checked that each file was there. So when the protocol
moved from 56 to 59, every gossip seed in `fuzz/corpus/` still had a 56 in its
first byte, the Raft seeds were just as stale, and nothing failed. The gossip
fuzzer started from five datagrams the decoder threw out at the version check
and reached 66 edges; fresh seeds reach about 1,300 in seventeen seconds.
A weekend fuzzing campaign noticed in its first ten minutes. Now a third
test runs each checked-in seed file through its target and wants it
accepted, so a bump that leaves stale seeds fails `make ci`.

`make fuzz-smoke` runs every target for ten seconds. The `fuzz.yml` workflow
runs each one for five minutes every night, and for thirty seconds on a pull
request that touches a decoder. A crash fails the job and uploads the input.
We treat it like a flake: an issue the same day, then a unit test that fails
on that input, then the fix.

What did the first runs find? One bug, in the first ten seconds of the first
`make fuzz-smoke`. The push target pushed a Docker schema 2 manifest with an
extra field whose string held two `0xff` bytes, which isn't UTF-8 and so isn't
JSON. Pickle accepted it. Serving it back is where it went wrong: to choose the
`Content-Type`, Pickle parses the stored bytes as a generic JSON value, that
parse failed, and the fallback labelled the manifest as OCI. docker refuses a
Docker manifest labelled as OCI, so the image would have pushed fine and then
refused to pull.

Why did the push accept it? serde skips a field it doesn't know without
checking what's inside, so the typed parse never looked at the bad bytes. A
lone UTF-16 surrogate escape (`"\udc00"`) does the same. Two parsers read the
same bytes and disagreed, which is exactly what a round-trip assertion is for.
The fix parses the whole document before the typed parse, so a push and a
pull read the same JSON. Two unit tests (one per spelling) failed first, and
the input that found it now lives in the corpus. After the fix, three minutes
per target (about two million inputs across the nine) found nothing else.

### Watching less, running more

The first long campaign, a weekend on the Mac Studio in November (156
worker-hours, 472 million inputs over twelve targets), found nothing new. It
did find out where the time went. libFuzzer learns from *coverage counters*:
the compiler gives every branch a byte, the branch bumps it, and after each
input libFuzzer scans the whole table for bytes that changed. cargo-fuzz puts
its instrumentation flags in `RUSTFLAGS`, and those reach every crate in the
build. Ours pulls in tokio, axum, rustls, datafusion and six hundred more, so
each target carried about 15.3 million counters, nearly all of them for code
no decoder ever reaches. Most of each execution was spent reading zeros.

The fix is to instrument only what the decoders run through: reliaburger
itself, and the parsers it hands bytes to (serde_json, postcard, toml,
hickory-proto, x509-parser and a few more)
([#1953](https://github.com/reliaburger/reliaburger/issues/1953)). The obvious
tool didn't work. Nightly Cargo can set `rustflags` per package in a profile,
and LLVM keeps the last `-sanitizer-coverage-level` it's given, so setting it to
0 for every dependency looked like a one-line change. Cargo puts a profile's
flags *before* `RUSTFLAGS`, though, so cargo-fuzz's level 4 came last and won.
The build ran, and the counter count didn't move.

What did work is a `RUSTC_WRAPPER`, Cargo's hook for running every `rustc`
call through another program first (it's how sccache works).
[`fuzz/rustc-coverage.sh`](../../fuzz/rustc-coverage.sh) reads the crate name
from the arguments and, for anything not on its list, drops
`-Cpasses=sancov-module`, the flag that turns on the coverage pass.
AddressSanitizer is a separate flag and stays on everywhere, so a buffer
overflow in a dependency still stops the run. Generic code helps here: a
serde derive or serde_json's reader is compiled into the crate that uses it,
so most of what a decoder runs is reliaburger's own code even when it
started life in a dependency.

One trap remained. Cargo doesn't fingerprint the wrapper, so the first
narrowed build reused every dependency it had built before, fully
instrumented, and again nothing changed. The Makefile now adds a `--cfg`
named after the wrapper's checksum to `RUSTFLAGS`, which Cargo does
fingerprint. Nothing reads it; its only job is to make a changed list rebuild.

Each target now carries 4.3 million counters instead of 15.3 million, and
reliaburger's own share didn't shrink: its compiled objects hold the same
counters either way, and only crates such as tokio drop to none. On the same
machine, a minute from the seed corpus ran about 3.6 times as many inputs:

| Target | Inputs a second, before | After | Speed-up |
|---|---|---|---|
| `app_config` | 259 | 915 | 3.5× |
| `dns_query` | 277 | 987 | 3.6× |
| `oci_manifest_push` | 287 | 1,030 | 3.6× |

Faster only matters if it finds more, so we replayed each minute's corpus
through the *old*, fully instrumented build, which counts the same way for
both. The narrowed runs' corpora reached more: 1,704 coverage points against
1,253 for `dns_query`, 1,410 against 1,165 for `oci_manifest_push`, and 24,171
against 23,631 for `app_config`. The nightly job gets the same three and a
half times the inputs in the same five minutes a target, and the job summary
now shows each target's counter count, so a build that's quietly instrumenting
everything again shows up as a number in the millions.

Measuring it turned up a second leak, a bigger one. The nightly job had been
timing out: it spent 25 minutes on each five-minute target. A release build
packs the source tree into `relish` for `relish source`, and its build script
tells Cargo to rebuild whenever anything in that tree changes, `fuzz/`
included. Every fuzz run writes its log and its new corpus files under
`fuzz/target/`, so each target rebuilt the whole crate, twice: once because
`cargo fuzz build` was writing its log, and again before the run. A fuzz
target never reads the bundle, so the build script now skips it when the
`fuzzing` feature is on, and a target starts in seconds.

The next step is OSS-Fuzz, which runs the same cargo-fuzz targets on
Google's machines around the clock. That wants targets that have run clean
nightly for a while first, so it's a follow-up. The application itself is
three small files in OSS-Fuzz's own repository: a `project.yaml` with the
contacts that get crash reports, a Dockerfile that clones the code onto
Google's Rust build image, and a `build.sh` that runs `cargo fuzz build -O`
and copies each target and its seeds out. Drafts of all three wait in
`fuzz/oss-fuzz/`. The script asks `cargo fuzz list` for the targets rather
than naming them, so a thirteenth target won't need a second pull request
to Google.

Three decoders missed the first cut, and they have targets now
([#1414](https://github.com/reliaburger/reliaburger/issues/1414)). They are the task-array
manifest, the chaos scenario file, and the council state inside a backup. The last one
shows why one target per file isn't enough. `council_backup` already fuzzes the backup
file, but its bytes are sealed with the master key, and random input never unseals. So the
JSON a restore parses once it has unsealed a backup was never reached. `council_backup_state`
starts after the seal. It also checks the one property a restore leans on: the backup name
worked out from a state must parse back to the same position, because `relish council
recover` refuses a state that doesn't sit where its name says. None of the three types
derives `PartialEq`, and `DesiredState` holds `HashMap`s that re-encode in a different order
each time. So each round trip compares `serde_json::Value`s, whose maps are ordered, rather
than the structs.

The task-array target was only half the story, though. It decodes the JSON that
`POST /v1/batch/manifest` reads, but `relish batch submit` starts from a TOML file, and a
TOML parse is a different decoder with its own corner cases: dotted keys, inline tables,
integers too big for the field. Three more targets close the gap. `task_manifest_file`
parses the TOML as relish does, encodes it as the JSON relish sends, and checks the API
decodes the same manifest. It then runs the trial registration `--dry-run` runs and, when
that succeeds, registers the manifest a second time under the same request id from the
re-decoded copy. A retry is a fresh HTTP request, decoded afresh, and it must land on the
batch the first attempt created, not a new one or a refusal. `task_array_submit` and
`batch_submit` cover the other two batch bodies, `POST /v1/batch/array` from `relish run
--batch` and `POST /v1/batch` from `relish batch`. Both check what their handlers promise
once they've settled the namespace: the request and the job it carries name the same one.

`task_manifest_file` passes its allocator as `&mut allocate` rather than `allocate`.
`TaskArrays::apply` takes `impl FnMut() -> u64` by value, which would move the closure into
the first call and leave nothing for the retry. The standard library implements `FnMut` for
`&mut F` whenever `F` is `FnMut`, so lending the closure works, and both calls draw ids from
the one counter.

### Ranking what's left

Twelve targets is a list, not a policy. Which decoder gets the next one? We
listed every place the code reads bytes it didn't make and ranked them by
who can send those bytes: anyone on the internet first, then anyone on the
LAN, then any workload, then authenticated clients and peers, then
operators. The table is in [`docs/testing.md`](../testing.md#which-decoders-have-targets).
Of the six decoders at the top, only gossip had a target. The other five are
the API's bearer check, the ingress proxy's request handling, and the three
netboot servers, which answer anyone on the LAN while `relish netboot` runs.
So 0.3.2 adds five targets:

- `api_bearer`: the `Authorization` header, before anything has
  authenticated it. Only a stored token's exact plaintext may authenticate,
  only as that token, and an agent's token only ever reads.
- `ingress_request`: the `Host` header, request target and `Cookie` header a
  client sends the ingress proxy. A request must match its route on a segment
  boundary, the HTTPS redirect must name the routed host, and the
  dashboard's session cookie never reaches a backend.
- `tftp_packet`, `dhcp_request` and `netboot_disk_report`: the three things a
  machine on the LAN can send `relish netboot`.

The TFTP target is the first one that runs a protocol rather than a parse. A
read request that names a served file goes to a real `Transfer`, the
sender's state machine, and the target plays an honest client against it:
acknowledge each block, collect the data, check it's the whole file in
order. Whatever options the request asked for, a `blksize` of 7 or 65,464,
a `timeout` of 0 or 255, the agreed values must be in range and the file
must arrive intact.

What did they find? The ingress target, run against the code as it stood,
found in under a minute that a `Host` header whose "port" wasn't digits
routed as the host in front of it. `tls.example:>0` routed to
`tls.example`, and the HTTPS redirect, which repeats the `Host` header, sent
the client to `https://tls.example:>0/`, which isn't a URL at all. A port is
digits; anything else after the colon now stays on the host and matches no
route. Writing the TFTP target's assertions turned up a second bug before
the fuzzer ran: the netboot log printed a client's ERROR text as it came,
control characters and all, while the disk report's labels next door were
already escaped. Both fixes went in with a failing unit test first.

The DHCP target needed a trick. `dhcp::decode` wraps dhcproto in
`std::panic::catch_unwind`, which runs a closure and turns a panic inside it
into an `Err` instead of unwinding further (C has nothing like it; it's
closest to a `recover()` in a Go `defer`). A crafted packet can make
dhcproto panic, and the server should call that "not DHCP" and carry on. But libFuzzer installs a *panic hook*, a function Rust calls the
moment anything panics, before unwinding starts, and its hook aborts the
process. So the catch never runs, and every dhcproto panic would look like
our crash. The target steps the hook aside for the decode alone:

```rust
fn without_panic_hook<T>(decode: impl FnOnce() -> T) -> T {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let result = decode();
    std::panic::set_hook(hook);
    result
}
```

`impl FnOnce() -> T` takes any closure that can be called once and returns
a `T`, and the generic `T` lets one helper wrap a call of any type. A panic
anywhere else in the target, in our `answer` or `encode`, still aborts.

One more fix came out of the seeds. A seed is supposed to be the same bytes
every time `make fuzz-corpus-seed` writes it, but two weren't. The join CSRs
came from fresh ECDSA keys, and ECDSA signs with a random nonce, so even a
fixed key gives new bytes each time. The backup was sealed with a random
salt and nonce, as a real backup must be. Every run of the seeder changed
three files in git for nothing. Ed25519 signatures are deterministic, so the
CSR and JWT seeds are now signed with Ed25519 keys made from fixed seeds,
and the backup seed is sealed by hand with a fixed salt and nonce, under the
key the target unseals with, so the target now gets past the GCM tag too.
With nothing random left, the corpus test compares each checked-in seed's
bytes, not just its name.

### Keeping what the fuzzer found

A run's new inputs land in `fuzz/target/corpus/`, which git ignores, so the
next run on another machine starts from the seeds again. A Sunday run of all
seventeen targets (95.6 million inputs, no crashes) left 100,811 of them,
394 MB. Nobody wants that in a repository. So how much of it is worth keeping?

libFuzzer answers part of that with a *merge*: hand it the checked-in corpus
and the new one, and it copies over only the new files that reach something
the old ones don't. Merged, the run still came to thousands of files, because
libFuzzer counts more than edges. It also counts how often an edge ran,
bucketed (once, twice, three times, four to seven...), so a config with one
more list entry than the last one is "new". Merging with `-use_counters=0`
counts edges alone, and `-set_cover_merge=1` picks a near-smallest set of
files that covers them, rather than adding every small file that brings one
edge.

That still left 5,099 files and a long tail. `council_backup_state` needed
1,250 files for every edge it found, and 438 for the first 80%. The last few
edges each come from one odd input, and a fuzzer finds those again in
minutes. So the harvest keeps the 50 files a target that add the most edges:
839 files and 238 KB for all seventeen, reaching 73% of what the run found.
They sit next to the named seeds under their SHA-1 names, and `make ci` runs
every one.

## Did it happen in some order?

Here's a history from three clients and one lease. Client 1 renews it through node A, and the
answer says the lease now expires at 5,000,100. A moment later, after that answer, client 2
reads it through node B and gets 5,000,000. Nothing was lost: the council still has the new
expiry. No counter went backwards. Every invariant the soak checked was happy. And it was
still wrong, because a read that starts after a write has finished must see that write.

That rule has a name. A store is *linearizable* when every operation looks as if it happened
at one instant between its call and its return, and the answers are the ones those
operations would give run one at a time in that order. Operations that overlap may go either
way. Operations that don't overlap can't swap. A stale read breaks the second rule and
nothing else, so you only see it by looking at the whole history at once. That's what etcd's
robustness tests do, and they found lost writes after a crash and revisions going backwards
that their invariant checks had missed. The council is a Raft store with leases, the same
shape as etcd, so from 0.2.4 our soak records a history and checks it the same way
([#1399](https://github.com/reliaburger/reliaburger/issues/1399)).

### Recording what the clients saw

The council doesn't offer a general key-value API, but it does offer test leases: grant a
namespace, renew the lease, read it, release it. That's a lock and a key-value record in one,
and every node serves it, forwarding writes to the leader and confirming leadership before it
answers a read. `scripts/release/council_history.py` runs four client threads for the whole
soak. They take turns holding leases on two namespaces, and every request goes to a node
picked at random. Each operation is two lines in a JSON Lines file: a `call` before the
request goes out and a `return` when the answer comes back.

The interesting answers are the ones that don't come back. A timeout tells you nothing: the
leader may have committed the grant and crashed before replying, or never seen it. It may even
commit it later, after the client gave up. So the recorder writes `unknown` for a timeout, a
dropped connection or any 5xx, and the checker treats that operation as never returning. It
may take effect anywhere after its call, or not at all. Getting this wrong in either direction
is bad. Count a timeout as a failure and a grant that did commit looks like a phantom lock
later; count it as a success and a grant that never happened makes the next client's grant
look like two holders at once.

### A search with a memory

The checker, `scripts/release/linearizability.py`, is a small Python port of
[Porcupine](https://github.com/anishathalye/porcupine), which is the Wing and Gong search with
Lowe's memoisation. At each step it asks: which operations could come next? Any operation
whose call came before every remaining operation's return. It tries each one against the
model (a free or held namespace, a lease's expiry, whether cleanup has started), and moves on
when the model's answer matches what the client saw. When nothing fits, it backs off. The
memo is a set of (model state, operations done) pairs it has already explored, so two orders
that reach the same place aren't searched twice.

Two tricks keep it fast. Namespaces never affect each other, so each is checked on its own
(Porcupine calls this P-compositionality). And an unanswered renew of lease L can only matter
while L holds the namespace; once L is gone it never comes back, since lease ids are random.
The search forgets such operations once they can't matter, so branches that differ only in
them meet in the memo again. Before we added that, a history of 20,000 operations against a fake
council that timed out one request in fifty didn't finish in two minutes. After it, the same
history takes a twentieth of a second, and so does one where nearly half the requests time out
or fail.

It's still exponential in the worst case, and a soak can't hang on its own checker. Each
namespace gets a budget of states, and a search that runs out reports *inconclusive*. At
first the record said so without failing the run, and the deadline, 600 seconds, was shared
by every namespace. Review found what that adds up to
([#1437](https://github.com/reliaburger/reliaburger/issues/1437)): if the first namespace
used the whole 600 seconds, every later one gave up after its first 1,024 states, and the
soak went green with next to no linearizability coverage. A check that can quietly not
happen isn't a gate. So each namespace now gets its own deadline, and an inconclusive check
fails a fast or final tier; only a custom run, which gates nothing, reports it and moves on.
A violation fails every run, and the record shows the
smallest failing slice: the shortest prefix of the history that fails, then the latest
quiet point (no answered operation in flight) from which the tail still fails, starting from
any state at all. For the stale read above, that's two operations, the renew and the read,
out of the thousands around them.

### A history a stranger can judge

That checker has a blind spot, and it's us. We wrote the council, the client and the model,
so a wrong idea about how a lease should behave could sit in all three and agree with itself.
For the thirteen promises 1.0 makes, we want a second opinion: a checker written by somebody
who hasn't seen our code or our checks, and who gets only the promises and a page about the
file ([#3413](https://github.com/reliaburger/reliaburger/issues/3413)).

So the soak now writes a wider history. The `call` and `return` lines stay exactly as they
were, and new kinds of line join them: a deploy or a job is a call too, a fault has a start
and an end, and an `observe` line says what somebody saw, such as the numbers in a ledger or
the version that answered a request. `linearizability.py` skips the operations it has no
model for, so it gives the same answer on the big file as on the small one.

The hard part was time. When did the power go off? We know when we ran `limactl stop --force`
and when it returned, and the cut happened somewhere in between. Write down either one as
"the" moment and a checker will sooner or later blame the cluster for a write that landed in
the gap. So no line claims a moment. A `call` or a `fault_start` says "not before this", a
`return` or a `fault_active` says "by this time at the latest", and an observation carries
both ends. The same honesty goes for gaps. A field nobody recorded is left out, never filled
in with a zero, because "we saw no failed requests" and "we didn't look" are different things.

Can you judge a soak that ran before any of this existed? Mostly, yes. The evidence already held the
answers, scattered over forty kinds of file, and `torture_history_convert.py` gathers them.
It takes the time of a power cut from the name of a log file, and the end of a fault from the
moment the harness began waiting for recovery. The times are wider than live ones, and the
first line of the file says so. That gives the new checker something to be compared on: old
soaks whose verdict we already know, including a few that failed.

We decided against two things. The harness's own verdicts stay out of the history, since a
second opinion that has read the first isn't one. And the recorder can't fail the soak. It
runs beside the thing it records and gives up after five seconds. Its errors never reach the
soak, but the history's first line counts them, since a gap nobody mentions looks like
nothing happened. And it stays outside the stopwatch where the soak times a rolling update, or
the measuring would show up in the measurement.

What about the page itself? A document that lags behind its format is worse than none when
it's all the reader has. So a test collects every event, operation, fault and field the code
knows, and fails if one of them isn't on the page.

Our first version of that page also said, promise by promise, what we knew we weren't
recording. Handy for us, and a gift-wrapped list of our own suspicions for the one person who
wasn't supposed to have any. So that part moved to a page of ours, and a script makes the two
files the checker's author does get: the format, and the promises without the column that says
how each one is going.

### Breaking it on purpose

A checker that never fails proves nothing, so we broke the council. The lease read handler
starts like this:

```rust
if let Some(council) = &state.council
    && !confirmed_lease_leader(council).await
{
    return forward_test_lease_request::<()>(/* ... to the leader */).await;
}
```

Add `&& false` to that condition and a follower answers from its own copy of the state,
which lags the leader. The gated cluster test
`a_lease_history_through_a_leader_kill_is_linearizable` runs three in-process nodes, the
history client against all three for 40 seconds, and kills the leader after 15. Our first
broken run passed. So did the second. In-process nodes catch up within a millisecond or two,
and the clients, pausing between operations, never read inside that window. So the client now
reads every write straight back through a different node. With that, the broken build failed
three runs out of three, each time on a renew that returned one expiry and a read 3 ms later,
through another node, that returned the one before. The honest build passed every run.

A kill has a blind spot, though. A killed leader answers nothing, so it can't serve a stale
read. The dangerous leader is the one that's alive and cut off, still sure it leads, while the
others elect someone new. The fixture's nodes already carry the switch a `node-kill` fault
throws: a `NodeTransportGate` that makes every cluster transport behave as if the node had
gone, while its API keeps answering. So a second test quiesces the leader's gate instead of
killing it, waits for one of the other two to win an election, leaves the old leader cut off
ten seconds more, and heals it (#1415). It passes. The leader-confirmation check is what makes
it pass: the old leader can't reach a quorum, so it can't prove it leads, and it refuses or
forwards instead of answering from its copy.

The checker's first finding wasn't that bug, though. It was in our model. On the honest
build, a read during a release saw the lease *cleaning*, and the model said that couldn't
happen: a release was one step, held one instant and free the next. But the council releases
a lease in two writes, cleanup first and removal after, and a read can land between them.
The history was right and the model was wrong. Now each release brings an extra optional
operation, "cleanup started", that may happen anywhere in the release's interval. It's a
useful reminder that a model is a claim about the system too, and the checker tests it as
hard as it tests the code.

The test drives Python from Rust, which needs two things we haven't used together before.
`tokio::process::Command` is the async version of `std::process::Command`, so waiting for the
client doesn't block a runtime thread while the cluster runs on the others.
`.kill_on_drop(true)` ties the child to the Rust value: if the test panics before it waits, the
`Child` is dropped while unwinding and tokio kills the process, so a failed run can't leave a
client hammering ports another test is about to lease. In C or Go you'd write that cleanup by
hand on every exit path; here it's the type's job. The nodes come from the fixture with
`NodePlacement { test_operations: true, ..NodePlacement::default() }`, the struct update syntax
from Chapter 1: every field we don't name comes from the default.

What doesn't this cover? Only what the clients do. The soak's apps, jobs and upgrades write to
the council too, and the history sees none of it.

### Every chunk exactly once

Jobs are the next most important thing the soak writes. The council promises that every
task-array chunk completes exactly once
([#1415](https://github.com/reliaburger/reliaburger/issues/1415)). The leader grants a chunk
to a node, and the node reports it done. If the node dies first, the leader grants the chunk
again with the next attempt number, and that number fences off a late report from the dead
node. So a chunk can *run* twice, but it must be *counted* once.

The soak can't see grants: they live only in Raft state. What it can see is the accepted
results, through `GET /v1/batch/{id}/results`. Each row there names the grant attempt that
produced it, and that's enough for a model with two rules:

1. **Counted once.** A chunk's rows hold each of its tasks exactly once, and every row comes
   from the same grant. Rows from two grants in one chunk mean the council accepted the chunk
   twice.
2. **Run again only after a re-grant.** The audit runs already post one effect per execution
   to a ledger outside the cluster. A task whose chunk was granted once can't have run more
   often than its accepted attempts. Extra runs need a grant attempt above 1.

Reading every row of a 262,144-task run after each drain would cost hundreds of requests. So
`job_soak.py` reads the first chunk, the last chunk and six picked at random, from a generator
seeded with the run's name, so a rerun reads the same ones. It reads small runs whole. Each
checked chunk's grant goes into `chunk-history.jsonl` next to the campaign state, and the
qualification record counts the chunks checked and how many of them were re-granted. A
re-grant isn't a failure; it's the evidence that the soak's faults exercised the fence.

## A shell in the container

Type `relish exec web sh` into 0.3.5 and you get your prompt straight back.
No error, no shell. `relish exec` was one request and one answer: the CLI
posted the command, the node ran it with stdin on `/dev/null`, waited up to
five minutes and sent back everything it printed. A shell with nothing to read
exits at once. So does anything you'd want to watch: `tail -f`, a database
console, a migration that prints its progress. Everyone who has typed
`kubectl exec -it` or `docker exec -it` expects a shell there, and debugging a
live container is a day-one job, so 0.3.6 makes `relish exec` a session
([#710](https://github.com/reliaburger/reliaburger/issues/710)):

```sh
relish exec -it web -- sh                     # a shell, with a terminal
relish exec web -- tail -f /var/log/app.log   # output as it's written
relish exec -i web -- psql < migrate.sql      # stdin piped through
```

Three things have to change for that. The API needs a connection that
carries bytes both ways for as long as the session lasts. Something has to
hold the command and its terminal while it runs. And the local terminal has
to get out of the way, so that Ctrl-C reaches the remote shell instead of
killing `relish`.

### Why a WebSocket

`relish logs -f` streams over a long HTTP response, and that works because
logs only flow one way. A session needs stdin going in while output comes
out, so we use a WebSocket: an ordinary HTTP request that the server answers
with `101 Switching Protocols`, after which the TCP connection carries
framed messages in both directions. It goes through the same TLS listener,
the same bearer token and the same middleware as every other request, and
axum already speaks it: the dashboard's live log view uses one.

The route is `GET /v1/ws/exec/{app}/{namespace}`, and the handler's shape is
the important part:

```rust
pub(super) async fn ws_exec_handler(
    watch: Option<axum::Extension<crate::sesame::auth::CredentialWatch>>,
    auth: Option<axum::Extension<crate::sesame::auth::AuthContext>>,
    State(state): State<ApiState>,
    Path((app, namespace)): Path<(String, String)>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    upgrade: WebSocketUpgrade,
) -> Response {
    // role, scope and `exec` permission: exactly a one-shot exec's checks
    // ... parse the query, take a session permit, start the command ...
    upgrade
        .on_upgrade(move |socket| async move { /* copy until it ends */ })
        .into_response()
}
```

`WebSocketUpgrade` is an *extractor*, like `Path` and `State`: axum builds it
from the request before the handler runs, and refuses a request that isn't a
real handshake. Calling `on_upgrade` doesn't upgrade anything yet. It returns
the `101` response, and hands axum a closure to run once the response has
gone out and the connection has switched. Everything before that line is
still plain HTTP, so that's where every check goes. Once the socket is live,
there's no status code left to refuse with. The handler checks the deployer
role, the token's scope and the `exec` permission, then starts the command,
all before `on_upgrade`. An unknown app is a `404`, a read-only token a `403`,
a node already running sixteen sessions a `429`, and the client sees each as
an ordinary HTTP error.

What crosses the socket is small. WebSockets have two kinds of message, text
and binary, and we use one for each job. Stream data is binary: the first
byte names the stream (`0` stdin, `1` stdout, `2` stderr) and the rest are the
bytes, untouched, because a terminal speaks escape sequences and arbitrary
bytes that don't survive being forced into a string. Control is text: one
JSON object per message, from a serde enum:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ServerControl {
    Started { instance: String, node: String },
    Exit { code: Option<i32> },
    Error { message: String },
}
```

`#[serde(tag = "type")]` is serde's *internally tagged* representation: the
variant's name goes in a `type` field beside the variant's own fields, so
`Exit { code: Some(3) }` is `{"type":"exit","code":3}`. Go's `encoding/json`
would need a hand-written `UnmarshalJSON` to switch on that field; here the
compiler writes it. `deny_unknown_fields` makes a typo an error instead of a
silently ignored field. The whole protocol, including the query string that
names the command (`?command=sh&command=-c&command=ls&tty=true&rows=24`), is
in `src/bun/exec_wire.rs`, and the design doc spells it out for anyone writing
another client.

### Who holds the command

A one-shot exec doesn't run under Bun. Every workload has a durable *process
owner*, a small helper outside Bun that survives Bun restarts, and an exec
goes to it over a Unix socket. The owner launches a child owner for the
command, the child owner runs it through the execution gate, and the output
lands in two capped files that the owner reads back at the end. That's why a
Bun self-upgrade in the middle of an exec doesn't leave an orphan behind: the
owner holds the command, and closing the socket tells it to kill it.

A session needs the same guarantee, but the output can't go to files. It has
to come to Bun as it's written. We could have let Bun spawn the command itself
with pipes. That's simpler, and it's wrong twice: a host app's command has to
run as the app does (its user, its environment, its cgroup), which is the
owner's job, and if Bun died mid-session the command would carry on with
nobody to stop it.

So Bun makes the command's stdio and hands it to the owner. A file
descriptor can travel over a Unix socket: `sendmsg` with an `SCM_RIGHTS`
control message installs a duplicate of each descriptor in the receiving
process. Bun opens a pseudo-terminal (or three pipes without `-t`), sends the
`attach` request with the command's three ends beside it, and keeps its own
ends:

```rust
let descriptors = stdio.each_ref().map(|fd| fd.as_raw_fd());
let sent = sendmsg::<()>(
    socket.as_raw_fd(),
    &[io::IoSlice::new(bytes)],
    &[ControlMessage::ScmRights(&descriptors)],
    MsgFlags::empty(),
    None,
)?;
```

`stdio` is a `[OwnedFd; 3]`. `OwnedFd` is Rust's *I/O safety* type: a value
that owns one open descriptor and closes it when it's dropped, the way a
`File` does, but for any kind of descriptor. A `RawFd` is just an `i32`, and
nothing stops you closing it twice or using it after someone else closed it;
`OwnedFd` makes "who closes this?" a question the compiler answers. Its
borrowed form, `BorrowedFd<'a>`, carries a lifetime, so it can't outlive the
`OwnedFd` it came from. When `send_attach_request` returns, `stdio` drops and
Bun's copies of the command's ends close. That matters: a pipe reads as ended
only when every copy of its write end has gone, and a pseudo-terminal's
controller side reads as ended only when every copy of the terminal has.

The owner passes the three descriptors on to its child owner, which needs them
at known numbers. A process can't be handed arbitrary descriptors by
`Command`, so the owner moves them there itself, in the child, between `fork`
and `exec`:

```rust
// SAFETY: the closure runs in the forked child before `exec` and
// only calls `dup2`, which is async-signal-safe, on descriptors
// this owner holds open across the spawn; `last_os_error` only
// reads errno. Nothing allocates.
unsafe {
    helper.pre_exec(move || {
        for (source, target) in raw.iter().zip(HANDED_DESCRIPTORS) {
            if nix::libc::dup2(*source, target) == -1 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    });
}
```

`pre_exec` is `unsafe` because of where the closure runs: in a copy of a
multi-threaded process, after `fork`, where another thread might have been
holding the allocator's lock at the moment of the copy. Only
*async-signal-safe* functions are allowed there, the same list you'd be held
to in a C signal handler. `dup2` is on it; `format!` isn't. The copies above
are made with `F_DUPFD_CLOEXEC` at 10 or higher first, so moving them down to
3, 4 and 5 can't overwrite one that hasn't moved yet. The child owner then
gives them to the execution gate as stdout and stderr, and the gate hands
descriptor 3 to the command as stdin.

A terminal needs one more step. For Ctrl-C to signal the job running in the
remote shell, the terminal has to be the shell's *controlling terminal*, and
only the leader of a session can take one. So the child owner starts the gate
with `setsid` in its `pre_exec` instead of a new process group, and the gate
takes the terminal with the `TIOCSCTTY` ioctl before it `exec`s the command.
On runc, the command is `runc exec` with a terminal. runc sees a terminal on its own
stdio, makes a second one inside the container, and copies between the two.
That's why `tty` inside a container prints `/dev/pts/0` and not "not a tty":
the container has a terminal of its own. It needs somewhere to make one,
though. The first run of the runc test failed with `open /dev/pts/ptmx: no
such file or directory`: our containers mounted a fresh `/dev` but no
`/dev/pts`, which only rootless containers had. Every container now gets a
private devpts instance, as Docker's do. Resizes arrive the same way they
would at your desk. Bun sets the size of its terminal (`TIOCSWINSZ`), the
kernel sends `SIGWINCH` to whatever runs in the foreground there, and runc
passes the new size on.

The first size was the catch
([#3334](https://github.com/reliaburger/reliaburger/issues/3334)). runc
makes the container's terminal at 0 by 0 and copies the size of Bun's onto
it only once the command has started, so a command that asks for its size
straight away (`stty size`, a TUI drawing its first screen) sometimes got 0
rows and 0 columns: 1 session in 50 on an idle machine, more under load.
`runc exec --tty` has no flag for a size, but an OCI process spec has a
`consoleSize`, and runc sets it on the terminal before the command runs. So
for a terminal session Bun doesn't pass `--tty`: it reads the container's
`config.json`, takes its `process` (environment, user, working directory,
capabilities: what `runc exec` itself would have copied), puts in the
command, `terminal: true`, `TERM=xterm` and the client's size, and passes the
result with `runc exec --process`. The spec holds the app's decrypted
environment, as `config.json` does, so it's an owner-only file in the
bundle, and it lives as long as the session: `ExecSession`'s guard owns an
`ExecProcessFile` whose `Drop` deletes it, wrapped in `DropOffRuntime` so the
unlink runs on the blocking pool, and a Bun that dies mid-session leaves one
that the next Bun sweeps when it adopts the container, or the container's
retirement does. Rust drops a struct's fields in the
order they're declared, so the guard's cancellation (which kills the
command) runs before the file goes. ProcessGrill never had the problem: Bun
opens the terminal at the asked size before the owner starts the command.

When the session ends, Bun closes its socket and the owner kills the
command's process group, as for a one-shot exec. runc needed one more thing.
The command `runc exec` starts inside the container leads a session of its
own, so it's in no group the owner knows, and killing runc leaves it running.
A cancelled exec helper now walks the processes under its gate in procfs and
kills every group it finds there, which takes the container's command down
with it. The same walk runs when a one-shot exec times out, which could leave
its command behind in the container in the same way.

Handing the request over has one more trap, which one-shot exec had already
fallen into. An owner serves one client at a time, so it gives each a 100 ms
read timeout and hangs up on one whose request hasn't arrived by then. On a
loaded host, a Bun thread can be descheduled between `connect` and `sendmsg`
for longer than that. The owner hangs up, and Bun's `sendmsg` fails with
"Broken pipe". Or the request lands just as the owner closes, and Bun's read
of the "started" line fails with "Connection reset by peer". One-shot exec
learned to send its request again after a drop like that
([f082cd062](https://github.com/reliaburger/reliaburger/commit/f082cd062)).
Attach didn't, and starting several sessions into one container side by side
sometimes failed one of them with exactly those two errors
([#3401](https://github.com/reliaburger/reliaburger/issues/3401)).

Asking again is only safe if the owner never read the request. A command
that may be running must not start a second time. So each attempt reports
which of two kinds of failure it was:

```rust
enum AttachStart {
    /// The owner hung up before it read the request, so no command
    /// started and asking again is safe.
    Unread(io::Error),
    /// Anything else. The command may be running, so this is the answer.
    Failed(io::Error),
}
```

Both variants carry the same error. The tag is what matters: it says
whether asking again is safe, and a `match` can't forget to ask. The retry
loop reads like the rule it enforces:

```rust
match start_attach(&path, &request_line, request, deadline).await {
    Err(AttachStart::Unread(_)) if attempt < OWNER_REQUEST_ATTEMPTS => {
        attempt += 1;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Err(AttachStart::Unread(error) | AttachStart::Failed(error)) => return Err(error),
    Ok(started) => break started,
}
```

The `if` after the first pattern is a *match guard*: the arm only matches
when the guard holds too, so the tenth unread drop falls through to the next
arm. That arm's `|` joins two patterns that both bind `error`, which Rust
allows because the binding has the same type on both sides.

A failed `connect` or `sendmsg` is `Unread`: the request never got in. At the
read, only a reset is. Linux resets a Unix socket's peer only when it was
closed with data still unread in its queue, so a reset proves the owner never
read the request. An end of file proves nothing: an owner that read the
request, started the command and then died looks the same. So an end of file
is never retried. A duplicate run is worse than a failed attach. That
leaves macOS without the retry at the read, because there a socket closed
with unread data reads as an end of file too. Each attempt opens a fresh
terminal or fresh pipes, since the failed attempt's descriptors died in the
owner's queue, and all attempts share one 10 s deadline
(`OWNER_ATTACH_TIMEOUT`), so asking again never stretches the wait.

The deadline needed more care than that, as review of the first version
showed. That version put a `tokio::time::timeout` around the blocking send,
and a timeout there doesn't stop anything. `spawn_blocking` runs its closure
on a thread of Tokio's blocking pool, and dropping the future that waits for
it only stops the waiting. The thread carries on. So a send that was slow,
or queued behind a busy pool, could hand the owner the request after Bun had
told the caller the attach failed and dropped its ends of the stdio. A
command without a terminal would then run with nobody watching it. Now
nothing abandons the send. It bounds itself: it refuses to connect after its
latest start, each write waits at most 250 ms, and no write starts after the
last one that can finish in time. The loop starts an attempt only while one
send still fits before the deadline (`ATTACH_SEND_RESERVE`), and the pause
between attempts never runs past that point. If the deadline passes while
Bun waits for the "started" line, Bun drops the socket, and the owner kills
the command as it would for any session that ends.

One gap was left, on the owner's side, and a second review found it. A
request sent in good time can still wait in the socket's queue while the owner
is stalled: a slow disk, or a paused VM. Bun gives up and closes its end, but
the kernel keeps what was already sent. When the owner wakes, it reads a
complete request and starts a command for a caller that has gone, who by then
may have run it again. So before it starts any exec, the owner looks at the
socket once more (`caller_waits`): a `recv` with `MSG_PEEK`, which reads
without taking anything, and `MSG_DONTWAIT`, which answers at once. "Nothing
yet" means the caller is still waiting. An end of file means it has left, and
the owner starts nothing. A caller that leaves just after that look has its
command cancelled on the owner's next turn, so this narrows the gap to that
instant, and doesn't close it. The test freezes a real owner with `SIGSTOP`,
queues a request, closes the client and wakes the owner. It can only fail on
Linux, because macOS already refuses such a socket before the owner reads it.

Three tests pin down Bun's side. One gives an attach less than a send's
reserve and checks that the owner never hears from it. The second makes a send
whose latest start has passed, as a queued one would, and checks that it never
connects. The third, on Linux, plays an owner that hangs up on every request
until just before the deadline, then checks that no request arrived after it.

### Bun's side: bytes in, events out

Bun holds the other ends: a pseudo-terminal's controller, or three pipes. The
session task reads them with `tokio::io::unix::AsyncFd`, which registers a
descriptor with Tokio's reactor (epoll on Linux, kqueue on macOS) and wakes a
task when it's readable or writable. Registration is `unsafe` since Tokio
1.54: the reactor keeps the raw number, and if the descriptor were closed and
the number reused while registered, it would be watching the wrong file. An
`OwnedFd` moved into the `AsyncFd` can't be closed behind its back, and the
`SAFETY` comment says so.

The runtime gives the API an `ExecSession`: a stream of events (`Output`,
then one `Exit` or `Failed`), a sender for stdin and one for resizes. Every
queue in it is bounded. If the client reads slowly, the events queue fills,
the task stops reading the command's output, the pipe fills, and the command
blocks at its next write, the same backpressure `ssh` gives you. In the
other direction, the API task mustn't wait for stdin room while output piles
up behind it, or a `cat` whose output nobody reads would wait forever for input
it can't take. `tokio::select!` lets one branch run only when a condition
holds:

```rust
permit = async move {
    match reserving {
        Some(sender) => sender.reserve_owned().await.ok(),
        None => None,
    }
}, if pending.is_some() => { /* hand the waiting chunk over */ }
message = socket.recv(), if pending.is_none() => { /* read the client */ }
```

With a chunk of stdin waiting, the task stops reading the socket and waits for
room, while the output branch keeps running. The client's input backs up into
TCP, and nothing deadlocks.

A review found two ways it still could. The first version wrote output to
the socket inline, inside a `select!` arm: `socket.send(...).await`. A client
that stops reading doesn't close anything. The kernel keeps the connection
alive with zero-window probes, and that `send` waits for ever. While it
waits, the loop polls nothing else, so the idle timeout and the token check
never fire, and the session holds one of the node's sixteen places until the
node restarts. One deployer could take all sixteen. The fix is the same
split we'd made for stdin: a task of its own writes to the socket from a
bounded queue, and the loop only hands it messages when there's room. A
stuck client now stops the output, and the idle timer, which only counts
output the client takes, ends the session. `relish` had the mirror image:
it sent stdin inline too, so with a big input through `cat` it stopped
reading output while the node stopped reading input, each waiting for the
other. Its stdin now goes out from a future of its own. Both fixes have
tests that hang on the old code: a client that never reads while the
command floods it, and a fake node that sends 32 MiB before it reads any
input.

The same review asked what a session's stdin queue can hold. Sixteen
messages sounds small until you remember a WebSocket message can be 64 MiB
by default. The upgrade now sets `max_message_size` and `max_frame_size` to
64 KiB, four times what `relish` sends, and a bigger message ends the
session.

Ending a session is a drop. `ExecSession` carries a
`tokio_util::sync::DropGuard`, which cancels a `CancellationToken` when it's
dropped, and the cancellation drops the future that holds the owner socket,
which closes it, and the owner kills the command. The API task drops the
session when the client disconnects, after 30 minutes with no input and no
output, when the token that opened it is revoked, or when the command exits.
Each of those is one `break` out of one loop, and whichever path it takes,
the command can't outlive it. That's RAII, the same idea as a `File` closing
itself, applied to a process on another machine.

### The terminal at your end

With `-it`, `relish` puts your terminal in *raw mode*: no line editing, no
echo, and Ctrl-C arrives as the byte `0x03` instead of `SIGINT`. The remote
terminal does all of that instead, so Ctrl-C interrupts the remote job and
Ctrl-D ends the remote shell. Raw mode must be undone however `relish`
leaves, or your shell is unusable until you type `reset` blind. A guard
type handles it:

```rust
pub struct RawTerminal(());

impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}
```

`Drop` runs on a normal return, on an early return through `?`, and while a
panic unwinds, so one value covers every way out. The `(())` field is private,
so the only way to get a `RawTerminal` is `RawTerminal::enable()`, which
switches the mode on: you can't have the guard without the state it undoes.
`SIGTERM` and `SIGHUP` would kill the process without running destructors, so
`relish` catches those during a session and ends it the normal way.

We tripped over one thing here. The first version read stdin with
`tokio::io::stdin()`, and an interactive session never exited: the remote
shell had gone, `relish` had printed everything, and the process sat there.
Tokio reads stdin on its blocking thread pool, because there's no portable
non-blocking read of a terminal, and when `main` returns the runtime waits for
every blocking task to finish. A read waiting for a key press doesn't. The
piped tests passed, because their stdin ended; only the terminal test, with
stdin that never ends, showed it. Stdin is now read on a plain thread, which
the process doesn't wait for.

### Testing it

The tests climb from the parts to the whole. `exec_stream.rs` runs a real
shell on real pipes and a real pseudo-terminal: separate streams, stdin and
its end, output before exit, a terminal of the asked size, and a dropped
session killing its command. `exec_wire.rs` round-trips the query string and
pins each control message's JSON. `exec_session_tests.rs` serves the real
router on a socket and plays the command's part through channels: a read-only
token gets `403` and an audited refusal, a token scoped to another namespace
gets `403`, output arrives before the exit, stdin and resizes reach the
command, closing the socket fires the kill, and both audit records say what
ran and how it ended. An idle session is closed after its timeout.

`tests/suite/exec_attach.rs` goes through a real process owner: the
workload's environment, streaming, piping, an interactive shell with a
resize, Ctrl-C and Ctrl-D, and a dropped session whose command must be gone.
`tests/suite/relish_exec.rs` is the whole path: a real Bun, the compiled
`relish` and, for `-it`, a pseudo-terminal the test opens itself and types
into. It checks the remote shell has a terminal of the local one's size, that
the local terminal is raw during the session and cooked again after, and that
Ctrl-C interrupts the remote `sleep`, not `relish`. On Linux, `make
test-linux` does the same in a runc container: `tty` succeeds, a resize
reaches the container, stdin goes through, and closing a session stops a
command that's still writing, with and without a terminal.

`attach_request_is_sent_again_when_the_owner_drops_it_unread` plays an owner
that hangs up on its first three requests once each has arrived, unread, and
checks that the session still starts and ends with exit 0. Before the fix it
failed with the reset. On macOS that fake owner's hang-up reads as an end of
file, so the test runs on Linux only.
`attach_gives_up_on_an_owner_that_drops_every_request` checks that the
asking stops well inside the deadline. The runc test
`parallel_runc_sessions_into_one_container_are_independent` starts eight
sessions at once, with and without a terminal, for 25 rounds while six
threads spin. It never caught the original failure: about 10,000 sessions
in a VM passed on the unfixed code. It stays as a guard that parallel
sessions keep their own output and exit codes.

Two of those tests lied to us before they told the truth. The first version
of the Ctrl-C check typed `echo still-here` and waited for `still-here`. It
passed even when Ctrl-C did nothing, because the remote terminal echoes what
you type, and the echo contains the text. Now the command prints
`still""-here`, which only the shell's output turns into `still-here`. The
grill test of a dropped session failed for a better reason: the child owner
kept the `Command` it had spawned the gate with, and that `Command` still held
the gate's end of the activation channel. The owner then waited for that
channel to close, which it never did, so it never noticed it had been told to
stop. Dropping the `Command` right after `spawn` fixed it. One-shot exec only
got away with it because a temporary `Command` drops at the end of its
statement.

### Doing it cold

Once it merged, we read the manual and `relish exec --help` as someone who'd
never seen them, and then used the command on a two-node cluster of
`--runtime process` nodes on a Mac, one app pinned to each node. The streaming,
`-i`, `-it` and Ctrl-C all did what the manual said. The rough edges were
around the outside.

`relish exec web`, with no command, reached the node and came back as the
node's own JSON: ``API error (status 400): {"error":"no command to run: add
one or more `command` parameters"}``. The `command` parameters are the WebSocket's
query string, which nobody typing at a shell has seen. One attribute fixes
it: `#[arg(trailing_var_arg = true, required = true)]`, and clap refuses the
line before anything is sent.

Two more waited for another change that was already rewriting the code that
picks the node (Chapter 3, "The tunnel goes where the instance is"):
`--instance` took only the full id (`default__web-1`), while `relish
port-forward` also takes `web-1` and `1`; and when nothing matched, a typo,
the wrong `--namespace`, a stopped app and a crashed one all got the same
`no running instance of default/nope was found on a reachable node`. That
change gave exec port-forward's `names_instance`, so `web-1` and `1` work
too, and made the message point at `relish apps web --namespace default`,
which tells those cases apart.

The last rough edge only showed up because we drove `-it` from a
pseudo-terminal we opened ourselves, as a CI job or `script` would. Nobody had
told that terminal its size, so it reported 0 by 0, and the remote shell got
a 1-by-1 terminal (`stty size` printed `1 1`). A zero dimension now counts as
"unknown", which is 24 by 80:

```rust
match size {
    Ok((cols, rows)) if cols > 0 && rows > 0 => TerminalSize { rows, cols },
    Ok(_) | Err(_) => TerminalSize::DEFAULT,
}
```

The `if` after the pattern is a match guard: the arm matches only when the
pattern does *and* the condition holds, and anything else falls through to
the next arm.

What we didn't fix then: a command that isn't in the instance (`relish exec
web nosuch`) printed `Error: No such file or directory (os error 2)` and
exited `1`, where a shell would say `nosuch: command not found` and exit
`127`. The message comes from the gate that replaces itself with the
command, which every host workload's start shares, so it was a change for
that code's own issue, not a read-through. 0.4.0 made it (#2830, #2816):
the gate's errno now reaches `relish`, which says `command not found in the
instance: nosuch` and exits `127`, or `126` for a file it can't run.
"Breaking Things on Purpose" has the details.

### What we left out

The limits are constants for now: 30 minutes idle, sixteen sessions a node.
A command killed by a signal reports no signal number, so `relish` exits `1`
for it rather than `128 + n`. `--debug` (a debug container beside the app)
and `--privileged` are still planned. And the Apple Container runtime, which
nothing runs in production, can't stream.

## Lessons learned: audit the evidence too

Export a log file, replace it with new contents under the same name, then export
again. Both commands report success. Where did the first archive go? The exporter
used a content hash to notice the change, but used only the filename for its
archive key. The second write replaced the first. Detecting a new generation and
preserving that generation are two different requirements.

The [September audit](../qualification/2026-09-17-code-audit.md) reproduced this
with temporary files, without a running cluster. It also found that exporting to
a second destination reused the first destination's checkpoint. A checkpoint
must describe what was acknowledged, by whom and where. “We've seen these bytes”
isn't enough evidence to delete their source.

A passing test can establish the wrong thing. The audit's temporary certificate
probe passed when issuance panicked on an invalid DNS name. That was useful for
confirming a report, but it would be a terrible permanent regression test. The
real regression must require an ordinary error and fail if issuance panics.
The temporary probes were removed; their results and limitations remain in the
audit record so the next implementation starts with a reproducible observation.

The same distinction applies to our catalogue. Unknown means we didn't establish
the result. A deliberately unsupported case needs an explicit profile contract;
a required case without evidence must not become a green skip. Fresh capability
evidence can expire while a case waits, and collecting an HTTP response doesn't
prove that the intended workload answered it. Assert the outcome we actually
care about, including the cleanup outcome.

Fault ownership is part of that result. If cancellation arrives after a server
accepts an injection but before the client records its ID, cleanup can't rely on
an empty client list. Track the pending operation and reconcile it. Healing every
fault on the node would remove someone else's experiment too. Exact ownership
matters most when the happy path has already stopped running.

Our own examples need the same treatment. 0.2.1 started refusing a health
timeout longer than its interval, since a probe that outlasts the interval
overlaps the next one. The quickstart's built-in `hello` app set `interval = 1`
and left the timeout at its default of 5 seconds. Its unit test only parsed the
manifest, so it stayed green, and the first staged install of the 0.2.1
candidate stopped at its very last step: "run hello through ingress". Parsing
proves the TOML is well formed; only validation proves the cluster will take
it. Now the demo's test runs `validate_intrinsic`, the same checks the API
applies, and `tests/suite/documented_manifests.rs` runs them on every manifest
we tell people to apply as written: everything in `examples/`, and the TOML in
the README, the quickstart, the Linux servers guide and the website.

The same steps work on real machines. `relish setup --ssh` drives the system
`ssh` binary rather than an SSH library, so a person's keys, agent and known hosts
all behave as they do at a prompt. It's a separate flow from the laptop's rather
than a mode of it, which meant one trait we didn't write: a qualified path stays
exactly as it was. Real machines also change what a failure costs. Nothing moves
until every machine has passed its checks, and the report lists every problem on
every machine, because finding them one at a time over four machines is miserable.
Reaching those machines from a shell needs care too. The remote side re-parses
what `ssh` sends, so each argument is quoted, and a host that starts with a dash
is refused, because `ssh -oProxyCommand=...` would run it.

Setup ends by waiting for a healthy council, and its first version spelled
that "every machine is a member". It is on three machines, and on seven. On
eight it never is: the council stops at seven members, so the eighth runs
without a seat, and setup waited for a seat that never comes, gave up after
45 seconds, and called a healthy cluster broken. The release check built
three machines, so it couldn't see it. Now `quorum_ready` wants one member
per machine up to the cap, every member a machine setup owns, and an owned
leader, and the check takes `--machines N`.

How do you test a flow whose whole job is changing other people's machines? The
same way we tested the laptop path: a fake. `Ssh::shell_script` swaps the `ssh`
binary for a shell script, as `fake_lima` does for `limactl`, and the script in
`server_runner.rs` plays three machines. It names each call from the script it
was sent (pre-flight, packages, files, the `bun` link, start), writes
`<host> <user|root> <step>` to a log, and answers the way a machine would: a
pre-flight report, `used=yes` once files have landed, a list of the files in
the bundle. A file called `fail/b-preflight` makes that step fail. The tests
then read the log. One machine failing its checks leaves three `user
preflight` lines and nothing run as root, anywhere. A failure at the `bun`
link, then a rerun, shows the packages installed once and the files twice,
and a third run only starts the service. Moving `run`'s body into
`provision_cluster` meant the tests call exactly what the command calls,
with no test hook in the product.

The fake can't be Bun, so every tunnel to a node's API closes, and that's
where the tests stop. Readiness, the council and the demo need a real cluster,
which `scripts/release/qualify-ssh-setup.sh` builds on VMs.

Or that's where they're meant to stop. Once, on a busy laptop, the
step-by-step test that takes under a second sat for a full minute until
nextest killed it (#1608). `Ssh::tunnel` decides the forward is up when a
connection to its local port succeeds, and it checks that while `ssh` is still
logging in. Anything else answering on that port passes the check. The test
picked its ports with `bind(0)`, which hands out a port from the ephemeral
range, exactly where the next outgoing connections on the host land, and
another process's listener there, or a connection that the kernel happened to
give that same source port (TCP's "simultaneous open" then connects a socket to
itself), answered for node 2. Setup took the stranger for Bun and waited out
its 60-second readiness deadline. A real operator can hit the same thing with
an old tunnel still holding the port. So now `tunnel` refuses a port something
already answers on before it starts `ssh`, a connection to itself doesn't
count, and the test takes its ports from below every ephemeral range, with a
30-second limit per node that names the node if it ever hangs again.

Setup reaches each machine's API through SSH tunnels, which close when it
finishes. After that `relish` talks to port 9117 on the first machine directly,
and a firewall in between used to get you `bun agent not reachable at
localhost:9117 (is it running?)`, about a host you never named and a Bun that
was running fine. Worse, a firewall that drops packets makes the connection time
out, and a timeout read as "the operation may still be running". Now a
connection that never opened is always "unreachable", it gives up after ten
seconds instead of the operating system's minute or more, and on a cluster
`relish setup --ssh` built, the error carries the fix. Setup admitted the
address it saw you connect from, so the message names it, with the `ufw`
command for the first machine, and then the tunnel: an explicit endpoint skips
the saved context's credentials, so it prints the CA and token exports as well.
Setup prints the same advice as its last line when its own check finds the API
out of reach.

That still left one message for four different problems. A typo in the host
name, a stopped Bun, an `https://` endpoint without `--ca-cert` and a firewall
all printed the same `localhost:9117 (is it running?)`, and only the firewall
got the setup hint. An agent reading that from a shell does what it says: it
checks whether Bun runs, finds it does, and is stuck. So `AgentUnreachable`
grew two fields (#1567), the endpoint relish actually dialled and an
`UnreachableCause`: `NameResolution`, `Refused`, `Tls`, `TimedOut`, or `Other`
with the network stack's own words. (0.2.7 splits a certificate relish doesn't
trust out of `Tls` as `UntrustedCertificate`, so `relish agent` can report it
as `tls_untrusted`; see chapter 19.) Each cause's message ends with its fix, and
the setup hint now shows only for a refusal or a timeout, where a firewall is
the likely story.

Getting the cause out of a `reqwest::Error` means walking its chain.
`std::error::Error` has a `source()` method that returns the error underneath,
so a loop follows it down, and `downcast_ref::<T>()` asks each link "are you a
`T`?", the way a type switch does in Go. The catch is `std::io::Error`. When it
wraps another error, its `source()` skips the wrapped error and returns *that*
error's source, and hyper wraps rustls's certificate error in one `io::Error`
inside another. The first version walked `source()` and called a perfectly
diagnosable `UnknownIssuer` "other". The test that served a certificate from a
private CA caught it, and `io_cause` now looks inside each `io::Error` with
`get_ref()` itself. DNS failures have no public type to match, so for those we
fall back to the text hyper uses, `dns error`, and a test that dials a
`.invalid` name (reserved by RFC 6761, so it never resolves) keeps that honest.

The first eight-machine run on the Mac Studio stopped at the machine checks
with this, and nothing else: `Fix these and run the same command again:
miko@127.0.0.1:50812:`. Two of the disposable VMs had booted with
`systemd-logind` spinning, so `sshd` accepted the key and then dropped the
session when `pam_systemd` timed out, and `ssh` exited without a word. Our
error was `{target}: {stderr}`, so an empty stderr told the operator to fix
nothing in particular. Now a silent failure says how `ssh` exited and what to
try by hand (`ssh -p 50812 miko@127.0.0.1 true`). The spinning logind is the
guest's problem, not ours, so `qualify-ssh-setup.sh` checks each new VM's
logind for a busy loop, replaces it, and lists the repair in its record.

`hello` is also the first thing anyone sees of a new cluster in a browser, so
it now serves a small page with a burger and what to try next, instead of one
line of plain text. The page is `src/relish/quickstart/welcome.html`, which
`include_str!` compiles into `relish`, and it reaches the container as an
inline `config_file`, the same feature a user's own app would use. That's why
the setup probe can no longer compare the whole body: it looks for the page's
heading. A test also runs every command on the page through the real CLI,
because a welcome page that tells you to type something broken is worse than
none.

That guard only reads manifests we wrote by hand. `relish test` writes its own,
in code, and two of its generators still set `interval = 1` with `timeout = 2`.
Three 0.2.1 soaks (candidates 3 and 4, and the run that reproduced them) each
recorded a failed chaos scenario that died at apply in 200 milliseconds. The harness kept the last three lines of the JSON
report, which were closing brackets, so the reason sat unread in the evidence
directory. A spec generated at run time is still a spec the API judges. Now
each module that builds one has a unit test that renders it and runs
`validate_intrinsic`: the `TestContext` helpers, the chaos workload, the bench
suites and the volume and firewall fixtures. The soak records each failing
case's reason instead of the tail of the file.

Finally, a milestone checkbox needs a scope. The cluster upgrade coordinator
already checks gossip rejoin; the replacement process's local boot-marker check
still has a separate gap. Calling all upgrade verification either finished or
missing hides useful information. We now keep completed milestones and explicit
residual tasks side by side in the [roadmap](../roadmap.md).

Portable tests and controlled servers let us force awkward orderings quickly.
They don't establish that three independent Linux nodes survive the complete
catalogue. That still needs a real-node execution record, including profiles,
prerequisites, unknown results and proof that owned workloads and faults were
removed. The laptop smoke run is valuable evidence for setup. It doesn't close
that wider gate.

### Absent is not zero

The audit's findings kept rhyming, so here they are in one place. Each is a case of an *absent* observation being read as a *particular* one.

- **A missing measurement.** A baseline with network throughput compared against a run without it used to print PASS, because only the common metrics were compared. A metric missing from today's run now fails the comparison.
- **A missing exit code.** The job probe accepted `None` as success alongside `Some(0)`. `None` means the API had no exit status to report, which proves nothing. It now requires `exit_code == Some(0)`.
- **A missing voter list.** When the council endpoint failed, `relish wtf` fell back on gossip role flags and could compute "zero of zero members, quorum lost". Unavailable membership is now unknown, and no quorum arithmetic runs on it.
- **A string that happens to match.** A `403` whose body mentioned "no eligible nodes" passed the capacity benchmark. The scheduler's refusal is now a typed `ScheduleError` with a JSON `code`, and the benchmark matches the `NoEligibleNodes` variant for the exact app it submitted. Trace had the same bug in another form: it searched nslookup's output for the VIP as text, so a resolver address containing those digits passed. It now parses `IpAddr` values and compares them.
- **A guessed address.** The harness built node URLs by pairing each gossip IP with the entry node's API port, and found Pickle by assuming port 5050. On a laptop with three nodes on three ports, that contacted the same process three times and called it a healthy cluster. Membership now carries each node's advertised `api_address`, and capabilities publish a `ServiceEndpoints` struct whose fields are `Option<String>`: `None` means "no listener declared", never "try the default". Bun also binds its API socket before it starts clustering, so asking for port zero advertises the port the kernel actually chose rather than a zero.

Several failures were in the harness rather than the product, and they're worth a sentence each. A fixture that released a port and then started Bun on it lost the port to another test, and its readiness probe cheerfully connected to *that* listener; fixtures now wait for Bun's own announcement of the address it bound. The cluster-upgrade job failed because the debug `bun` binary outgrew Pickle's 512 MiB upload limit; the harness now strips debug symbols from its copy. A nextest "leaked handle" warning turned out to be a runner bug on macOS, fixed upstream, so we pinned the fixed release and made leaks fail the gate instead of raising the timeout. And a few async tasks were doing blocking filesystem work, sweeping directories and hashing a stored Bun binary on a Tokio worker thread; that work now runs through `spawn_blocking`, and the one inventory read with no deadline got the same five-second bound as the others.

One gap we closed by adding a test rather than fixing code. An app exits, Bun starts its replacement, then dies before saving the replacement's adoption record. Our physical interruption tests covered first deployments and explicit retries, but not this automatic restart. A test-only Linux interposer now pauses the adoption record's `fsync` at exactly that point and kills the real Bun process. Recovery must retire the unrecorded process before reporting ready. The existing code passed. Now it's a claim someone can check.

### A test has to be able to fail

The testing assessment after 0.1.0 found three pieces of evidence that couldn't say no.

The cgroup v2 detector's test called the detector on Linux and threw the answer away (`let _ = result;`). It proved the function didn't panic. It would have passed if the detector said "v1" on a v2 host, or "v2" on a host with no cgroups at all. The fix is a small filesystem boundary: `check_cgroup_v2` now just passes `/sys/fs/cgroup` to `check_cgroup_v2_at(root: &Path)`, and three tests hand it fake mount trees in a temporary directory, one with `cgroup.controllers` (v2), one with a per-controller directory and no controllers file (v1), and one that doesn't exist. The host test still runs, and now it asserts: every Linux host that runs the suite is provisioned with v2, so a failure there is a real finding. How do we know the new tests can fail? We broke the detector on purpose, dropping the controllers check, and watched the v1 test go red.

A checkpoint-capacity fixture has a different trap: it can spend most of its watchdog rewriting an ever larger inventory before reaching the boundary it wants to test. The batch fixture still submits real HTTP requests, waits for real completed jobs, reaches the actual 16 MiB checkpoint limit and retries an admitted execution before and after restart. Its valid image specifications now approach the API's 2 MiB request limit, so fewer whole-inventory writes reach that same capacity. An independent serialized-size assertion keeps every request within the production limit. We retain the hosted timeout separately; a shorter local run doesn't establish its complete cause.

The node-pressure acceptance test was `#[ignore]`d (good) but, when selected without `RELIABURGER_NODE_PRESSURE_TESTS=1`, printed "skipped" and returned. Nextest has no idea what "skipped" means in a test's stderr. It saw a function return and reported a pass. Selecting an ignored test is a request to run it, so a missing prerequisite is now an `assert_eq!` failure with a message saying which variable to set. The one pattern we left alone is the subprocess fixture: a test that exists only to be re-executed by its parent (its `#[ignore]` reason says so) still returns when the parent didn't start it, because `make test-linux` selects whole binaries and would otherwise fail on every fixture.

The third was the V02 loop summary, the script that turns hours of stress loops into a verdict. It wrote `Verdict: **FAIL**` and exited 0. It counted a JUnit `<skipped/>` as a run. And its combined mode summarised whichever lanes happened to upload a file, so a lane that never ran simply left the table, and the denominator shrank to fit. Now every row carries a status (pass, fail, skip or incomplete) and the commit it belongs to. A test with fewer runs than its loop's iterations is incomplete. The combined record is checked against `scripts/release/v02-loop-lanes.json`, the list of lanes the workflow runs, and a unit test keeps that list in step with the workflow matrix. A missing lane, a missing test, a stray lane or a record from another commit fails the summary, and the exit status finally says the same thing as the text.

### Who runs the ignored tests?

The same assessment asked a question we couldn't answer: for each `#[ignore]`d test, who runs it? Most reasons said what a test needed ("requires Linux root and `RELIABURGER_EBPF_TESTS=1`") and left the rest to whoever read the Makefile. One said only "requires crane on PATH; run with --run-ignored=only". Nothing in CI installed `crane`. The test that proves a real registry client can log in, push and pull over TLS had never run outside a laptop.

Every Make gate passes `--no-tests=fail`, so we felt covered. We weren't. That flag proves a filter matched *something*. Rename `runc_starts_a_container` to `starts_a_container` and the `test(/runc_/)` filter quietly stops selecting it, while the other matches keep the gate green.

The fix has two halves, both in `scripts/ci/ignored_owners.py`. The first reads every `#[ignore = "..."]` in the tree and insists the reason names an owner that exists: `make <gate>` for a Makefile target that runs ignored tests, a `scripts/` path, `subprocess fixture` (and then something else in the file has to start it), or an issue number for deferred work. `make check-ignored` runs it, and so does `make ci`. Fixing the reasons found three root-only volume and image tests that no gate selected at all, plus the `crane` test, which now has `make test-standard-clients` and a step in the acceptance job that installs a pinned, checksummed `crane`.

The second half catches the rename by binding each exact binary and full test
name to its owner. JUnit is useful, but a case appearing in an old or failed run
isn't enough. The final `ignored-test evidence` job now requires the successful
current owner envelope: discovery, completion, command status and input hashes.
A case absent from its owner's selected completion fails the run. Gates CI can't
run (Apple silicon, an NVIDIA GPU, a real S3 bucket, a VM we can reboot) retain
their manual policy; a portable fixture can't supply their result.

That needed the reports first. Every nextest run under the `ci` profile writes the same `target/nextest/ci/junit.xml`, so the acceptance job, which runs three suites in a row, uploaded only the last one (when it uploaded anything: only the portable and privileged Linux jobs did). `scripts/ci/keep-junit.sh` now runs after each suite. It *moves* the report to `target/junit/<suite>.xml` and writes the command, commit, run and host beside it. Moving matters: if a later suite dies before nextest writes anything, a copy would leave the earlier report in place to be passed off as the later one's. Instead the keep step fails, because the suite produced no evidence.

The script that picks which jobs a pull request runs got its own fixtures too, small Git repositories built in a temporary directory. The first one we wrote found a bug. `git diff --name-only` follows renames and lists only the destination, so moving a source file into `docs/` looked like a documentation-only change and skipped every Rust job. It now passes `--no-renames`. Another fixture covers a stacked pull request that GitHub retargets to `main` when the branch under it merges. GitHub reports that as an `edited` event, which `ci.yml` didn't listen to, so the heavy suites waited for the next push. A separate `ci-retarget.yml` now listens for `edited`, runs only when the base changed, and calls the whole of CI. Why not add `edited` to `ci.yml` itself? Because a title edit would start a run whose skipped jobs land on the same commit as the real results.

And `make ci-full` is gone. It ran formatting, lint, the portable tests and the benchmarks, which is *fewer* checks than `make ci` (no doctests) and none of the privileged, cluster or upgrade suites its name promised. `make ci-bench` runs `make ci` and then the benchmarks, and a test checks that `make -n ci-bench` contains every command of `make -n ci`.

### The command is part of the result

Imagine coverage runs every required assertion successfully, then its report
command fails. The JUnit looks lovely. Coverage failed. We have to preserve both
observations, and the owner of the whole command supplies the verdict.

The finite [matrix](../testing/qualification-matrix.md) records the concrete
contract cases for the audit fixes and final lifecycle controls. Each row names
its binary, full test name and applicable owner. It retains overlaps as
references to one execution, including the strengthened default oracles. The
original ignored declarations stay visible; twenty exact legacy mappings let
the isolated OCI driver satisfy those particular Linux-owner cases. There is
no rule that says every similarly named test counts too.

Before a producer runs, the workflow knows which of its eleven owner gates the
current changes require. It captures the checkout, workflow run, attempt and host, then
keeps the successful producer outputs and their payload hashes. Aggregation
uses those trusted outputs to verify the reports. A late artifact can't invent
its own parent or decide that a missing job was optional. Archive users also
verify the successful current builder's archive and executable identity.

Our first version said "current" and meant "this attempt". That broke the
cheapest retry GitHub offers. When one job fails, "Re-run failed jobs" runs just
that job (and the jobs after it) as attempt 2. The jobs that passed aren't run
again, so their outputs and artifacts still say attempt 1. The evidence job,
re-run as attempt 2, compared every seal with its own attempt and refused the
set: "wrong current sealed owner". A re-run cluster job fared no better, because
the archive it downloaded was built in attempt 1. The only way through was a new
commit and another 40 to 60 minutes of CI.

What does the attempt actually protect? The commit and the run do the real work:
evidence from another commit or another run must never count. Within one run,
the trusted job outputs already decide which seal counts, and GitHub reports
each job's latest attempt. So a seal now keeps the attempt that produced it.
Aggregation accepts anything from attempt 1 up to its own, as long as the
commit, run and host match exactly and all the owners of one job agree on an
attempt. A later attempt, attempt 0 or a malformed one is still refused. An
archived suite takes its builder's attempt from the archive runtime file, which
the build job's digest already vouches for. The tests in
`scripts/ci/test_workflow_adapter.py` replay the exact re-run shape (macOS at
attempt 3, the rest at attempt 2) and the forgeries next to it: an earlier
attempt from another run, commit or host.

Coverage gets the same treatment. Its owner wraps the existing `make coverage`
recipe once, keeping the clean, instrumented nextest run, reports and unchanged
line floor. Discovery uses the instrumented run's actual selectors and
environment, not a fresh ordinary test run after coverage has ended. Both child
completion and the parent's later report/floor results belong to the record.
The optimised cron owner imports the production parser into a small independent
crate so numeric wraparound is exercised in an optimised build. Its two required
boundary cases don't replace the full imported selection.

### Leave the kitchen clean

In December 2026 the Studio's temporary directory held about 275,000 entries,
some 45 GB, and none of it was in use. A few weeks of `make ci`, the cluster
suites and the script tests had each left a little behind, and macOS never
empties `$TMPDIR` short of a reboot (#3039).

Rust's [`tempfile::TempDir`](https://docs.rs/tempfile/latest/tempfile/struct.TempDir.html)
deletes its directory in its `Drop` implementation, so a test that holds one
cleans up even when an assertion panics: unwinding runs the destructors of
everything on the stack. That's RAII again, and the leaks were all the ways
around it. `TempDir::keep()` consumes the guard and hands back a bare
`PathBuf`, which nothing deletes; production code does that on purpose, for
a staged transaction, and a test had copied it. The placement tests built
their nodes' data directories from `std::env::temp_dir()` and a port number,
cleared them before a node started and never after it stopped. One test made
its Raft directory *be* a `TempDir`, and the recovery lock that goes beside
the Raft directory went beside the `TempDir`, loose in `$TMPDIR`. On the
Python side, `tempfile.mkdtemp()` is the bare path too: the gym's tests
called it about a hundred times.

Two kinds of test needed more than a `TempDir`. A restart test stops a node
and starts it again on the same directory, so the directory has to outlive
the node, and the helpers that start nodes don't know when a test ends. And
a fixture that starts a task-array leader loop can't stop it: the loop keeps
writing after the test's body returns and its `TempDir` is gone, so the
directory comes back. But nextest runs every test in its own process, so the
end of the process is the end of the test. `tests/support/process_scratch.rs`
keeps one root per process in a `static`:

```rust
static ROOT: OnceLock<tempfile::TempDir> = OnceLock::new();

extern "C" fn remove_root() {
    if let Some(root) = ROOT.get() {
        let _ = std::fs::remove_dir_all(root.path());
    }
}

pub fn process_root() -> &'static Path {
    ROOT.get_or_init(|| {
        let registered = unsafe { libc::atexit(remove_root) };
        assert_eq!(registered, 0, "cannot register the scratch root's removal");
        tempfile::Builder::new().prefix("rb-scratch-").tempdir().unwrap()
    })
    .path()
}
```

Rust never runs a `static`'s destructor: a `static` lives for the whole
program, and there is no "after the program" for its `Drop` to run in. So
the `TempDir` alone would leak. [`OnceLock`](https://doc.rust-lang.org/std/sync/struct.OnceLock.html)
initialises the value on first use, from whichever thread gets there first,
and the C library's [`atexit`](https://man7.org/linux/man-pages/man3/atexit.3.html)
registers a function to run when the process calls `exit`, which the test
harness does after the test, passed or failed, once the async runtime and
its tasks are gone. `extern "C" fn` gives `remove_root` C's calling
convention, so C can call it, and the call to `atexit` is `unsafe` because
Rust can't check a foreign function's contract; the real code carries the
`// SAFETY:` comment that says why it holds. Only a timeout's `SIGKILL`
skips the removal. `process_scratch_dir()` hands out fresh directories
under that root.

Fixing the hundred-odd sites once wasn't enough: the next test would leak
again, and nobody would notice for weeks. So `make test`, `make test-doc`
and every script suite now run under `scripts/ci/tmp_leaks.py`, which gives
the command a fresh, private `$TMPDIR` and fails the run if anything is
left in it, listing what. A failed check still removes the directory, so a
leak costs a red run and nothing else. The few things that must be shared
between runs, such as the fixture scripts macOS assesses once, go to
`$RELIABURGER_SHARED_TMPDIR`, which the guard points at the real one. The
port leases that keep two agents' suites off each other's ports first went
there too, and that was a bug: the gated suites give each run a private
`$TMPDIR` without the guard, so two `make test-cluster` runs side by side
leased from two directories, handed out the same ports, and a node failed
to start with "Address already in use" (#3141). The leases now live in
`/tmp/reliaburger-test-ports-<uid>`, which no run redirects. It is the same shape as `make check-ignored`: a property every
test should have, checked by a script, so it stays true without anyone
remembering it. At first only the portable suites ran under it, because they
run on every change. But the gated suites leak in the same `$TMPDIR`, and
`make test-cluster` makes a data directory for every Bun it starts, so now
they run under it too: a leak in `make test-linux` fails `make test-linux`.

The guard's first days on the train found one leak that was the product's,
not a test's: a `.tmp*` directory holding nothing but `os-update.json`. The
OS slot's update task set its in-memory state to `Failed` and only then
wrote the state file on the blocking pool. A test that saw `Failed` returned,
its `TempDir` went, and the write still in flight recreated the directory,
since the atomic write makes its parent first. On a node the same gap meant
`/v1/version` could report a state the disk didn't hold yet. Now the task
writes the file under the state's lock and changes the in-memory state after,
as `begin` already did, and
`a_failed_update_is_saved_before_it_is_reported` polls without sleeping and
reads the file the moment the slot says `Failed`. It failed 10 of 10 before
the change.

Putting the guard on `make test-cluster` found a leak of the other kind, the
harness's own. The task-array suite's shared three-node cluster left
`common0/applied-placements.json`, `move-fence.json` and `raft.recovery-lock`
behind in most whole-binary runs, though every test passed and none leaked
when run alone (#3145). Each node's data directory is a `TempDir` declared
before the nodes. Rust drops a function's locals in the reverse of the order
they were declared, so the nodes go first and the directories right after,
the first node's first. Anything still writing into a directory then makes
`remove_dir_all` fail: it stops at its first error, and everything its walk
hadn't reached stays. The three files were only the first three the guard
prints; the whole of `common0` was still there.

Two kinds of task were still writing. Dropping a wired node only cancelled
its shutdown token and waited for some of its tasks. Its placement
reconciler, whose handle it kept apart from the rest, could be halfway
through a pass that rewrites the move fence and the placement checkpoint,
and the council's stop, which shuts Raft down and then writes the log's
committed pointer, starts only once the token is cancelled. So the fixture's
node got a destructor that stops it the way Bun stops:

```rust
impl Drop for WiredNode {
    fn drop(&mut self) {
        self.shutdown.cancel();
        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(async {
                // wait for the reconciler, aborting it only after a bound
                // ...
                self._runtime.council_stop.wait(COUNCIL_STOP_PATIENCE).await;
            })
        });
    }
}
```

`Drop` is Rust's destructor trait: its one method runs when the value goes
out of scope, before its fields are dropped in turn, so the node's other
tasks, which its `TestTasks` field waits for, stop right after. `drop` can't
be `async`, so it can't `.await`. `block_in_place` tells the Tokio runtime
that this worker thread is about to block, so it hands the thread's other
tasks to another worker, and `block_on` then drives the waits to the end on
the spot. That needs the multi-thread runtime, which every cluster test uses
anyway. `council_stop.wait` is the wait `src/bin/bun.rs` does before Bun
exits (#3017), so the test stops its nodes through the product's own path,
and because it is a destructor, every suite built on `start_wired_node` gets
it without a change.

That took the leak from two runs in two to one in twenty, and a guess
wasn't going to find the last one. A temporary check did: drop the nodes,
note the time, wait four seconds, then list every file under the data
directories modified after that time. One run of the cron bulk-cap test
showed a dozen new task-array directories appearing in `common0`'s
`TempDir` up to 300 ms after all three nodes had dropped. A node's array
work outlives the node by design. Its attempts carry on when Bun stops, so a
stop doesn't spend a task's retries (#1965), and its leader loop stops only
once the agent has, finishing the tick it is in and leaving the node syncs
that tick started still running. That is the same writer an earlier leak
had found in a library test (#3119), and the same remedy fits: the suite
keeps each node's task arrays under the test process's scratch root, which
`atexit` removes once the runtime and its tasks are gone. The suite then
passed 10 of 10 whole-binary runs under the guard.

Under the guard, `make test-linux` found two more kinds (#3151). Its root
suites start a real Bun, and a Bun running as root mounts a small tmpfs for
every workload's identity beneath its volumes directory. The test stops Bun
with `SIGKILL`, so nothing unmounts them, and `remove_dir_all` can't remove
a mount point. `TempDir`'s `Drop` ignores the error, because a destructor
has nowhere to return one, so the directory stayed, silently. The fixtures'
clean-ups now end with `clear_fixture_dir` from
`tests/support/fixture_dir.rs`, which reads `/proc/self/mountinfo`,
unmounts everything beneath the root, deepest first, and only then removes
it. The task-array executors' `ExecutorResidue`, which already released
their containers, network namespaces and cgroups on drop, clears their root
the same way, so a slow-pull test that panics leaves nothing either.

The other was the product's again. Each image build works in a `ScopedDir`
under `$TMPDIR/reliaburger-build`, and the `ScopedDir` removed its own
directory but never the shared `reliaburger-build` above it, so every node
that had built an image kept an empty directory there. Now the drop also
calls `std::fs::remove_dir` on the base. That call only removes an empty
directory, so it fails harmlessly while another build still works there,
and the last build to finish takes the base with it. A build starting at
that moment can find its base removed between making it and making its own
directory beneath it, so `ScopedDir::new` makes the path again when that
happens.

Two leaks got past the guard altogether, because they never touched its
directory. The first was the guard itself. An agent's tool that times out
ends `make` with `SIGTERM`, and Python's default for that signal is to die
on the spot, with no `finally` and no clean-up, so the run's whole
directory stayed in `/tmp`. Now `SIGTERM` and `SIGHUP` raise an exception,
as Ctrl-C's `SIGINT` already did, and the guard stops the suite and every
process below it before it removes the directory as usual. Stopping only
the command it started wasn't enough: nextest's test processes are that
command's children, and orphaned, they kept writing into the directory
being removed.
Nothing can catch `SIGKILL`, so each guard also holds an advisory lock
([`flock`](https://man7.org/linux/man-pages/man2/flock.2.html)) on a file
beside its directory for as long as it runs. The kernel drops the lock when
the process dies, however it dies, so the next guard can tell a dead one's
directory from a live one's: if it can take the lock, nobody holds it. The
suite inherits the locked file descriptor, and a lock taken with `flock`
belongs to the open file, not to one process, so it stays held while any
process from the run still has the file open. A guard killed on its own,
its suite still running, doesn't have its directory deleted from under the
live tests. It
removes only directories that carry such a lock file, never another tool's.

The second was the product's: the process owners' control sockets. A
socket's path has to fit in about a hundred bytes, so each owner listens in
`/tmp/rbp-<uid>-<nonce>`, not under the node's data directory or `$TMPDIR`.
The owner removed that directory when it retired, but not when it stopped
on an error, such as a record it couldn't write, and the Studio's `/tmp`
held 1,683 of them. The fix is RAII again: once the owner has bound its
socket it holds a small `BoundSocket` value, and its `Drop` removes the
socket and its directory, on every way out of the function, `?` included.

### Break the assertion's promise deliberately

A regression test needs a way to say no. Keep a small variant that changes the
behaviour under test, run the exact oracle and retain what failed. Then restore
the intended implementation and run it again. A compile error or unavailable
runtime is a failed setup, not an assertion catching the defect. Python models
can prove a report parser refuses stale or incomplete input. They can't prove
that a Rust child ran, a real OCI job finished or a coverage floor passed.

For publication, the awkward moment is often cancellation after the write has
started. A blocking writer can outlive the future that awaited it. Chapter 6's
pending owner keeps rows, immutable publication bytes and checkpoint identity
alive until acknowledgement is complete. The controls pause an actual writer
at an explicit boundary, cancel or fail the operation, then inspect query, retry
and reopen outcomes. A temporary directory or controlled object store is useful
for forcing that ordering. Physical interruption and real cloud durability
remain separate evidence.

The matrix also keeps the boundaries that names can hide. Smoker's three
cgroup-setting controls exercise temporary file I/O and restoration. Real node
pressure needs its actual owner. Apple Container needs a suitable macOS runtime;
a fake executable on a hosted runner doesn't provide it. The original seventeen
manual/subprocess classifications remain separate from CI authority.

### Keep unknown failures unknown

A startup fixture timed out before Bun's listener announcement, and its printed
log was empty. A later isolated diagnostic passed. We still don't know why the
original startup stalled. An empty readable log, a missing log and invalid UTF-8
were previously rendered alike; distinguishing those observations improves the
next diagnosis without proving this one's cause.

Retain the failed full run and its JUnit before a diagnostic overwrites the
runner's output path. Record the exact unchanged diagnostic separately, with
zero retries and the original deadlines. Bounded phase labels, actual child
observation and owned capture completion explain more than an arbitrary timeout
increase. They mustn't print tokens, security files or secret arguments. The
[dated qualification record](../qualification/2026-10-04-final-codebase-qualification.md)
leaves actual Rust, coverage, OCI and current CI results pending until their
matching execution records exist.

Build caches can retain empty directories after removing old reports. CI clears
only the generated execution-envelope directory after restoring each cache,
before its first owner starts. Owners still refuse reuse within the job. The
privileged storage owner keeps its reports private while running; an always-run
step returns that completed report directory to the runner before upload. This
changes file ownership without replacing the producer's exit status.

A Cargo subcommand executable can still require its subcommand token when
called directly. The coverage owner observes `cargo-llvm-cov llvm-cov --version`,
then binds that exact query to the pinned tool bytes. Manual-operation fixtures
also use the same controlled environment for subprocesses and direct Python
calls, so the host CI marker cannot silently change which refusal they test.

The pinned coverage tool also reorders its nextest arguments: it appends the
parsed profile after passthrough flags. The owner predicts that observed order
exactly, including the manifest and instrumented target directory. A recorded
command fixture checks the prediction; changing or omitting a selector still
fails before discovery or execution.

### The first launch belongs to the host

`managed_status_fails_for_missing_stopped_and_unreachable_nodes` runs
`relish local status` three times against a fake `limactl` and gives each run
15 seconds. Under parallel load on macOS it sometimes ran out of time before
`relish` had printed a byte, and the fake Lima had never been called. Alone it
passed. The register said "cause unconfirmed" for a week, which was honest
([#573](https://github.com/reliaburger/reliaburger/issues/573)).

The cause turned out to be outside our code. On macOS the first `exec` of a
newly written executable waits while `syspolicyd` assesses it. Your terminal
probably has the Developer Tools permission, which skips the check, so you'll
never see it there. A CI runner or an agent's shell has no such exemption. We
reproduced that context with a short C launcher that starts the test through
`posix_spawn` with `responsibility_spawnattrs_setdisclaim`, the call that makes
the child responsible for itself. Two details matter. The wait happens in the
child after `posix_spawn` has already returned, so it counts against whatever
deadline the test set. And the host assesses one file at a time: a freshly
linked 490 MB debug `relish` took 4 to 8 seconds alone, and with two other fresh
binaries starting at the same moment the first status run failed its deadline
15 times in 20.

The test also wrote a new `limactl` script for each of its three runs, so each
run queued once more. Now it writes the script once and hard-links it into each
run's directory. A hard link is a second name for the same file, which the host
has already assessed; a copy would be a new file. Before any deadline starts,
`tests/support/first_launch.rs` launches `relish --version` and the script
together and waits for both, with its own 45-second bound that says what it was
waiting for. The 15 seconds now measure `relish`, which is what they were
written for.

The managed-status test wasn't alone. Six `relish local` lifecycle tests,
an owned-launch cancellation test and a handful of others all wrote a fake tool
of their own just before timing it
([#582](https://github.com/reliaburger/reliaburger/issues/582)). nextest runs
every test in a separate process, so "write it once" can't mean once per
process. Under the same launcher, with fresh binaries alongside, the six
lifecycle tests failed their five-second Lima deadline in every one of ten runs,
and the cancellation test missed its 15-second wrapper marker in nine.

So the helper keeps one copy of each distinct script for the whole machine.
`install_script(path, body)` names the copy after the SHA-256 of its body, puts
it in a directory only you can write, launches it once with an argument that
makes it exit straight away, and hard-links it to `path`. The fake `limactl`
used to have its log and state paths baked in, which made every test's body
different. Now it starts with `dir=${0%/*}`: the shell's `$0` is the name it was
started as, so `${0%/*}` (strip the shortest suffix matching `/*`) is the test's
own directory, and one body serves every test. The shared copy is read-only, and
the helper checks its bytes against the digest each time, so a test that wrote
through its link would fail loudly instead of changing everyone else's tool.

The helper remembers what it has launched in a process-wide set:

```rust
static LAUNCHED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
```

A Rust `static` is one value for the whole program, like a C global, but its
initialiser must be something the compiler can evaluate at build time: a
`const fn`. `Mutex::new` and `BTreeSet::new` are both `const fn`. `HashSet::new`
isn't, because it seeds its hasher with random keys when it runs, so the
compiler refuses it and suggests `LazyLock`. A sorted set needs no seed, and it
was the shorter fix. The mutex is `std::sync::Mutex`, held only for a lookup in
a synchronous helper and never across an `.await`.

That still left one launch per machine, and it wasn't enough. Six lifecycle
tests kept failing on a Mac that three agents shared
([#762](https://github.com/reliaburger/reliaburger/issues/762)), now with the
helper's own 45-second bound instead of Lima's five. The shared script's single
first launch was stuck in the queue. We timed a two-line script started one
second after a fresh copy of the 800 MB library test binary: it waited 5 to 32
seconds, and finished within 30 ms of the binary every time. With two copies at
load average 50 to 180 it waited 75 to 94 seconds. The queue is host-wide, so
another worktree's build being launched is enough. No bound we'd want to keep
covers that.

So the lifecycle fake doesn't get launched at all. The same script run as
`/bin/sh limactl.sh` took 0.02 seconds in those rounds, because the only thing
`exec`'d is `/bin/sh`, which is part of the system and never assessed. The shell
reads the script as data. `Lima` gained a test-only constructor that does this:

```rust
#[cfg(test)]
pub(crate) fn shell_script(script: PathBuf, timeout: Duration) -> Self {
    Self {
        script: Some(script),
        ..Self::new(PathBuf::from("/bin/sh"), timeout)
    }
}
```

`..Self::new(...)` is the struct update syntax from Chapter 1: every field not
named comes from a normal `Lima` for `/bin/sh`. `run` passes `script` as the
first argument when it's set, and production never sets it. `$0` is now the
script's path rather than a link's, so `${0%/*}` still finds the test's
directory, and the file doesn't even need its execute bit. A unit test writes
it with mode 0644 to prove that.

The loop that proved it turned up two neighbours with the same problem. The VM
runner's fake `limactl` moved to `shell_script` too, which dropped its own
warm-up helper. The provisioning tests put stub `apt-get`, `systemctl`,
`dpkg-query` and `install` files on `PATH`. They're now Bash functions defined
ahead of the provision script (`apt-get() { echo "$*" >> "$APT_LOG"; }`), and a
function wins over anything on `PATH`, so nothing new is ever launched. Fixtures
whose caller can only take one executable path still use `install_script`.

`bun` itself waits in the same queue, and not only once per build. The process
owner tests start `bun __process-owner` and give it 15 seconds to record that
its workload is running. On a Mac at load average 300 to 440, where sibling
agents were linking binaries of their own, the test that checks the owner
reaps orphaned grandchildren failed 3 runs in 46 with "owner did not reach
running" ([#1134](https://github.com/reliaburger/reliaburger/issues/1134)). It
looked like the reaping loop had stalled, so we timed every step. The owner
went from its own `main` to a settled record in under a second. All the time
was before `main`: 6 to 13 seconds between `spawn` returning and `bun`'s first
line of code, with the process asleep on zero CPU while `syspolicyd` and
XProtect were busy. A second launch of the same file from the same test took
33 ms. Run directly from a shell, the test passed in under 3 seconds. Under
nextest, every new test process paid again, so `make test`'s warm-up can't
cover it. The reaping wasn't involved at all: on macOS there is no subreaper,
`launchd` adopts the orphans, and the test saw no zombies in any run. So
`Owner::start` now calls `first_launch` on `bun --version` before it starts
the owner, and the 15 seconds go back to timing the owner.

One test fixed is one test. How many others start `bun` or `relish` under a
deadline that includes the launch
([#1149](https://github.com/reliaburger/reliaburger/issues/1149))? We went
looking, and the answer was most of the black-box suite. Every Bun the shared
fixture starts gets 30 seconds to listen. `relish` gets 30 seconds to reach
it. Every command, role and process the owned runtimes start has a `bun`
owner with 15 seconds to answer. To make it fail on demand, we replaced
`bun`, `relish` and `testapp` with fresh copies of themselves before each
round, which makes each one a new file to assess, and ran thirteen exposed
tests under nextest. Three loops kept the assessment queue busy with fresh
copies of an 840 MB test binary. In three rounds of four, both
`owned_commands` tests we picked failed at exactly their 15-second bound.

The fix lives where the deadlines do. `bun_process.rs` gained
`first_launch_binaries()`, which pays all three first launches at once, and
`BunProcess::spawn_runtime`, `wait_for_relish` and `wait_for_relish_output`
call it before their clocks start. That covers every test that goes through
the fixture, in the suite and in the separate `tests/*.rs` binaries. The
module includes `first_launch.rs` itself:

```rust
#[path = "first_launch.rs"]
mod first_launch;
```

`#[path]` on a module declared in a file (rather than inside an inline
`mod { }` block) is relative to that file's directory, so this finds the
sibling in `tests/support/` whichever binary includes `bun_process.rs`. The
suite used to declare `first_launch` itself as well, and Clippy refuses a
file loaded as two modules (`duplicate_mod`): each would be a separate module
with its own `static` set of launched paths. So the suite now writes
`use bun_process::first_launch;` instead, and `crate::first_launch` still
names the one copy. Tests that spawn `bun` or
`relish` themselves, or hand `bun` to the owned runtimes, call the helper
before their own deadline. No deadline changed, and the same thirteen tests
passed all eight rounds we ran under the same conditions. The PR lists every
test the audit found and what happened to each.

### What a test starts, it stops

In December 2026 a clean-up of a developer's laptop found three test
processes whose parent was PID 1, and two test apps they'd started, still
running up to two days after their test runs
([#3017](https://github.com/reliaburger/reliaburger/issues/3017)). One of
them ignored SIGTERM and took `kill -9`. Nobody had written down their
command lines, so we had to work out which tests could leave them.

The answer starts with a design decision from Chapter 1. Every process
workload runs under a `bun __process-owner`, which Bun double-forks so that
init becomes its parent. The owner outlives Bun on purpose: a Bun that
crashes or upgrades comes back and adopts the workload instead of
restarting it. Only Bun's own shutdown, on SIGTERM, tells the owners to
stop. So a test that kills Bun with SIGKILL, or a Bun that crashes, leaves
owners and workloads that nothing will ever stop. Both lead process groups
of their own, so they're out of reach of nextest too: when a test runs past
its `slow-timeout`, nextest kills the test's process group, and its leak
check only notices a child that still holds the test's stdout or stderr.
The owners write to their own files.

`BunProcess`, the fixture that runs a real Bun, had a `Drop` that sent
SIGTERM and waited. If Bun had already exited, it returned at once, and a
test that had killed Bun on purpose left its owners behind. A one-line
reproduction shows it: deploy a test app, `bun.child.kill()`, drop the
fixture, and the app is still serving. Now the `Drop` finishes with
`root_processes::stop_named` on the config's data directory. It finds
every process whose command line names that directory, which an owner's
`--directory` argument does, and sends each one SIGTERM. The order matters
here. An owner's SIGTERM handler kills its workload's whole process group
and retires; a SIGKILL of the owner would leave the workload running with
nobody to stop it, because it leads a group of its own. Only what is still
there after ten seconds gets SIGKILL, together with each owner's workload
group, which the function noted while the owner was still its parent.

The tests that run owners inside the test process (stop hooks, paused
workloads, owned commands) had the same hole: a test that failed before it
stopped its workload left it running. They now take their directory from
`root_processes::tempdir()`, an `OwnedTempDir`:

```rust
pub struct OwnedTempDir {
    directory: tempfile::TempDir,
}

impl Drop for OwnedTempDir {
    fn drop(&mut self) {
        let killed = stop_named(self.directory.path(), PATIENCE);
        // ...
    }
}
```

Rust runs a struct's own `drop` first and then drops its fields, so the
processes stop before the `TempDir` field removes the directory they were
using. And because `Drop` runs while a failed assertion's panic unwinds, a
failing test cleans up exactly as a passing one does.

A `Drop` can't help a test that is killed, though, and that's the case
nextest's timeout produces. So `make test` ends with
`scripts/ci/leftover_processes.py`. It lists every process still running a
binary from the run's cargo target directory that started after the run
began, and gives them ten seconds to finish on their own.

Which of those may it kill? The first version killed them all, and a review
caught the problem: "from this target directory, started during the run"
also describes a `target/debug/bun` the developer started by hand to try
something, or a `make test-cluster` running beside the suite in the same
checkout. Both would have taken SIGTERM, then SIGKILL, and failed `make test`
for good measure. The check needs proof that a process is the run's. Being a
descendant of nextest would be proof, but it can't be seen afterwards: a
leftover's parent died with its test, and init adopted it. So `make test`
gives the suite a temporary directory of its own, `TMPDIR=/tmp/rbt.XXXXXX`
(short, because an owner's Unix socket lives under it and macOS caps socket
paths at 104 bytes). Every `tempfile` a test makes lands under it, and with it
every test Bun's config and data directory, which Bun's and its owners'
command lines name. The check stops, and fails on, only the processes whose
command line names that directory. Anything else it reports and leaves
alone.

The SIGTERM that was ignored has several candidates, and we couldn't tell
which one it was. A workload that Smoker's `pause` fault stopped with
SIGSTOP doesn't act on SIGTERM until it runs again, and only SIGKILL
reaches it; the paused-workload tests make exactly that. Several tests run
workloads that `trap '' TERM` on purpose, to test the kill that follows a
grace. And Bun itself had a gap. Tokio installs its SIGTERM handler for good,
so after the first SIGTERM every later one is swallowed. After the agent
stopped, `main` dropped the runtime, and dropping a tokio `Runtime` waits
for every `spawn_blocking` closure to return, however long that takes. One
wedged closure, a read that never ends or a disk that stopped answering,
would have kept a Bun that had said `shutdown complete` running for good.
`main` now calls `runtime_threads::shut_down`, which uses tokio's
`Runtime::shutdown_timeout` with ten seconds of patience and logs when it
had to leave work behind. Unlike `drop`, which every type has,
`shutdown_timeout` takes the runtime by value (`self`, not `&self`), so the
compiler guarantees nothing touches the runtime after it.

A bound on the teardown is also a bound on everything still running in it,
and the review found one thing that mustn't be cut off. On a clean stop the
council writes Raft's committed pointer, the mark `relish council recover`
replays up to (#2437). That write ran in a task the cluster runtime spawned
when shutdown was cancelled, and nothing waited for it: if it hadn't
finished, it finished during the runtime's teardown, or, now, didn't. On a
slow eMMC, where one fsync can take seconds, ten seconds isn't a promise.
Nothing gets corrupted when the write is lost. The next recovery just
replays one batch short, which is exactly the loss #2437 was written to
prevent.

So the spawned task's `JoinHandle` now comes back to Bun, wrapped in a
`CouncilStop` on the `ClusterRuntime`, and `run_agent` waits for it before
it returns, beside the rollup store's final flush:

```rust
pub struct CouncilStop(Option<tokio::task::JoinHandle<()>>);

impl CouncilStop {
    pub async fn wait(&mut self, patience: Duration) -> bool {
        let Some(stop) = &mut self.0 else {
            return true;
        };
        if tokio::time::timeout(patience, stop).await.is_err() {
            return false;
        }
        self.0 = None;
        true
    }
}
```

`timeout` takes the future by value, and passing `stop`, a `&mut
JoinHandle`, works because a mutable reference to a future is a future too.
When the timeout wins, only the reference is dropped, and the task keeps
running. The `Option` is there because polling a `JoinHandle` again after
it has finished panics, so a finished one is taken out. The task itself
shuts Raft down, which ends openraft's core and replication tasks, the
holders of the log store's handles, and then writes the pointer through the
store's `CommittedFlusher`. The test gives the store a slow pointer write (a
`#[cfg(test)]` hook that sleeps two seconds before the commit), waits for
the stop, then shuts the runtime down with 100 ms of patience, as `main`
would, and reopens the log. Without the wait, the reopen fails because the
slow write still holds the file; with it, the pointer names the log's last
entry. The wait has a bound of its own, twenty seconds, so the ten-second
teardown is left only with work that is genuinely wedged.

The first version checked only `make test`. But the leak report didn't say
which suite the orphans came from, and the gated suites start far more
processes than the portable one: `make test-cluster` runs whole clusters of
Buns, and `make test-linux` runs owners for runc containers. So every gated
target that starts processes now runs the same way. Make's recursive
variables made that one line per target. A variable defined with `=` is
expanded where it's used, not where it's defined, so `$@`, the name of the
target being built, means `test-cluster` inside `make test-cluster` and
`test` inside `make test`:

```make
RUN_STARTED = mkdir -p "$(TARGET_DIR)" && date +%s > "$(TARGET_DIR)/test-run-$@-started"
TMP_GUARD_RUN = python3 scripts/ci/tmp_leaks.py ... --root-file "$(TARGET_DIR)/test-run-$@-tmpdir" --sticky --

test-cluster:
	$(RUN_STARTED)
	RELIABURGER_CLUSTER_TESTS=1 $(TMP_GUARD_RUN) $(NEXTEST) ... || { $(LEFTOVER_CHECK); exit 1; }
	$(LEFTOVER_CHECK)
```

Each target gets its own start time and its own `TMPDIR`, which the leak
guard makes and names in the file, so a `make test` and a `make test-cluster`
side by side in one checkout don't read each other's files. The environment
assignment goes before the guard, not after: the guard runs the rest of the
line as a command, and `RELIABURGER_CLUSTER_TESTS=1` isn't one.

`make test-linux` changes two of these settings for itself, with a
conditional on `MAKECMDGOALS`, the goals named on make's command line. Its
directory goes under `/var/tmp`, because Ubuntu 26.04's `/tmp` is a tmpfs,
with no block device for the disk-throttle test to throttle. And it exports
`CARGO_PROFILE_TEST_DEBUG=0`: with full debug info the lib tests' rustc took
about 15.5 GiB, more than a 16 GiB VM could give it. Passing that to nextest
alone isn't enough, since the recipe's `cargo test --no-run` prebuild would
still build with debug info, and nextest would then build everything again
without it. An exported variable reaches both. It also reaches CI's
contract gate, which compares the compiler settings nextest sees with the ones
it planned for and refused the first run that had the export, saying only
that the context "changed". The gate now reads the goal's block from the
`Makefile` and plans for what it exports, and a refusal names each setting
that differs with both values, so the next one is a one-line diagnosis.

That export had a second victim, and it took a timed-out CI step to find
it. CI's Ubuntu 24.04 privileged job runs `make test-rootless-runc` first,
then `make test-linux`, in one checkout and one target directory. Both
build the same tests. With the export in only one of them, the first built
everything with debug info and the second built it all again without: 17
minutes of compiling inside a 20-minute step, and the step died a few
minutes into its tests (#3171). Cargo keys its build cache on the profile,
so a different `debug` setting is a different build, and nothing warned. So
the export now covers both goals, and a test groups the `Makefile`'s
targets by their `cargo test --no-run` lines and fails when two that
prebuild alike would get different settings. The same timeout showed a
second gap: CI's nextest profile prints only failures, leaks and slow
tests, so the killed run left four lines and no timings. The contract gate
now runs its nextest with `--status-level=pass`, a line per finished test
with its time, written to the evidence log as each one ends.

The guard's
`--sticky` makes the directory sticky and world-writable, as `/tmp`
is, because `make test-linux` runs as root and its containers may run as
another user that still needs to reach a volume under it. A rule nobody
checks erodes, so a small Python test reads the `Makefile` and fails when a
target runs nextest without the check, unless it's on a short list of
targets that start no process at all: the lib-only GPU and S3 tests, the
fuzz bodies and the cron contract crate.
