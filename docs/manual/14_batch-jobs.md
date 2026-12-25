# Batch jobs

This lifecycle arrived in 0.2.0, which changed the control messages and the
durable state: a cluster made with an earlier release can't roll to it, so start
a fresh one (`operations` explains why). A council replicates
cluster definitions and runs; standalone Bun persists the same state in private
`job-state/jobs.json` before acknowledging admission.

## One lifecycle, several triggers

A definition stores reusable work and policies. A run captures its revision and
trigger identity. Tasks and attempts belong to that run. An ordinary job has one
task; arrays add indexes to the same placement, resource admission, runtime,
result, retry and cancellation machinery.

```toml
[job.migrate]
image = "database-tools:v1"
command = ["/migrate"]
run_before = ["app.api"]

[app.api]
image = "api:v2"

[job.cleanup]
image = "database-tools:v1"
command = ["/cleanup"]
schedule = "0 3 * * *"
```

`relish apply jobs.toml` records a durable deployment operation. Required
`run_before` jobs must have accepted successful outcomes before applications are
published. Hook dependencies name applications in this apply and namespace;
arbitrary task dependency graphs aren't supported. Ordinary jobs are admitted
when application publication succeeds. A disconnected client or a new leader
can resume the operation from the same accepted run identities.

Each `[job.<name>]` can set its run policy with the same field names that
manifests and the JSON API use:

```toml
[job.cleanup]
image = "database-tools:v1"
command = ["/cleanup"]
schedule = "0 3 * * *"
max_attempts = 2          # 1–10
task_timeout_secs = 1800  # 0–86400; 0 means no deadline
overlap = "allow"         # cron only: "forbid" (default) or "allow"
replay_unknown = true     # safe to repeat after a lost worker
```

Omitted fields keep the defaults. Ordinary TOML jobs get four attempts for
known failures and no deadline. Deployment hooks get one attempt, so a failed
migration isn't repeated automatically, and a 600-second deadline. `overlap`
needs a `schedule`, and a `run_before` hook refuses `replay_unknown = true`.
`relish lint` and `relish apply --dry-run` reject out-of-range values. Give
every job that might hang a `task_timeout_secs`: without one, a stuck cron job
runs for ever, and with `overlap = "forbid"` it also blocks every later
occurrence.

An uncertain attempt outcome becomes `Unknown`. Unless the job sets
`replay_unknown = true`, it retains ownership and prevents automatic replay,
even after worker restart or disappearance. A timed-out attempt counts as
uncertain too: Bun stops the command, but the work may have half happened, so
a job without `replay_unknown` waits for `relish batch replay` rather than
retrying. With `replay_unknown = true`, a timeout is an ordinary failed attempt.

An attempt can also fail before its command runs. If the spec is invalid or
unsupported on the node (an image reference that doesn't parse, a missing
binary, a runtime the node doesn't have), the task fails at once, without
retries. If the runtime, the host or a registry failed instead (an image pull,
a registry that answers 503, a runc call, network or capture setup), the
attempt is a launch failure: it retries with the usual backoff and counts
against `max_attempts`, like any other failed attempt. When Bun can't tell
which it is, it retries, because the command never ran. Either way the reason
is the failed task's output, so `relish batch logs ID --index N` shows it, and Bun
logs it on stderr with the batch ID, task index and attempt (at most 20 lines a
minute per run; the next line says how many it left out).

A stopping node starts no new attempts. Once Bun gets SIGTERM, it launches no
task it hadn't started and no retry still waiting out its backoff. Those tasks
end as not run, without using up their attempts. Their chunks aren't reported
to the leader as done, so the restarted node runs them again, with no
`relish batch replay` even under the default `replay_unknown = false`: the
ledger shows those tasks weren't running. A task keeps the attempts it had
already used, so `max_attempts` still bounds the total. A node that doesn't
come back is different: the leader can't read its ledger, so its chunks are
`Unknown` like any lost worker's. An attempt
already running carries on and isn't stopped. If Bun exits before it finishes,
the restart treats it like any other interrupted attempt: an `Unknown` outcome,
or a replay when the job sets `replay_unknown = true`. Before this, a task
whose first attempt failed during a stop spent its retries while the rest of
the cluster was shutting down too, and could fail for good (#1965).

A successful launch isn't evidence of successful work. Explicit bulk
submissions retain at-least-once replay, including a one-element array. This is
a retry policy on the common engine.

Cron schedules are in UTC. Registration starts with the next matching minute.
The leader atomically claims the occurrence and admits its run. Default overlap
is `forbid`; TOML jobs and JSON definitions can select `allow`. Both skip missed
minutes, with no catch-up queue. Skipped overlapping occurrences advance the
cursor too. Registration and observation cursors survive leader changes, result
pruning and clock rollback. A conservative definition with unknown ownership
skips new occurrences even when overlap is allowed. When every active-run slot
is taken, reserved headroom included, the occurrence is skipped rather than
lost: the cursor advances, the definition records `skipped: capacity` with the
minute and a running count, and the leader emits one `job-skipped` event.
An occurrence held back by an earlier run is recorded the same way, naming
that run: `skipped: run 33 still active` under `forbid`, or `skipped: run 33
has an unknown outcome` until you acknowledge it. The leader logs each skip
and emits a `job-skipped` event for it too, so a stuck run can't stop a
schedule unseen. `relish jobs` shows the latest skip beside the schedule.

The schedule dialect is the one Kubernetes CronJob uses:

- Five fields: minute, hour, day of month, month, day of week. Each takes `*`,
  a number, a list (`1,15`), a range (`1-5`) and a step (`*/15`, `0-30/10`).
- `N/step` repeats from N to the field's maximum: `5/15` in the minute field is
  minutes 5, 20, 35 and 50.
- Month names `JAN`–`DEC` and weekday names `SUN`–`SAT`, in any case. Sunday is
  0 or 7.
- When day of month and day of week are both restricted, either one matching
  fires the job: `0 0 1 * MON` runs on the 1st and on every Monday. A field that
  starts with `*`, such as `*/2`, counts as unrestricted for this rule, so
  `0 0 */2 * MON` runs on odd-numbered days that are also Mondays.
- The macros `@hourly`, `@daily` (or `@midnight`), `@weekly`, `@monthly` and
  `@yearly` (or `@annually`). `@reboot`, `@every` and time zones are refused.

```sh
relish jobs
relish jobs --definitions
relish --output json batch-status 42
relish batch cancel 42
relish stop cleanup
```

`jobs` shows bounded run summaries, backlog and accepted rates; `--definitions`
includes dormant schedules and revisions. Stop disables future occurrences and
cancels retained runs. Deleting a definition doesn't erase uncertain ownership.
Deployment inventory and cancellation use `/v1/deploys/operations` and
`POST /v1/deploys/operations/OPERATION_ID/cancel` (`relish cancel-deploy
OPERATION_ID`). Cancellation is durable; capacity and gates
remain held until workers positively retire their launches.

Inspect an `Unknown` summary's owner and grant digest before deciding to repeat
work:

```sh
relish batch replay 42 --node worker-2 --grant-digest DIGEST --acknowledge-side-effects
```

Replay acknowledges that external effects may happen again. The digest identifies
those exact unknown grants; repeating an old acknowledgement can't authorise a
later unknown attempt. The cluster service principal cannot make this decision.

Singleton status and logs use `run-ID`, a stable identifier independent of the
worker's reusable runtime slot. `relish apps --instances` reports a live singleton's PID;
indexed batches stay in summary views. Select `--instance run-ID` when several
retained runs share a logical name. Live logs follow the owning worker and
completed singleton output remains bounded by the task-output retention policy.
A singleton reports its outcome once its task exits, whatever its log stream
does: the stream gets five seconds after the attempt ends to forward its last
lines, then the attempt stops it. The run's captured output is complete either
way.
Apps, reusable job definitions and retained job runs cannot share the same name
and namespace across workload kinds. Delete the definition and wait for its run
receipts to be pruned before reusing that identity for an app.

## Submit compact work

A task array is a template and a count. The cluster assigns chunks to eligible
nodes; each node starts tasks as CPU and memory become available. A chunk of
1,000 tasks does not reserve 1,000 simultaneous executions. Fast verified
completions can raise queued lookahead to sixteen chunks to bridge control-report
rounds. This changes queued ownership, not running concurrency or per-command
resource admission. More granted work may require reconciliation or acknowledged
replay after worker loss. Lookahead learns from roughly the last 4,096
completions; arrays without samples, with slow recent work, or with more than
one in sixteen recent tasks over 16 seconds keep the small window, and so do
runs without automatic replay of unknown outcomes. Near the end of an array no
node takes more than its share of the remaining chunks, weighted by how many
tasks it can run at once and counting the chunks it already holds. Applications and
batch attempts share the same node resource accounting. Existing app commitments
remain reserved while an app starts, runs or retires.

For an image in the cluster's registry:

```sh
relish run --batch render --count 10000 --image renderer:v1 --cpu 250m-500m --memory 256Mi-512Mi -- /renderer --frame {index}
```

A host command, with `--exec` and no image, also needs each Linux node's
mount isolation turned off first; see "Host commands" below.

CPU and memory use the same request–limit syntax as apps. Requests govern local
packing; rootful Linux container and native process jobs enforce limits. Omitted values mean 1 CPU and
64 MiB, including the limits. A fresh `runc` job or template needs a memory
limit of at least 16 MiB, because `runc init` runs inside the container's cgroup
first; a smaller one is refused at submission. `shared-runc` tasks and
`process` jobs have no such floor. A profile that cannot run is shown as refused in
status. Images are bound to a digest at submission and must pass the cluster's Pickle
and upstream trust policies, including required cosign signatures.

Every name you submit is a job definition, and its runs are kept as receipts.
A definition with no schedule and no `run_before` hook is a one-off: it expires
in the same pruning step that drops its last run (see retention below). A
daily `relish run --batch render-$DATE` therefore keeps working indefinitely.
Schedules and deployment hooks stay until you stop or delete them. Disabling a
schedule turns its definition into a one-off. Each namespace holds at most 64
definitions and the cluster 1,024; the refusal names the namespace and the cap.

`--count` defaults to one. Add `--schedule "0 3 * * *"` to register an array
schedule without an immediate run. Every task receives `RELIABURGER_TASK_INDEX`, `RELIABURGER_TASK_COUNT`, `RELIABURGER_BATCH_ID` and `RELIABURGER_TASK_ATTEMPT`.
Its identity is the array ID and index; retries keep that identity. The job image and command apply to
all indexes; build separate profiles when resources or commands differ.

## Mix resource profiles

The homepage burger example contains real CPU and memory work in the same image
as the web service. After building and applying `burger/burger.toml`, submit
`burger/jobs.toml`:

```sh
relish --output json batch submit burger/jobs.toml
relish batch watch 1
relish batch results 2 --failed --limit 20
relish manual batch
```

Use the actual parent ID returned by submission in place of `1`. Watch shows
child array IDs; use the small profile's ID in place of `2` for task detail.
The example has 8 small tasks requesting 100m CPU and 32 MiB each, and
2 large tasks requesting 1 CPU and 128 MiB each, so it finishes in seconds. The node packs actual attempts
beside the web service, respecting both resource dimensions. Submission commits
all profiles atomically; cancelling the parent cancels all profiles.

A TOML manifest has `name`, `namespace` and `[[cohort]]` entries. Each cohort
has a unique DNS-label `name`, `count`, optional array policies and a `[cohort.template]`
job specification. There are at most 16 profiles and 16,777,216 total indexes
per submission. Names and namespaces are DNS labels; each template is at most
16 KiB. Use `relish batch submit burger/jobs.toml --dry-run` for local validation.
Each profile is one active run, so a manifest counts against the active-run
limits under [Execution and capacity limits](#execution-and-capacity-limits). Reduce chunk
size for expensive tasks and straggler tails; larger chunks amortise dispatch
and consensus overhead. Chunk size defaults to 1,024 and is capped at 65,536.
An array also has at most 65,536 chunks, so `count` divided by `chunk_size`
(rounded up) can't exceed it: a million tasks need a chunk size of at least
16, and a smaller one is refused.

## Observe summaries and inspect selected tasks

`relish batch watch ID` polls once per second. Status and the dashboard show
counts, backlog, retries, resource profiles and accepted success rates. Rates
count unique outcomes accepted by the cluster, rather than attempts started.
They begin as unknown and reset after leadership changes or stale samples
(the Mayo job counters below don't; each node keeps its own).
Accepted counts arrive when chunks are acknowledged, so a one-second rate can
alternate between zero and a burst. Use a sustained interval for capacity planning.
Duration histograms merge across workers; watch displays p50, p95 and p99 bucket
upper bounds for final attempts. They exclude queueing and earlier retries.
Retries come with their causes: non-zero exit, a signal (including the memory
limit's kill), a timeout, an unknown outcome, a launch failure, or "not recorded across a
restart" when a worker read an attempt count back from its ledger, which
keeps counts but not reasons. The causes always add up to the retry count,
and they're a handful of counters per run, never a log per task.
Each node's row also carries `start_lag_ms_counts`: how long pooled commands
(shared containers and host jobs) waited between the pool taking an attempt
and the command starting, in the same millisecond buckets. A single run's
summary reports `state_bytes`, the replicated state its chunk bookkeeping
occupies.
`relish --output json batch-status ID` returns the machine-readable summary.
`GET /v1/batch/summaries` lists retained parent summaries and standalone arrays,
filtered to the caller's scope. Views and metric labels do not enumerate tasks.

```sh
relish batch results 2 --index 42
relish batch results 2 --failed --limit 20 --after 4095
relish batch logs 2 --index 42
relish batch cancel 1
```

Result pages contain at most 1,000 rows, examine at most 4,096 indexes and
contact at most eight workers. A page can end earlier when tiny chunks span
more workers. An
empty failure page can still contain `next_after`: continue with that cursor.
Only the worker and grant whose completion was accepted can supply an outcome
or retained task output. Unreachable workers are explicit: `unreachable` lists every worker whose call failed and every recorded owner that no longer holds its results. Once a run has passed 4,096 accepted ranges the cluster stops recording which worker ran each chunk and asks every worker; one that never ran the array isn't listed, so a lost worker's tasks can then be missing without a name beside them. Singletons keep bounded successful output as
well as failure output; larger arrays discard successful output. Control reports keep exact failure counts and at most 256 index
ranges per chunk; indexed detail remains available beyond that preview.
Retained output keeps a bounded head and tail. Each chunk keeps the output
of its first 16 failed tasks; later failures keep their exit code and attempts
in the results, and `relish batch logs` says the output wasn't kept. Singleton live stdout/stderr also
uses ordinary log capture under its logical name, namespace and `run-ID` selector. Never interpret
missing detail as success. A missing or corrupt result index is an explicit
error; rebuilding it is worker recovery, rather than an unbounded page read.
Use the child array ID for results and logs.

Detail remains on the worker disk for one hour **after completion**. Each
namespace keeps its newest 20 finished submissions, and the cluster keeps 24
in all: when more finish, the namespace keeping the most loses its oldest
first, so a per-minute cron in one namespace can't push out another
namespace's runs. A finite batch (`relish batch FILE`) counts against the
namespace its jobs share; one whose jobs span several namespaces counts
against `default`. The leader checks every second and prunes expired runs with
one replicated write, whether or not anyone submits new work; workers then
delete the run's ledger, index and kept output on their next sync. For a mixed manifest,
the clock starts when its last profile finishes; profiles are pruned together.

The `jobs` line of `relish status` counts the runs that finished in the last
hour from what the cluster keeps, so a busy namespace can finish more than it
remembers. When a namespace has already dropped some of the last hour's runs,
the line says so: `20 or more succeeded in the last hour`.

A run's outcome outlives its detail: see [Job history](#job-history-metrics-and-events).
Permanent worker or disk loss can lose
individual results even when accepted aggregate counts remain replicated.
Export needed results before retention expires. Cancelling counts never-started and interrupted
tasks as not run, separately from terminal failures and drains active runtime owners before releasing
capacity. An abandoned attempt quarantines its capacity until startup recovery;
a dropped future cannot free an uncertain execution's request. Retries release
capacity during backoff.

## Job history, metrics and events

Did last night's cron job succeed? A run's detail goes after an hour, but its
outcome stays with its definition. Each definition remembers its last 10
finished runs: run ID, when it started and finished, how it ended, how many
tasks succeeded, failed or never ran, and the lowest failed task index, which
is where to start reading failure output:

```sh
relish jobs --definitions
```

```text
ops/nightly revision 2: 1 tasks, UTC schedule 0 3 * * *
  run 41 finished 2026-10-11 03:00 UTC: CompletedWithFailures, 0 succeeded, 1 failed; first failure: task 0
  run 40 finished 2026-10-10 03:00 UTC: Succeeded, 1 succeeded, 0 failed
```

The dashboard's job card shows a schedule's last five outcomes beside it.
History lives with the definition, so schedules and deployment hooks keep it
until you stop or delete them; a one-off definition and its history expire
with its last run. Manifest profiles have no definition and keep no history.

Every node exports Mayo series for the attempts it ran itself, so they survive
a leader change. Each carries only `namespace`, `definition` (the job or array
name), `profile` (a manifest's resource profile, `default` otherwise) and
`node`, never a task index or run ID. A node keeps at most 1,024 label sets.
A label set drops out of the samples 15 minutes after its last attempt ended,
and comes back with its old totals if the definition runs again, so a
finished array doesn't keep adding rows to the metrics store.

| Series | Meaning |
|--------|---------|
| `job_attempts_started_total` | Attempts started, retries included |
| `job_tasks_succeeded_total`, `job_tasks_failed_total` | Tasks that ended either way |
| `job_task_retries_total` | Extra attempts spent on retries |
| `job_tasks_running` | Attempts holding a slot now |
| `job_task_duration_ms_bucket{le}`, `job_task_duration_ms_count` | Final-attempt durations, cumulative buckets from 1 ms to 16,384 ms and `+Inf` |
| `job_cpu_percent`, `job_memory_bytes` | Usage of the running attempts, from their cgroups on Linux |

Counters start at zero when a node restarts, as Prometheus counters do.

The leader records one event per run, never one per task: `job-completed`
when every task succeeded, `job-failed` when any failed for good,
`job-cancelled`, and `job-unknown` when a node holding the run's work went
quiet and nobody knows whether its tasks ran. `job-failed` and `job-unknown`
also go to every alert destination (`[[alerts.destinations]]`) as a critical
`job_run_failed` or `job_run_unknown_outcome` alert, labelled with `job`,
`namespace` and `run`. A new leader doesn't announce runs that finished
before it took over, so a run finishing in the second before a leader change
can go unannounced; its outcome is still in the definition's history.

`relish top` lists running array tasks as one row per definition and profile
on each node, with the number of tasks in the PID column (`tasks:27`) and
their CPU and memory. A singleton run keeps its own `run-ID` row.

## Testing failure

Smoker's workload faults reach running attempts, so you can watch a job's
retry policy work before a real failure does it for you:

```sh
relish fault kill render --instance 41 --acknowledge
relish fault pause migrate --duration 2m --acknowledge
relish batch results 42 --failed --limit 20
```

A killed attempt behaves like a crash: a failed attempt that retries under
`max_attempts` in a reusable executor, and an `Unknown` outcome in a container
or process of its own, which runs again only with `replay_unknown = true` (or
after `relish batch replay`). A paused attempt meets its `task_timeout_secs`,
which is how you see a timeout become `Unknown` or a retry. `--instance`
takes a task index. Commands in a reusable executor
(`shared-runc`, or process jobs with Linux limits) take kill and pause only;
see `relish manual chaos` for what reaches one task and which rails apply.

## Execution and capacity limits

Every namespace shares the cluster, so no namespace may take all of it:

| Limit | Value | What happens past it |
|-------|-------|----------------------|
| Active runs, whole cluster | 128 | Nothing new starts until a run finishes |
| Reserved for cron fires and deployment jobs | 32 of the 128 | Arrays, batches, profiles and manual runs stop at 96 |
| Active arrays, batches, profiles and manual runs per namespace | 64 | Refused, naming the namespace and the cap |
| Job definitions per namespace | 64 | Refused; one-off definitions expire with their last run |
| Job definitions, whole cluster | 1,024 | Refused |
| Retained run receipts, whole cluster | 2,048 | Retention keeps it below this backstop |
| Runs and batch profiles held, running or finished, whole cluster | 2,048 | Refused until retention prunes finished ones; a batch keeps its finished jobs while any of them runs |
| Batches (`relish batch` and `relish batch submit`) held, whole cluster | 120 | Refused |
| Completed `relish apply` receipts kept | 20 | The oldest receipt is dropped |
| Finished submissions kept per namespace | 20 | The namespace's oldest detail is pruned |
| Finished submissions kept, whole cluster | 24 | The namespace keeping the most loses its oldest |
| Outcomes remembered per definition | 10 | The oldest outcome is dropped |
| Named jobs in one finite batch | 64 | Refused |
| Chunks in one array (`count` / `chunk_size`, rounded up) | 65,536 | Refused; raise the chunk size |

Cron fires and deployment hooks never compete with bulk work for their
headroom, so a tenant filling its arrays can't stop another tenant's nightly
job or block an apply. A cron fire refused even then is recorded as a skipped
occurrence (see above), not retried for the rest of the minute.

Namespace quotas cover jobs too. When the leader grants chunks, it charges
each attempt a chunk can start (no more than the node's slots for it) at the
template's CPU, memory and GPU requests, after the namespace's apps. If the
quota has no room, the run gets no more grants and its status says why:
`relish batch-status ID` shows `waiting for quota: …`, and the JSON summary has
`quota_blocked` and `quota_blocked_reason`. Running attempts are never
cancelled; grants resume as they finish. Jobs use what apps leave: an app that
fits its namespace quota is never displaced by that namespace's jobs. A chunk
costs up to one node's slots at once, so set `--concurrency` (per-node
concurrency) low enough for one node's share to fit the quota.

### Runs waiting for a node

The leader grants new chunks only to nodes the scheduler would place new app
replicas on. It withholds a node that isn't ready (a failing critical
subsystem, or `relish fault node-drain`), one whose egress enforcement is
degraded, a retired node, and a cordoned node, whoever cordoned it: an
operator, a bun upgrade, an OS rollout or a node-drain fault. A withheld node keeps running the chunks it already holds. When
every node that could run a run is withheld, the run waits in the queue
rather than failing, and starts by itself once one of them takes work again.

The run's status says which nodes it waits on and why:

```sh
relish batch-status 12
relish jobs
```

`relish batch-status` prints a line like `waiting for a node: every node that
could run it is withheld from new work: node-1 (not ready), node-2 (cordoned
by the bun upgrade)`, and `relish jobs` adds `| waiting: …` to the run's line.
The JSON summary has `withheld_reason` and `withheld_nodes`, a list of `node`
and `cause` (`not_ready`, `egress_degraded`, `retired`,
`cordoned_by_operator`, `cordoned_by_drain`, `cordoned_by_upgrade`,
`cordoned_by_os_rollout` or `cordoned_by_fault`); both are `null` and `[]`
otherwise. A node that
refused the run, such as a host array on a node with `mount_isolation`,
doesn't count: it couldn't run it anyway. A run waiting on its quota shows the
quota reason instead. `relish wtf` raises a `jobs-waiting-on-nodes` warning for
each waiting run. The leader names a cordoned node by its first reason; the
warning adds every reason the node is held for and who set each.

The leader works the reason out when you ask, from the readiness reports and
cordons it holds, and stores nothing. So the status and the run list
(`GET /v1/batch/{id}` and `GET /v1/batch/summaries`) go to the leader: a
follower forwards them, and answers 503 while there's no leader.

The leader syncs every node once a second and writes one Raft entry per tick
for all running arrays together, however many there are. A run's template goes
to each node once; later syncs carry only the node's chunks of it. It waits for the
nodes' answers for half a second at most. A node that's slow or hung (still in
gossip, but its API doesn't answer) delays only its own grants: the others are
planned from the answers that arrived, and the slow node's call carries over
into later ticks rather than being repeated. Its chunks stay with it until it
has been silent for 30 seconds, then go to other nodes at the next attempt, as
for a node that left. The same happens, after three ticks, to a node that keeps
reporting a finished chunk the leader can't accept (its counts don't add up);
the leader's log names the run, chunk, attempt, node and reason once, in a
line starting `bun: task array N: refused chunk`.

Small chunks spread across many nodes are safe for the replicated state. The
leader records which node and grant finished each chunk, and once that record
passes 4,096 ranges it keeps only the grant, which is enough to pick the right
result. An array of 65,536 one-task chunks on ten nodes stays under 60 KiB of
state. For a compacted chunk, `relish batch results` and `relish batch logs`
ask every node rather than the one that ran it, so a page contacts more
workers. Larger chunks still cost less dispatch per task.

Explicit bulk execution is at least once. Ordinary jobs and hooks use
acknowledged replay for unknown outcomes. A lost worker or a crash before a durable outcome
can rerun a task, so external effects need a stable business idempotency key.
Array ID and index identify a task within this cluster history; backup rollback
or a new cluster can reuse those IDs. Grant fencing prevents accepting an obsolete result; it cannot undo
an external effect. Submission timeouts have an uncertain outcome. `relish run
--batch`, `relish batch FILE` and `relish batch submit` print an idempotency key
on stderr before they send anything:

```text
idempotency key 3f9c…; if this submission times out, retry with --idempotency-key 3f9c…
```

Retry with that `--idempotency-key` and the cluster returns the runs it already
admitted rather than starting a second array. API clients send the same
`Idempotency-Key` header for array, manifest, finite group or apply admission;
the JSON definition endpoint uses `request_id`. A request without one is always
new work. Changed content under a retained identity is refused. Dedupe lasts
while that receipt is retained; a new request creates new identities.

Manifests, cohorts and JSON `tasks` objects refuse fields they don't know. A
typo such as `task_timeout = 30` or `max_attempt = 1` fails, including at
`relish batch submit --dry-run`, instead of silently falling back to the
defaults (three attempts and 600 seconds). Array templates refuse the TOML job
policy fields; set them beside the template. Workers repair an incomplete ledger tail before appending,
commit incremental outcomes in groups and acknowledge chunks only after
outcomes and their result index are durable. Standalone admission reserves sparse progress within its 64 MiB store before
accepting work. Storage failure cancels local work
and refuses further grants until the node is repaired and restarted.

While a run is active, a worker holds at most 50 bytes of disk per accepted
task: a 22-byte ledger record and a 24-byte result-index slot. A million tasks
measured about 47 bytes per task, about 45 MiB in all. Once the run finishes,
the worker compacts it into one 14-byte result per task and deletes the ledger
and index, so a finished run the cluster still lists holds at most 16 bytes per
task: a million tasks measured about 14, about 13.5 MiB (`make
bench-task-arrays` fails above either bound). `relish batch results` and
`relish batch logs` answer the same before and after. Kept failure output adds
at most 16 tasks' head and tail per chunk. All of it goes when the run retires. Task data,
together with the node's audit log, counts toward disk pressure: past a quarter of the filesystem, or with less
than 1 GiB free, a worker finishes the chunks it holds but advertises no
free slots, so it takes no new grants until retention frees space. The free
space is checked on every sync; the size of the task data and audit log is
measured every 30 seconds, so a worker can take up to that long to notice its
data passing a quarter of the disk.

After council disaster recovery advances the recovery epoch, workers with old
array directories stop their attempts and persist a refusal. Old results and
grant fences are preserved. Archive that worker data and re-enrol with fresh
worker data before resuming batch execution; a restart alone cannot clear the
refusal. Fresh workers can join the recovered epoch. Ordinary leader failover
within the same epoch continues to reconcile existing results.

Arrays containing multiple image tasks require the rootful Linux owned runtime.
Singletons use the configured owned container or process runtime, preserving its
supported limits. Explicit CPU/memory limits are refused when the process
backend lacks rootful Linux native executors, and on rootless image runtimes. Slots reuse cached image layers and bounded instance
identities; every attempt gets a fresh launch. Singleton container roots are
writable. Larger arrays use a read-only root, temporary scratch and a 1 MiB limit
per regular output or scratch file (`RLIMIT_FSIZE`).

### Host commands

**Before you run host commands on Linux, turn mount isolation off.** Linux
turns `[process_workloads] mount_isolation` on by default, including on nodes
`relish setup --ssh` installs, and no host workload runs under it yet: not an
array, not a single `[job]`, not an `exec` or `script` app (#714). A node with
it on refuses every host command it's given. Each node that should run host
jobs needs mount isolation off and the job's binary on its allowlist:

```toml
[process_workloads]
allowed_binaries = ["/usr/bin/printf"]
mount_isolation = false
```

Restart Bun after the change. With isolation off, host commands run
unisolated: they see the node's whole filesystem as Bun's user. If that's
more than you want to give them, leave mount isolation on and give the job
an image instead; image tasks run in containers and don't need either
setting.

On Linux, Bun's `auto` and `mixed` modes select the backend per workload.
Jobs select `runtime = "runc"` (the default), `runtime = "process"`, or
`runtime = "shared-runc"`. Process jobs use `exec` or `script` and refuse
`image`. Container jobs require `image` and refuse host `exec`/`script`.
`relish run` exposes the same choice with `--runtime`.

On Linux, `bun --runtime mixed` enables both owned backends. `--runtime auto`
can detect both when runc is available. Explicit `--runtime runc` is
container-only and refuses host jobs; `--runtime process` is host-only.
Host commands need the allowlist and `mount_isolation = false` shown
above. On rootful Linux, process batches (`relish run
--batch`) use native executors and enforce CPU/memory limits before execution.
Ordinary `[job]` host commands, and every host command on other platforms, use
the original owned process backend and refuse explicit limits. Containers and native jobs
keep separate execution capabilities.

Forget mount isolation and the cluster says so straight away. A standalone node refuses the
submission (`relish run`, `relish apply`, `POST /v1/jobs/runs`) with HTTP 422
and the reason. So does a cluster: every node advertises over gossip what
kinds of job it runs (host commands, containers, limits it can enforce,
`mount_isolation`, whether its `allowed_binaries` names anything), and the
leader refuses a run that every live node says it can't take, with HTTP 422
and a reason such as:

```text
no node can run job default/hello: host jobs don't run under
[process_workloads] mount_isolation yet (on by default on Linux); ...
```

The leader refuses only when it's sure. It checks the binary against each
node's `allowed_binaries` from that node's capability report; until a node
has reported, it only knows whether the allowlist names anything. If a node
hasn't advertised yet, or might allow the binary, the run is admitted, and
the leader fails it
within a sync or two once every node it can reach has refused it. A node that
stops answering (restarting, say) still holds the run open for the silence
timeout, 30 seconds by default, in case it's the one node that could run it. The same
happens when a node leaves or changes its configuration after admission.
`relish batch-status` and `relish jobs` then show `Failed`, every task not
run, and a `refused:` line quoting the nodes' reason; the JSON summary
carries it as `unrunnable_reason`. Either way the reason reads the same. The
rule catches any refusal that comes from a node's own configuration, such as
a container job on nodes without the rootful Linux runtime, or a binary
missing from every node's `allowed_binaries`. A run that only some nodes
refuse keeps going on the others.

For example, after allowing `/usr/bin/printf` on a process-enabled node:

```sh
relish run --runtime process --batch hello --count 1000 \
  --exec /usr/bin/printf -- 'task %s\n' '{index}'
```

Omitting `--runtime process` refuses the host command. A process job's default
profile reserves one CPU and 64 MiB beside applications. A native executor adds
10 millicores and 8 MiB for its helper and enforces that default command profile.
Explicit smaller requests can admit more short commands while keeping their
burst limits. Reservations remain charged while a compatible executor is idle;
it expires after a second and yields to waiting profiles. Native host jobs keep
host filesystem access and Bun's user. The raw VM baseline bypasses admission,
resource limits, durable ownership and task outcomes.

### Apps and jobs share each node

Jobs and applications draw on the same per-node execution budget. App
replicas, running task attempts and reusable executors each lease their CPU
and memory requests from it; a queued chunk, a retry waiting out its backoff
and an idle schedule hold nothing. Each node's state report carries what its
task attempts and executors hold, separately from its app requests, and the
leader counts both when it places an app replica. A node full of job work
looks full, so the replica goes to a node with room.

When no node has free room, apps come first. The leader places the replica on
the node with the most room after apps, and `relish agent explain` names the
decision `placement.jobs_yield_to_apps`. That node refuses the replica once and
holds a claim on the room for up to a minute: idle executors retire, busy ones
retire when their command ends, and no new attempt or executor starts into the
claimed room. Its placement reconciler retries every five seconds, and the
replica starts as soon as the room is free. Running attempts are never stopped.

A rolling or blue-green replacement gets the same treatment. When job work
holds the room for the next replacement, the node claims that one
replacement's request and the rollout waits, saying `waiting for job work on
this node to make room for ...`, instead of rolling back. It goes on as soon as
the room is free. If job work doesn't give it back within the minute, the
rollout rolls back as before, and its error ends `job work on this node did not
give back the room within 60s`. Cancelling the deploy drops the claim.

If job work can't free enough (other apps hold the room, or the claim lapses
after a minute), the agent reports the refusal and the leader moves the
replica to another node; that node won't claim for the same app again for five
minutes. A rollout that other apps leave no room for rolls back at once. The same report covers a replica that loses the race: jobs taking a
node's room between the leader placing it and the node starting it. Capacity a
job held returns to the budget only once its attempt has positively retired.


## Reusable containers

For short image commands, select `runtime = "shared-runc"` explicitly
in the job or profile template, or pass `--runtime shared-runc` to
`relish run --batch`. The default remains `runc`.
`examples/phase-8/container-shared-runc-array.toml` is a 1,000-task array on
reusable containers, with both forms in its header:

```sh
relish batch submit examples/phase-8/container-shared-runc-array.toml --dry-run
relish batch submit examples/phase-8/container-shared-runc-array.toml
```

```toml
[job.prepare-record]
image = "registry.example.com/dataset-tools@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
runtime = "shared-runc"
command = ["/usr/local/bin/prepare-record", "{index}"]
cpu = "100m-500m"
memory = "64Mi-256Mi"
```

Image admission still pins the image and verifies its trust policy. A worker
keeps at most 32 compatible containers. The compatibility key includes the
pinned image, namespace, live credentials and resource profile. Each container
runs one command at a time, as a separate process. Jobs, arrays, schedules and
hooks keep their common run identities, retries and durable results.
Once a container's retirement is proven, the worker deletes its runtime
journal, bundle and route files, and at startup it sweeps any an interrupted
retirement left behind, so executor metadata doesn't grow with every namespace
that ever ran a job.

The command is born in its task cgroup, with independent CPU, memory and
process limits.
It receives its own mount and IPC namespaces, empty environment before explicit
image/job variables, and fresh 16 MiB `/tmp` and `/dev/shm` filesystems. Its root
is read-only; regular files have a 1 MiB size limit. No command receives the
helper's control descriptors, delegation identity or capabilities. The verified PID-1 helper kills and reaps every descendant; Bun then proves
the task cgroup empty before another command can use the slot.

PID and network namespaces remain shared with the executor. Use fresh
containers when that stronger separation matters. Reuse does not keep your
Python interpreter, model or application process alive between commands.
Resident inference workers are a separate feature (#641).

An idle container retains its profile request plus 10 millicores and 24 MiB for
the helper: 8 MiB for the helper and 16 MiB for `runc init`, which runs in the
helper's cgroup before the helper starts. It yields to waiting requests and expires after one idle second.
A timeout, cancellation, lost policy or uncertain receipt retires the whole
container before its resources can be used again. Waiting for a compatible
slot or resource admission does not consume the command's attempt timeout;
cold preparation counts after the full profile is reserved. Cancellation and
the timeout interrupt cold preparation too: an attempt stuck behind a slow
image pull or a helper that never connects stops there, and the half-started
container is retired. The pull itself carries on in the background and warms
the image cache. If the caller disappears in the middle of a command, the idle
eviction loop retires its container and frees the slot and reservation without
a restart. Only a container whose task cgroup never empties (a command stuck in
an uninterruptible kernel wait) stays quarantined, holding its slot and
reservation, until it finally retires. Host execution,
rootless runtimes and GPU requests cannot select this mode. Kubernetes export
turns it into an ordinary Job, which starts a fresh Pod for every attempt, and
reports the reused container as unsupported: a Job cannot preserve this contract.

Summaries include `runtime` and `idle_executor_reservation`. The reservation is
per compatible executor profile, including its helper, rather than live node
usage. For `process`, it applies to rootful Linux native executors; fallback
process backends don't retain idle executors. The summary labels that scope.
Host jobs report `process`. On rootful Linux runc, memory-limited image jobs disable swap
in both fresh and reused execution. A job exceeding its RAM limit can be OOM-killed; it cannot silently
spill into swap and consume unaccounted disk I/O. Choose the memory range for
the actual working set, including model weights.

Each command's task cgroup allows 256 processes and threads (`pids.max`)
unless the job sets `pids`. Threads count, so give a JVM or another heavily
threaded command more:

```toml
[job.index-build]
image = "registry.example.com/indexer@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
runtime = "shared-runc"
command = ["/usr/bin/java", "-jar", "/opt/indexer.jar"]
memory = "512Mi-1Gi"
pids = 2048
```

`pids` takes 1 to 32768; 0, anything larger, and anything that isn't a whole
number are refused when the job is applied or submitted. The limit is part of
the executor profile, like CPU and memory, so jobs with different limits never
share a container. It doesn't reserve anything: processes aren't a scheduled
resource. A fresh `runc` job gets the limit as its container's `pids.max` when
it sets one, and no limit when it doesn't, the same as an omitted `cpu` or
`memory`. Host jobs need the native executor to enforce it; a node on the
fallback process backend refuses a host job that sets `pids`, as it refuses
CPU and memory ranges. Kubernetes export reports `pids` as unsupported: a Pod
spec has no process limit, only the kubelet's per-node `podPidsLimit`.

Some limits are fixed rather than derived from the profile. The helper's own
cgroup allows 16 processes, outside the command's limits. `/tmp` and
`/dev/shm` are 16 MiB tmpfs mounts, and regular files written anywhere are
capped at 1 MiB.

Reusable executors need Linux 5.8 or later, the same minimum as the rest of
the node. Bun checks the kernel the first time it is asked for an executor and
logs what it found. On an older kernel the pools are off: `shared-runc` jobs
fail with a reason, and host jobs use the original owned process backend,
which refuses explicit CPU and memory ranges and `pids`. A kernel without `cgroup.kill`
(before 5.14, such as Debian 11's 5.10) keeps its pools: retirement freezes the
task cgroup and kills each process in it instead. Native host executors also
need `CONFIG_PROC_CHILDREN`, which every mainstream distribution kernel
enables; without it host jobs take the fallback path too.

Compare accepted-success rates over the whole run and service
latency alongside launch rates; container reuse alone does not qualify the
100 million jobs/day target.

Authorised scripts and encrypted environment values use the common path. Workers
decrypt with live keys for the job's namespace. Decrypted configuration stays
execution-local; captured output uses normal scoped retention. Host jobs require the owned process runtime, an absolute
allowlisted binary (or `/bin/sh` for scripts) and disabled mount isolation.
Rootful Linux process jobs use bounded native executors and accept explicit
CPU/memory ranges and `pids`. Each fresh command is born inside its limited task cgroup;
helper overhead stays reserved while its executor is idle. Commands retain
Bun's user, privileges and host filesystem access: under a root Bun they run
as root with every capability, and nothing sets `no_new_privs`. Use trusted
allowlisted workloads.
Every host command, on every backend, starts with only `PATH`, `HOME`, `LANG`,
`LANGUAGE`, `TZ`, `USER`, `LOGNAME`, `SHELL`, `TMPDIR` and `LC_*` from Bun's
environment, then the job's own `env`. Other Bun variables, such as cloud
credentials, never reach a command. `relish exec` into a host workload gets
that workload's environment, as `docker exec` would.
Other platforms retain the original owned process backend and refuse explicit
resource ranges and `pids`. This change applies to jobs; host applications keep their
existing runtime contract. GPU jobs remain refused;
GPU placement is tracked separately in #359. Test-lease workloads retain their
lease-aware admission; unowned lease namespaces and images are refused here.

With eBPF enabled, image tasks inherit their namespace before starting. They
may reach services in that namespace; cross-namespace services are refused,
at their VIPs and their real addresses alike. A job, or a batch template,
takes the same network policy an app does:

```toml
[job.crawl]
image = "registry.example.com/crawler@sha256:..."
runtime = "shared-runc"

[job.crawl.egress]
allow = ["api.example.com:443"]

[job.crawl.firewall]
allow_from = ["frontend/dashboard"]
```

The egress allowlist goes into the task's cgroup before its command runs, and
always permits the node's DNS responder on port 53. A name that doesn't
resolve within five seconds refuses the attempt rather than starting it
without its allowlist. Reused executors run commands with the same allowlist
only: the policy is part of the executor profile, so two templates that differ
in `egress` or `firewall` never share a container. A job publishes no service,
so `allow_from` names the apps in other namespaces that may reach the task's
own container address. Both need a container task on rootful Linux runc with
eBPF: nodes that can't enforce them refuse the array, and `runtime =
"process"` refuses both. Without eBPF, namespace network enforcement is
unavailable, as it is for ordinary apps.

It works the other way round too: an app's (or another job's) `allow_from`
can name a job as `namespace/job`. Each task's cgroup is bound to its job
before its command runs, and the grant names the job rather than a running
task, so it already holds for tasks that haven't started. Other jobs in the
same namespace stay refused. Reused
executors serve one job each, so a grant never reaches another job's
commands. The worker caches at most 256
namespace bindings, evicts only idle bindings, and journals them for cleanup
after old executors retire at startup. Losing the source binding stops its
original runtime owner.

Local packing is non-preemptive. Existing applications have reserved requests;
rolling replacements also need free capacity. A refused new replica or rolling
replacement makes job work yield its room at the next task boundary (see "Apps and jobs share each
node"), but nothing running is stopped for it, and there's no DRF tenant
fairness. Batch admission uses FIFO waiting so smaller tasks cannot repeatedly overtake
a larger waiting request. This can leave capacity idle behind a large request. Reserve service capacity and allow
rollout headroom when planning a mixed cluster.

100 million unique successes per day is about 1,158/s sustained. Provision for
bursts, retries, average task duration and the tightest CPU/memory dimension;
container startup, images, output, storage and network cost also matter. This
feature does not qualify that target by itself. A simulator benchmark and this
short demo are not the 8-hour job final soak, the throughput and reliability qualification.

Apps without explicit resource requests reserve zero, matching the existing
app scheduler. Set requests for services sharing a node with batch work, and
leave capacity for rollouts. Admission protects requests; it cannot guarantee
latency when workloads burst up to their limits.

Namespace quotas govern both app placement and job grants (see
[Execution and capacity limits](#execution-and-capacity-limits)); scope checks
still apply to submission and reads. Quotas cap what each tenant holds. They
don't share spare capacity fairly between tenants: there is no DRF.

## API admission shapes

`POST /v1/jobs/runs` accepts `name`, optional `namespace`, a `definition` and a
manual `request_id`. A definition has `template`, optional `tasks` (count one by
default), optional `cron` (`expression`, `overlap`, `missed`) and
`replay_unknown` (false by default). `tasks.task_timeout_secs = 0` means no
deadline. JSON task-policy defaults remain three attempts and 600 seconds;
set them explicitly when submitting a side-effecting job.

`POST /v1/batch` admits up to 64 distinct named singleton jobs atomically,
returning a parent ID and each `run-ID`. `assigned` reports accepted jobs,
which may still wait for a worker; use summaries for queued or refused work.
Group repeated commands/resources into compact manifests rather than sending a
separate definition per index.

`POST /v1/batch/array` and `/v1/batch/manifest` admit compact repeated work.
`GET /v1/jobs/definitions` lists scoped definitions without secret templates.
`POST /v1/jobs/definitions/NAME/NAMESPACE/disable` disables future occurrences.
`POST /v1/jobs/runs/ID/replay` requires `node`, `grant_digest` and
`acknowledged=true`, under a user credential with current workload permissions.

`relish run --batch` exposes the same choice as manifests:

```sh
relish run --batch frames --image registry.example/frames@sha256:DIGEST \
  --runtime shared-runc --count 100000 --cpu 100m --memory 32Mi \
  -- /app/frame '{index}'
```

Replace `DIGEST` with the image's full SHA-256 digest. The default is
`runc`. Host `--exec` commands cannot select container reuse.

The watch summary names the execution mode and separates verified active
commands from other in-flight attempts (waiting for resources, preparing or
settling). Reusable executors count a command from its authenticated start
receipt until positive descendant cleanup. Counts reflect the last node sync,
and each node reads its active commands and its in-flight attempts at the same
instant, so a node never shows a verified command without its attempt.
The run's count includes each node only up to the tasks it holds now, so a
powered-off node's last report never pushes it above the held tasks;
unsupported backends show `unknown`, rather than treating a runtime launcher
or a resource waiter as a running command. A mixed summary is unknown if any
executing profile cannot supply that receipt. Detail remains indexed and bounded.

Recent accepted-success rates include their observation interval: a completed
chunk can produce a reporting burst. The since-admission average includes the
whole admitted run and freezes at its accepted terminal timestamp. It uses UTC
timestamps at one-second precision; sub-second runs have no such rate. Throughput
qualification separately times submission through accepted completion with a
monotonic clock, including work before admission acknowledgement.

To measure and record an actual submission beside a live application:

```sh
python3 scripts/demo/measure-jobs.py jobs.toml \
  --relish 'relish --endpoint https://node.example:9443' \
  --service-url https://app.example/health \
  --warmth warm-images-cold-executors --output job-measurement
```

The command writes the submitted manifest, raw summary/service samples, selected
indexed outcomes, a report and an asciinema recording with the actual pauses.
The warm/cold label is an operator declaration: record cache preparation beside
the evidence. `--observe-dir` takes node-local storage directories and reports
incomplete observations when its bounded traversal is exhausted. This harness
measures full dispatch; use the same workload, limits and concurrency for the
separate bare-process, direct-container and direct-durable baselines. The report
never qualifies 100m/day from a short recording.

`--observe-pid PID` records Linux RSS and peak RSS for at most eight original
process identities. A changed start time or unavailable process produces an
incomplete observation. These are selected processes, not total node or
container memory; record cgroup working sets separately when qualifying limits.
Storage observations also become incomplete when atomic renames race the scan.

## Measure job throughput with Relish

Run one scenario with the same tool you use to manage the cluster:

```sh
relish bench --scenario jobs-containers
relish bench --scenario jobs-shared-containers
relish bench --scenario jobs-host-processes
relish bench --scenario jobs-vm-baseline
```

Each defaults to **60 seconds and concurrency 27**. You don't need Python, a
checkout, a Bun binary path or a fixture directory. The container scenarios use
a built-in digest-pinned BusyBox image and run `/bin/busybox true`. Public jobs
request 25m CPU, limit each command to one core and request/limit memory to
32 MiB. Helper reservations still count against admission. The concurrency cap
is per node; actual running commands also depend on available resources and the
32-slot reusable pool. A `shared-runc` or host array without
`per_node_concurrency` defaults to 27 per node, below the pool size: at 32 every
executor is committed, and measured shared throughput fell to about a sixth. Use an isolated single-node cluster when comparing with
one local VM baseline. A larger configured cap isn't proof of higher throughput.

The three public scenarios use your normal endpoint, token and CA context. Bun
must support the selected runtime: `auto`/`mixed` allows both; explicit `runc`
refuses host processes. Host jobs execute an explicitly allowlisted BusyBox
binary, defaulting to `/bin/busybox`. They require the supported rootful Linux
native backend and `mount_isolation = false`. The benchmark doesn't change the
node's allowlist or grant itself host execution. Use `--exec /absolute/busybox`
or set `RELIABURGER_BENCH_EXEC` for a different allowed path.

The VM baseline runs **locally where Relish executes, on Linux**. By default it
pulls and unpacks the same pinned image into your user cache, then launches its
BusyBox binary directly. Image preparation precedes its timed window. `--exec`
or `RELIABURGER_BENCH_EXEC` instead selects an existing local executable, which
must be BusyBox for the built-in `true` applet. It reports the executable SHA-256.
When Relish runs on macOS and jobs run in a VM, enter that VM for the baseline;
local macOS process exits aren't a matched Linux comparison. To compare all four
paths, use the same node, byte-identical BusyBox, duration and concurrency. The
cluster report cannot verify a remote host binary's hash: verify the allowlisted
copy against the image's executable when preparing your rig.

```sh
relish bench --scenario jobs-shared-containers --seconds 3600 --concurrency 27
relish bench --scenario jobs-host-processes --concurrency 8
relish --output json bench --scenario jobs-shared-containers
relish bench --scenario jobs-containers --report containers.json
```

Use `--cpu-request` to change admission while retaining the one-core limit,
`--namespace` to select a namespace you can deploy into, and `--image` for another
digest-pinned image containing `/bin/busybox`. A report file must not already
exist. Without `--scenario`, `relish bench` still runs its ordinary data-plane
suite. Its `--quick`, `--capacity` and `--disruptive` options belong to that
suite and cannot be combined with job scenarios.

`--compare` works for both. Given an earlier `--report` file from the same
scenario, it compares the window rates and fails when this run is slower by
more than `--tolerance` percent (10 by default):

```sh
relish bench --scenario jobs-host-processes --report before.json
# ... change something ...
relish bench --scenario jobs-host-processes --compare before.json --tolerance 15
```

The report also breaks the window's successes down per node, from the
counters each node reported to the leader, with the same cutoff as the total.
Each node's fair share is its slots as a fraction of every node's. A node more
than 20% over its fair share (above 40% on three equal nodes, 60% on two) makes
the run fail, because a total that one node carries doesn't show the work
spreading. A node whose counter went backwards restarted inside the window and
is flagged. JSON reports carry the breakdown as `per_node`; reports from
before 0.2.3 don't have it, still work as `--compare` baselines, and print
`per node: not recorded`.

A baseline from another scenario, or one that didn't complete and clean up,
is refused before anything runs. A different window, concurrency, CPU
request, image or executable makes the verdict informational: it's printed
but never fails the command. Compare on the same rig and build only; a laptop
VM moved by about 11% between two sessions of the same binary. The
[five-round rerun's reports](../qualification/2026-10-09-timed-job-scenarios/README.md#independent-five-round-rerun)
are committed as baselines for that rig.

The public clock starts before submission. Image pulls and cold executors are
included unless you prepare the image before running. Fresh containers use
single-job receipt chunks; shared and host jobs use 1,000-job chunks. Receipts
control how soon successes become visible, not how many commands fit. Only
unique accepted successes received by the cutoff count. Raw processes count
successful child exits by that same monotonic deadline, without scheduler
limits or durable outcomes. Remaining work drains after the cutoff without
extra credit. A daily figure is the window rate multiplied by 86,400, labelled
**extrapolated**; it isn't an observed daily total or a reliability qualification.

Relish cancels only its own submission and waits for positive terminal, held and
active-command drain. Ctrl-C follows the same cleanup path and reports an
incomplete measurement. API errors, zero accepted progress, terminal failures
and unverified cleanup produce a non-zero exit and a diagnostic report. Retries
are reported separately; they aren't extra successes. If a submission response
is lost, the report retains its unique `bench-jobs-*` name for recovery rather
than pretending it can prove cancellation of an unknown identity.

The landing-page recorder measures four equal windows: raw VM processes, fresh
containers, shared containers and host jobs. Each runs for 60 seconds. Fresh
containers suit independent isolated jobs; shared containers suit repeatable
trusted commands whose container startup would dominate the work; host commands
provide maximum speed without isolation. The raw baseline is the measured
reference for this VM and executable, with fewer guarantees than accepted jobs.
For publication, run the observer on the same Linux node with the optimised
Relish binary on `PATH`. It records the four public commands above and adds
service, process and resource observations:

```sh
python3 scripts/demo/record-job-bench.py \
  --host-binary /absolute/matching-allowlisted/busybox \
  --service-url http://application/health --observe-pid BUN_PID \
  --observe-pid APPLICATION_PID --observe-dir /absolute/node-data \
  --output /absolute/new-recording
```

Provide CLI credentials privately. Enable `mixed` or supported Linux `auto` on
Bun, allowlist the matching host binary, and set `mount_isolation = false` for
trusted native host commands. The observer selects that same executable for the
local baseline through `RELIABURGER_BENCH_EXEC`. Relish's raw baseline doesn't
start a second Bun or allocate another node subnet.

The cast preserves preparation and cancellation outside each counted window.
Public windows include submission and cold executor startup. Only raw exits
completed or accepted summary responses received before the cutoff count;
public counts conservatively omit work after the last sample. One active large
submission keeps the total cap at 27. Fresh containers use single-job receipt
chunks; fast paths use 1,000-job chunks. Receipt size controls reporting, not
resource bin packing. All public paths request 25m CPU / 32 MiB, enforce a
one-core limit, and reserve native/shared helper overhead. Three attempts remain
the default; retries aren't extra successes.

For an hour, use the same commands with the duration override:

```sh
relish bench --scenario jobs-vm-baseline --seconds 3600
relish bench --scenario jobs-containers --seconds 3600
relish bench --scenario jobs-shared-containers --seconds 3600
relish bench --scenario jobs-host-processes --seconds 3600
```

Run them sequentially without competing builds or tests. The publication observer
also accepts `--seconds 3600` to record all four hours and their service latency,
original process memory, VM CPU ticks and bounded storage scans. Verify disk
capacity first. An hour exposes saturation failures and growth; it doesn't
establish an observed daily total or a global storage bound. Retain failed runs
and positive cleanup evidence.

The older `qualify-jobs.py --existing-batch BATCH_ID` helper remains available
for observing caller-owned work. It subtracts earlier accepted counters without
submitting or cancelling that batch; an idle remainder isn't continuous
throughput evidence.

For the direct baselines, build the rootful Linux example with the same profile
as Bun and run each mode in a fresh directory on the qualification node:

```sh
cargo build --release --features ebpf --example job-throughput --bin bun --bin relish
sudo target/release/examples/job-throughput --path durable-reused \
  --root /tmp/job-baseline --bun "$PWD/target/release/bun" \
  --image registry.example.com/busybox@sha256:DIGEST \
  --count 10000 --concurrency 27 --service-url http://app.example/health
```

Use `bare`, `bare-limited`, `host`, `fresh`, `reused`, `durable-host`,
`durable-fresh` and `durable-reused` with the same image, count, concurrency and
resource inputs. The default command is `/bin/busybox true` from that pinned
image, including the same unpacked executable for raw and native processes.
`--workload sleep|cpu|output` selects additional matched workloads.
`--cpu-request-millicores`, `--cpu-limit-millicores` and `--memory-bytes`
set the common profile. Concurrency must fit the declared node budget, including
helper overhead. `bare-limited` applies matched CPU, memory, swap and PID limits
before `exec`; `bare` records an unconstrained process floor. Both count exit
statuses without durable ownership or a task ledger.

Cold executor setup is included by default, while image preparation is reported
separately. `--warmup-count` discloses excluded warmup and keeps the same executor
pool for measurement. Reports include fixed-size admission, startup, command and
cleanup distributions; compare the before/after snapshots. Direct host/container
outcomes, durable worker receipts and public Raft acceptance have different
completion boundaries. Compare each boundary separately.
Direct runtime and durable worker modes omit Bun's live namespace supervision;
the public cluster includes it. Disclose those differences when interpreting
the gap. Run independent runtime allocators on separate qualification nodes or
with distinct node subnet identities; they cannot share one node address pool.
The directory and its ancestors must be traversable by the container user
namespace. Every original runtime owner is positively retired after timing.

For a separately provisioned task-owned persistent cluster, the recovery probe
uses a mixed-profile reusable manifest and a running application:

```sh
python3 scripts/demo/verify-job-recovery.py mixed-jobs.toml \
  --bun /opt/qualification/bun --relish /opt/qualification/relish \
  --config /opt/qualification/node.toml --pid-file /opt/qualification/bun.pid \
  --service-name web --service-url http://app.example/health \
  --output recovery-proof
```

Set the ordinary `RELIABURGER_ENDPOINT`, `RELIABURGER_CA_CERT` and
`RELIABURGER_TOKEN` environment variables; the probe reaches the cluster only
through `relish`, so a deployer token is enough. It checks the original binary
and configuration before using a Linux PID handle to kill Bun during partially
accepted completion. It starts the same binary/configuration, updates the PID
file, verifies the application's original PID, resumed accepted outcomes and
selected indexes, and checks that no worker reports a refusal and no owner is
left unknown. An ordinary token can't send control messages, so the probe
doesn't replay a stale control version itself; the portable test
`task_array_recovery::stale_control_cannot_delete_ledgers_after_a_restart`
covers that fence. The replacement remains running. Preserve its binary and ownership journals
until normal workload retirement. This proves a single-node crash; separate
multi-node and sustained fault cases remain necessary.


## Tune concurrency for the workload

The matched sweep on this rig tested caps 1, 4, 8, 16, 27, 32, 48 and 64.
Native host jobs reached the same measured second-minute maximum at 8–32;
48/64 reduced throughput. Shared jobs started faster at 8–16 but reached their
best repeated second-minute rate at 27. Fresh containers gained little beyond
16. The comparison keeps a common 27 cap across modes; choose a cap from your
own representative workload rather than copying that number as a global default.

`scripts/demo/sweep-job-concurrency.py` submits once per point, measures a cold
60-second window and then another 60 seconds on the same submission, subtracting
initial accepted counters. It cancels and positively drains only its own work
before changing the cap. Pass the same private CLI credentials, pinned image,
allowlisted host executable, service URL and node observation paths as the
recorder above. `--concurrency 1 4 8 16 27 32 48 64 --cpu-request 25` reproduces
the wider profile. Keep the one-core limit and 32 MiB memory identical across
runtimes. At 25m, admission can exceed 27; reusable executors still have a separate
32-context cap. Sampled active counts may miss very short commands and retain
`null` when unavailable. The [full curve and repeats](../qualification/2026-10-09-timed-job-scenarios/README.md#concurrency-review)
show the cold-start variation and all settings, including the slower ones.

## Measured results on the released 0.2.0

The published v0.2.0 binaries, measured with
[`scripts/release/job_bench_rounds.sh`](../../scripts/release/job_bench_rounds.sh):
five rounds of each scenario for 60 seconds on a four-vCPU, 8 GiB Ubuntu 24.04
aarch64 Lima VM, running locally on an Apple M2 Max host (12 physical cores,
32 GiB host RAM), beside a 500m BusyBox web app. The guest runs Linux 6.8 and
runc 1.4. These are dispatch-overhead measurements; benchmark representative
work on your own hardware. Every mode runs the same pinned BusyBox `true`
command with a concurrency cap of 27. The table gives the median of the five
rounds:

| Path | Completed in 60 seconds | Rate | Extrapolated runs/day | Retries |
|---|---:|---:|---:|---:|
| Raw VM processes | 929,510 exits | 15,491.8/s | 1.3B | Not applicable |
| Fresh containers | 762 accepted successes | 12.7/s | 1.1M | 1 in five rounds |
| Shared containers | 175,000 accepted successes | 2,916.7/s | 252M | 0 |
| Host jobs | 280,000 accepted successes | 4,666.7/s | 403.2M | 0 |

No window had a terminal failure, and unused queued work was cancelled and
positively drained after every one. Raw and host-job rates varied by about a
quarter across the rounds and the container paths by up to 15%, so compare
medians, not single windows. The
[record](../qualification/2026-10-17-v0.2.0-job-throughput/README.md) keeps
every report for `relish bench --compare`.
All public paths request 25m CPU / 32 MiB and enforce a one-core CPU limit;
native/shared helpers reserve another 10m / 8 MiB. Images are warm, executor
processes start cold, and one active submission caps total concurrency at 27.
Fresh receipt chunks contain one job; fast paths use 1,000 jobs. This reporting
choice makes slow progress visible and amortises fast outcomes, so the rate gap
also includes receipt granularity. Chunk size never decides how many jobs fit.

## Measured on 0.2.3: host jobs for a day

0.2.3's candidate was measured on the same M2 Max host, on 4-vCPU / 6 GiB
Ubuntu 24.04 VMs, with host jobs running Ubuntu's statically linked BusyBox
`true`, 27 slots per node and 1,000-task chunks:

| Run | Nodes | Host jobs a second | Record |
|---|---:|---:|---|
| `relish bench --scenario jobs-host-processes` | 1 | 14,916.7 | [throughput record](../qualification/2026-10-27-v0.2.3-candidate-throughput/README.md) |
| The same, scaled out | 3 | 29,350.0 | same record |
| A real 24-hour day (`qualify-jobs-sustained.sh --tier day`) | 3 | 20,920.0: 1,807,742,226 in 24 h | [day-run record](../qualification/2026-10-28-v0.2.3-day-run.md) |

The day run is a count, not an extrapolation: every task was accepted by the
council within the 24 hours, the three nodes within a point of their fair
shares, with no failed tasks. It ran below the benchmark because three VMs filled
the laptop's twelve cores for a whole day; plan from your own hardware's
sustained rate, not a minute's peak. Bun's memory grew from about 200 MiB to
up to 345 MiB over that day, still inside the 384 MiB (512 MiB on the node
serving the API) job budget. The 0.2.8 day run on a Mac Studio
([record](../qualification/2026-11-14-v0.2.8-memory-run.md), #1417) showed
what that growth is: free memory glibc's allocator keeps after log queries,
not live heap. It levels off once a node's log store stops growing, so a
node whose store fills slowly (a quiet app, many small files) takes longest
to reach its plateau.

The landing page's recording is one run of the published 0.2.8 on an Apple
M5 Max Mac Studio, in a 4-vCPU, 8 GiB VM
([record](../qualification/2026-11-12-v0.2.8-job-throughput-recording/README.md)):
18.0/s for fresh containers, 9,616.7/s for shared ones and 13,100/s for host
jobs. Its rates come from a different host than the table above.
An independent rerun on an older M1 Max laptop VM (five interleaved rounds per
build) measured raw and host-job rates 14–23% lower and the container paths 1.7
to 3 times higher. With about 13 ms of real CPU work per task, host jobs
reached about three quarters of the raw-process rate, against about a quarter
with the no-op command. See the
[qualification record](../qualification/2026-10-09-timed-job-scenarios/README.md#independent-five-round-rerun).

Daily projections multiply the minute count by 1,440. Raw exits omit admission,
limits, durable ownership and task ledgers. The measured baseline is a reference
for this VM and executable; it isn't a universal physical limit. Only completions
observed before the cutoff count. Preparation, cancellation and verified cleanup
remain visible outside the windows. The maximum of three attempts remains normal.

Use the packaged `relish bench` commands, or `scripts/demo/record-job-bench.py`
for the additional publication observations. The [timed qualification record](../qualification/2026-10-09-timed-job-scenarios/README.md)
retains raw casts, manifests, hashes and the initial inadequate receipt policy.
[Previous fixed-volume measurements](../qualification/2026-10-09-host-job-executors/README.md)
retain the earlier matched direct/public matrix and native-only hour.


### Packaged CLI one-hour comparison

The four sequential `relish bench` scenarios completed one hour each on the same
four-vCPU VM at concurrency 27:

| Scenario | Successful exits / accepted jobs | Average rate | Accepted retries |
|---|---:|---:|---:|
| VM baseline | 55,407,709 | 15,391.0/s | 0 |
| Fresh containers | 14,199 | 3.94/s | 4 |
| Shared containers | 11,799,000 | 3,277.5/s | 0 |
| Host processes | 19,145,000 | 5,318.1/s | 0 |

There were no terminal failures and all 14,361 application probes succeeded.
Host work renewed after its first 16-million-task submission completed. Every
public submission positively drained with zero held tasks and active commands.
The original node/application identities remained stable until the fixture and
its exact kernel owner retired after measurement.

Disk use grew materially: sampled VM free disk ended at 209.6 MiB, and all capped
storage scans were incomplete. The four fresh retries recovered, but that
build's retained final outcomes didn't identify their earlier failure causes;
summaries now count retries by cause. The [full hourly
record](../qualification/2026-10-09-timed-job-scenarios/README.md#hourly-sequence)
includes resource samples, latency, cleanup proofs and these diagnostic limits.
These completed hours establish saturation observations; global metadata bounds,
the 12-hour fault qualification is [its own record](../qualification/2026-10-17-v0.2.0-job-qualification.md).

### Previous continuous one-hour native host run

The new native host path completed **18,103,000 unique
accepted successes in 3600.00 seconds (5,028.6/s)**,
with zero terminal failures or accepted retries, beside the original container
application. All 3,490 service probes succeeded; p95 latency was
1.32 ms and the maximum 12.82 ms.
It used one active 500,000-job submission, concurrency 27 and the same
100m CPU / one-core limit / 32-MiB profile. The original Bun and service process
start times and application generation matched after the hour. Cancellation of
the remaining submission and final original-owner/kernel retirement passed.

Largest sampled Bun RSS was 247.7 MiB; its last lifetime
high-water mark was 258.1 MiB. All 117 bounded
storage scans were incomplete, so they don't establish a global storage bound.
No inventory timeout appeared across the fixture lifetime. The
[raw hour, resource observations and positive cleanup proofs](../qualification/2026-10-09-host-job-executors/README.md)
retain these limits. This completed hour does not qualify 100m/day; the job final,
fault and historical namespace/profile/cardinality work remains in #668.

### Historical one-hour host run

Before native executors, the separate host runner completed 3600.00 seconds of continuous
public dispatch with one active 10,000-job batch at a time. It observed
**182,000 unique accepted successes (50.6/s)**,
0 terminal failures and 0 accepted retries.
The original service passed 3,490 probes with
0 failures; p95 latency was
0.99 ms and the maximum was
12.49 ms. Its original process start time and
durable generation still matched after the window. The runner cancelled only
its own remaining batch at the cutoff, with no cleanup failure.

Selected Bun RSS was 191.0 MiB at the first observation and
202.6 MiB at the last; its recorded peak reached 229.8 MiB. This
isn't total node/container memory. 117 bounded storage observations
were incomplete, so this run cannot prove a global storage bound. The node
logged 4 transient inventory-publication timeouts;
the raw warnings remain beside the samples. No timeout was counted as a
terminal task failure, and service probes continued, but that doesn't make
control-loop responsiveness fully qualified.

The achieved host rate remains below the 100m/day target. Both daily throughput
and overall qualification remain false. A completed hour doesn't substitute
for matched current-binary baselines, sustained container/cluster scaling,
headroom, faults and bounded metadata collection. Those remain in #668.
