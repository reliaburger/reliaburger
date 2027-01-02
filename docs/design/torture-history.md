# The torture history

**Status:** Shipped: the format, and the soak that writes it. The parts that nothing records yet are marked.
**Reconciled against:** not reconciled
**Sketches:** none

A torture run changes a cluster, breaks it and watches it. This file format is
its record: what was asked and by whom, what was broken and when, and what was
seen afterwards. A program that has never seen the cluster's code should be
able to read it and decide whether the cluster kept its promises.

This page and the promises are all that program's author gets. The page describes what each line says
and what it can't say. It doesn't say what should follow from it.

## The file

`history.jsonl` is UTF-8 text with one JSON object on each line. The first
line is the `run` line and the last is the `end` line. A file with no `end`
line, or whose `end` counts a different number of lines, was cut short.

The lines are in rough time order, by `wall_ms`. Don't rely on the order: sort
by the times you need, and see [How to read the times](#how-to-read-the-times).

Up to four programs write lines, and `source` says which:

| `source` | Who wrote it, and when |
|---|---|
| not there | The council client: four threads that take and release locks for the whole run. Each line was written as it happened |
| `soak` | The program that runs the test, as it happened |
| `jobs` | The program that starts batch jobs, as it happened |
| `changes` | The change clients: threads that deploy, scale and delete apps of their own through every machine, for the whole run, and threads that read the result back. As it happened. Not every run has them |
| `evidence` | Written after the run, from files the run kept. Its times are often wider |

## The two rules

**Every time is a bound, not a moment.** The recorder can't see inside the
cluster. It knows when it sent something and when it heard back, so the thing
itself happened at some moment in between.

**What isn't there wasn't recorded.** A missing line or field means that
nobody noted it. It never means zero, false, "no" or "it didn't happen", and a
field that's null says the same. The `run` line's `missing` lists the larger
gaps in words.

## The events

`event` names the kind of line.

| `event` | Meaning | What its `wall_ms` says |
|---|---|---|
| `run` | The first line: what ran | none |
| `call` | Someone asked for something | It wasn't asked for before this |
| `return` | The answer to a `call`, matched by `id` | The answer had come by this time |
| `fault_start` | A fault is about to be injected | It wasn't in place before this |
| `fault_active` | The injection has returned, matched by `id` | It was in place by this time |
| `fault_clear` | The fault is about to be removed | Nobody had removed it before this |
| `fault_end` | The fault is gone | It was gone by this time |
| `observe` | Something was read | It was read between `began_wall_ms` and this |
| `end` | The last line. `lines` is the number of lines in the file, both ends included | none |

### Fields any line can have

| Field | Type, unit | Meaning |
|---|---|---|
| `event` | string | The kind of line |
| `source` | string | Who wrote it, above |
| `wall_ms` | integer, milliseconds since 1970 UTC | The recording computer's clock |
| `mono` | number, seconds | The same computer's monotonic clock, which never jumps. Its zero is arbitrary |
| `resolution_ms` | integer, milliseconds | How coarse `wall_ms` and `began_wall_ms` are. `1000` means they were whole seconds, rounded down, so the true time can be up to a second later. When it's not there, they're good to a millisecond |

## How to read the times

One computer runs the test and hosts the cluster's machines. `wall_ms` and
`mono` are that computer's clocks, for every line in the file. So two lines'
`wall_ms` can be compared, whoever wrote them.

Add `resolution_ms`, where a line has it, to any time that means "by then": the
`wall_ms` of a `return`, a `fault_active`, a `fault_end` or an `observe`. The
times that mean "not before" (a `call`, a `fault_start`, a `fault_clear` and
every `began_wall_ms`) are right as they are, since rounding down only makes
them earlier.

`mono` can only be compared between lines with the same `source`, and never
across a reboot of the recording computer. A run can be stopped, and picked up
again after one. The clock then starts again from a low number, so for `soak`,
`jobs` and `changes` a `mono` that falls from one line to a later one marks a reboot.
The council client carries on from its last `mono` instead: the order stays
right, and the gap's length is lost. Compare `wall_ms` across a gap. Prefer `mono` where
it can be compared, since `wall_ms` can be stepped by the computer's time
service.

A few values were read from a clock inside the cluster. Their names end in
`_node_s` (seconds) or `_node_ms` (milliseconds), both since 1970 UTC, and
`expires_at_unix_ms` and a clock's `node_s` are the same kind. The nodes'
clocks are normally within a second or two of the recording computer's. A node
that has been off, or has had its clock changed, can be further away. The
[`clock`](#machines) observations show some of the differences.

Two times that overlap can't be put in order. A `call` at 1,000 and a
`return` at 5,000 leave four seconds in which the change took effect, and the
effects of a call whose answer is `unknown` can come even later.

## The run line

| Field | Type, unit | Meaning |
|---|---|---|
| `format` | integer | The version of this format: `1` |
| `run` | string | A name for this run |
| `harness` | string | The test that ran, such as `v02-soak`. A `clean-restore` is one cluster that's destroyed and restored: it has no tier, no schedule and no seed. A `failover-recovery` is one cluster with one app that has a standby, whose machine is lost or broken over and over, mostly one fault at a time. A `power-cut-endurance` is one cluster, of one machine or three, whose power is cut over and over, with time to recover after each cut |
| `tier` | string | How long a test it was: `quick` or `fast` (about an hour), `final` (hours), `day`, or `custom` |
| `schedule` | string | How densely faults were packed |
| `seed` | integer or string | What the random choices of faults came from |
| `nodes` | list of strings | The names of the cluster's machines, as used in every other line. In a `clean-restore` the machines that replace lost ones are in the list too |
| `version` | string | The version each machine ran at the start |
| `started_ms`, `finished_ms` | integer, milliseconds | When the test started and stopped. Setup comes before `started_ms`, so earlier lines are normal. Without `finished_ms` the run was cut off |
| `live` | true or false | `true` when changes and faults were noted as they happened. `false` when they were worked out afterwards, from what the run kept |
| `missing` | list of strings | What this run didn't record, for a person to read |

## Calls and returns

A `call` is written before a request is sent, and its `return` after the
answer. They share an `id`.

| Field of a `call` | Type | Meaning |
|---|---|---|
| `id` | integer or string | Unique among the file's calls. Integers are the council client's |
| `client` | integer or string | Who asked. An integer is one of the council client's threads, which each wait for an answer before they ask again. `changes-1`, `changes-2` and so on are the change clients, which each wait for an answer, or give up on it after about half a minute, before they ask again. `soak` is the test itself, `jobs` its job program and `soak-controller` a program inside the cluster. Only the integer clients and the change clients are known to do one thing at a time |
| `op` | string | What was asked, below |
| `node` | string | The machine the request was sent to. Any machine can take any request |

| Field of a `return` | Type | Meaning |
|---|---|---|
| `id` | integer or string | The call it answers |
| `outcome` | string | What the client was told, below |
| `claim` | string | With `ok`: how much the answer said. See the next table |
| `status` | integer or null | The HTTP status, where the client saw one |
| `exit` | integer | The command's exit status, where a command was used. `124` means the test gave up waiting and killed it |
| `error` | string or null | What the client was told went wrong, or why the answer isn't clear |
| `warnings` | list of `{"text", "json"}` | Warnings that came with the answer. Nothing writes this yet |

One kind of `ok` says less than it seems to. An app can belong to a program
that manages it, and a `deploy` from anyone else then skips that app and still
succeeds. The command's text says so, but the history doesn't hold the text.
In the soak that's `soak-ctl/soak-owned`.

A `return` with no `wall_ms` gives an answer whose time nobody noted. A `call`
with no `return` never got an answer that was noted: treat it as you would
`unknown`.

| `outcome` | Meaning |
|---|---|
| `ok` | The cluster said yes |
| `refused` | The cluster said no, and said it had changed nothing |
| `owned` | A lock was refused because another client holds it |
| `not_found` | The cluster said that what the call names doesn't exist |
| `not_active` | A lock can't be renewed because it's expiring or being cleaned up |
| `pending` | The release of a lock has begun and hasn't finished |
| `unknown` | Nobody knows. There was no answer, the answer was a server error, or a command failed without saying whether its change was refused. The change may have happened, may still happen later, or may never happen |

The job program asks one machine after another until one answers. When an
earlier machine gave no answer and a later one said no, the outcome is
`unknown`, with the later one's `status`: the earlier machine may have done it.

Commands (every op below made by `soak`) report any failure as `unknown`,
even a plain refusal: `exit` isn't `0`, and nothing says more.

| `claim` | What the client had been told when it got its `ok` |
|---|---|
| `accepted` | The change was written down and will be carried out |
| `ready` | The new version is running and passed its health checks |
| `done` | The work has finished |

### Operations

"App" below is an object in a list called `apps`, with the fields in
[App entries](#app-entries).

| `op` | What was asked | Its fields |
|---|---|---|
| `grant` | Take the lock on `namespace` | `namespace`; `ttl_ms`, how long the lock lasts, in milliseconds; `lease` is null, since the answer names it |
| `renew` | Keep the lock for `ttl_ms` more | `namespace`, `lease`, `ttl_ms` |
| `read` | Read the lock | the same |
| `release` | Give the lock up | the same |
| `deploy` | Make these apps be as described. An app that already matches doesn't change. Apps and jobs the call doesn't list aren't touched, and none is removed | `apps`; `jobs`, the one-off jobs in the same file, as `namespace/name`; `file`, the file's name when it couldn't be read |
| `rollback` | Put the app's previous version back | `apps`, with the version that should return where it's known |
| `delete` | Remove the app. An `ok` comes when the removal has been written down, before the app has stopped | `apps` |
| `scale` | Change how many copies run | `apps` with `replicas` |
| `move` | Move one copy of an app | `apps`; `replica`, its number, as a string; `from`; `to`, a machine |
| `drain` | Move everything off a machine | `to`, the machine |
| `uncordon` | Let a drained machine take work again | `to`, the machine |
| `upgrade` | Change the version of the cluster software on every machine | `to`, the version |
| `config` | Change a setting that isn't an app | `name`, which one, such as `policies` or `token/ci`; `action`; `entries`, the names in it; `digest`, a hash of the whole. With the action `add`, the `entries` should be there from then on, and with `remove` they shouldn't. Either way, entries it doesn't list stay as they are |
| `job` | Start a batch of tasks | `run`, its name; `request`, a key: two calls with one key ask for one job; `tasks`, how many; `max_attempts`, the most times each may be tried; `replay_unknown`; `purpose` |
| `replay` | A person's yes to running again the tasks of `run` whose outcome isn't known on machine `to` | `run`, `to` |
| `cancel` | Stop a job | `run` |
| `test` | Run the product's own test suite against the cluster. It makes and removes apps of its own, which aren't listed | `name`, the tests chosen |
| `use_secret` | Run an app in `namespace` with a value encrypted for another namespace, and see whether it gets the value. `ok` means it did, `refused` that it didn't | `namespace`; `secret_namespace`, whose secret, or not there for a value encrypted for the cluster as a whole; `apps` |
| `access` | Do something with a credential that may not allow it | `credential`, below; `action`, in words; `namespace`; `changes`, whether it would change anything |
| `write` | Add `value` to the ledger `ledger` from outside the cluster. Nothing writes this yet | `ledger`, `value` |
| `propose` | An agent proposes a change. Nothing writes this yet | `proposal`, its id; `apps`; `credential` |
| `approve` | Someone approves it. Nothing writes this yet | `proposal`, `credential` |
| `backup` | Take a backup. Nothing writes this yet | `backup`, its name |
| `restore` | Restore one onto new machines. An `ok` comes when the cluster leads again, for its settings, or when it says that an app's data is back | `backup`, the name of an app's backup. Not there for the cluster's settings: it was left to pick the newest it could read |
| `compat` | Use something made for an older version. Nothing writes this yet | `name`; `surface`: `config`, `api`, `json` or `cluster`; `made_on` and `version`, the older and the running version |

A `replay` or `cancel` can name a run that no `job` call started: some jobs
are started by a deploy or by a timetable in the cluster. When the job program
never learnt a run's name, `run` is `run` and a number, such as `run 123`,
which matches nothing else in the file.

For a job, `replay_unknown` is `true` when whoever started it said that a task
whose outcome isn't known may run again without asking, and `false` when it has
to wait for a `replay`. `purpose` says what the test wanted: `work` and
`audit` jobs succeed, `failure`, `timeout` and `limit` ones are built to fail,
and a `cancel` one is cancelled. With no `purpose`, nobody noted
which kind it was.

`credential` is one of `none`, `forged`, `expired`, `revoked`, `read_only`,
`other_namespace` (a valid token, for another namespace), `agent`, `person`
or `policy`. The soak uses `read_only` and `other_namespace`.

A lock's `return` also has `lease`, the lock's id; `expires_at_unix_ms`, when
the cluster says it expires; and `cleaning`, true once the cluster has begun to
clean up after it. A lock isn't renewed by anyone but its holder, and the
cluster may take back one that has expired. A `restore` can return `backup`
and `backup_age_ms`, the age of the newest thing in the backup, in
milliseconds. Nothing writes those two yet. A `propose` will return its `proposal`.

### App entries

| Field | Type, unit | Meaning |
|---|---|---|
| `namespace`, `app` | string | Which app. Written `namespace/app` where one string names it |
| `image` | string | The container image |
| `replicas` | integer or string | How many copies. The string `"*"` means one on every machine |
| `version` | string | A label the test put in the app's settings, which the app can report: compare it with [`app_version`](#apps-and-settings) and `served_version`. A version that ends in `-bad` was built to fail its health check |
| `digest` | string | A hash of everything asked of the app. Two deploys with one digest ask for the same thing. Hashes from different `source`s can't be compared |
| `max_loss_s` | integer, seconds | For an app with a standby: how much of its newest data it may lose |
| `wanted`, `placed` | integer | Only in observations: copies asked for, and copies given a machine |

## Faults

A fault has up to four lines with one `id`: `fault_start`, `fault_active`,
`fault_clear` and `fault_end`. Only the first is always there.

- `fault_active` has an `outcome`: `ok`, or `unknown` when the injection
  reported an error, and then the fault may or may not have happened.
- With no `fault_active`, nobody noted when it was in place, or whether.
- With no `fault_clear`, nobody noted that it was still there at any later
  time.
- With no `fault_end` and no `lasts_ms`, nobody noted that it had gone. It may
  have lasted to the end of the run.
- `lasts_ms` counts even with no `fault_end`: the fault was set to end by
  itself, at the latest `lasts_ms` after `fault_active`. With both, the
  earlier of the two times is when it was gone by. With `lasts_ms` and no
  `fault_active`, or an `unknown` one, nobody noted when it was in place, so
  nothing says when the time ran out.

`fault_end` says the fault itself is gone: the power is on, the link is back.
It doesn't say the cluster has recovered.

| Field of a `fault_start` | Type, unit | Meaning |
|---|---|---|
| `id` | string | Unique among the file's faults |
| `kind` | string | What it does, below |
| `nodes` | list of strings | The machines it hits |
| `app` | string | The app it hits, as `namespace/app` |
| `from` | string | For `app_partition`: the app that can't reach it |
| `count` | integer | How many copies it hits. Not there: all of them, or nobody noted |
| `lasts_ms` | integer, milliseconds | It ends by itself this long after it's in place, if it isn't removed first. `0`: it's over as soon as it has happened |
| `cuts` | list of pairs of strings | The connections it cuts, each `[from, to]`, one way: nothing that `from` sends reaches `to`. A connection cut both ways is listed twice. The recording computer still reaches every machine |
| `jump_ms` | integer, milliseconds | How far a clock is moved, negative for backwards |
| `detail` | string | Its settings, for a person to read |

| `kind` | What it does |
|---|---|
| `control_kill` | Kills the cluster software on a machine with SIGKILL. The machine and its apps aren't touched, and the software is started again |
| `power_off` | Cuts a machine's power, with no shutdown. Everything on it stops, and what was only in its memory is gone. What an app had flushed to disk is kept. Between the two, for a write that the machine had passed to its disk with no flush after it, nobody has measured which happens. The recording computer keeps its power, so this never tests a real disk's own cache |
| `stop_cluster` | Stops every machine in an orderly way, all at once |
| `control_pause` | Freezes the cluster software on a machine, as SIGSTOP does, and lets it go on later. The machine and its apps go on. `detail` may add something |
| `control_stop` | Stops the cluster software on a machine in an orderly way, and starts it again later. Its apps go on |
| `link_delay` | Adds about 200 ms to what a machine sends on one network card |
| `link_cut` | Drops the traffic between two machines that `cuts` or `detail` names |
| `disk_full` | Fills a machine's disk to its last 64 MiB |
| `slow_disk` | Limits the cluster software to 20 disk operations and 1 MiB a second |
| `node_pressure` | Uses up a machine's processor or memory |
| `node_closed` | Tells the cluster that a machine is being emptied |
| `node_isolated` | Makes the cluster software on a machine stop talking to the others. Its apps go on |
| `app_kill` | Kills an app's processes |
| `app_pause` | Freezes an app's processes |
| `app_delay` | Slows connections to an app |
| `app_drop` | Fails part of the connections to an app |
| `app_partition` | Stops one app from reaching another |
| `app_dns` | Makes an app's name fail to resolve |
| `app_cpu`, `app_memory` | Squeezes an app's processor or memory |
| `app_slow_disk` | Slows an app's disk |
| `test_program` | The product's own fault test, which breaks and repairs things by itself. `detail` names it; what it broke isn't listed |
| `network_split` | Cuts the machines into groups that can't reach each other, or one way only. `cuts` says which connections. `nodes` names the one machine that the cuts are made on |
| `packet_loss` | Drops part of what a machine sends to the others and hears from them, at random. `detail` says how much |
| `destroyed` | Cuts the power of these machines and deletes them with their disks, while the recording computer keeps the backups. It never ends. New machines take their place, and the first has the name of the first one lost |
| `clock_jump` | Steps a machine's clock. Nothing writes this yet |
| `freeze` | Stops a whole machine for a while, clock included. Nothing writes this yet |

## Observations

An `observe` line says what was read, and nothing about whether it was right.
`what` names it.

| Field | Type, unit | Meaning |
|---|---|---|
| `what` | string | What was read |
| `began_wall_ms` | integer, milliseconds | The reading started no earlier than this. It ended by `wall_ms` |
| `node` | string | The machine it was read from, or that it's about |
| `check` | string | Observations with one `check` belong to one round of reading, which takes a few seconds |
| `step` | integer | The order within that round: a lower step was read first |

A round of readings is made every few minutes, before and after most faults. A
reading that failed leaves no line, and a round that never finished leaves
none of its lines.

### Ledgers: what an app wrote

Some apps do nothing but write numbers, so that a loss shows. Each number is
one more than the last. After a restart the app reads its last number and goes
on from there. If its last lines were lost, it writes those numbers again, so
the file afterwards has no gap where they were. `resumed_at` says where each
start went on from.

| `ledger` | What writes it |
|---|---|
| `soak-writer` | About ten numbers a second to a file. It flushes each one to disk, then prints it. It lives on one machine |
| `soak-redis` | A Redis counter, one step a second, by a client in another app. Redis flushes each step to disk before it answers, and the client then prints it |
| `default/soak-standby`, `default/failover-ledger` | About a number a second to a file, flushed, by an app with a standby on another machine |

`acknowledged` is what an app had printed, so what it had been told was on
disk: `ledger`, and `highest`, the highest number seen in the last lines of its
output. Higher ones may have been printed that weren't seen.

`ledger` is what its storage held:

| Field | Type, unit | Meaning |
|---|---|---|
| `ledger` | string | Which one |
| `copy` | string | `live`: the copy the app uses. `kept_aside`: the copy left on a machine the app was taken away from, set aside when that machine was back. `not_serving`: a copy in its usual place on a machine the app didn't run on |
| `path` | string | Where the kept copy is |
| `highest` | integer | The highest number in it |
| `lines` | integer | How many numbers it holds |
| `missing` | integer | How many numbers below the highest aren't there |
| `jumps` | integer | How many times a line is more than one above the line before it |
| `repeats` | integer | How many lines repeat an earlier number, or go back |
| `torn` | integer | How many lines aren't whole |
| `first_misplaced` | integer | The place, counted from 1, of the first line that doesn't hold the number one above the line before it, or isn't a number at all. `0`: every line does |
| `misplaced_text` | string | What that line holds |
| `sessions` | list | Each stretch written by one start of the app, in file order, below |
| `resumed_at` | list of integers | The number each start of the app found and went on from, oldest first. `0` means it found nothing |
| `steps_back` | list of `[before, after]` | Each time the counter answered no more than it had before. An empty list means it was asked and there were none |

One reading can give two `ledger` lines for one ledger, each with some of the
fields. In a session, `writer` is a random name each start of the app takes;
`boot` is the id of the machine's current boot, so it's the same for two
starts exactly when they ran on one machine with no reboot between; `first`,
`last` and `lines` are its numbers; `first_node_s` and `last_node_s` are when
it wrote them, in seconds, by its own machine's clock.

### Apps with a standby

`standby` is what the cluster said of a standby: `app`; `standby_node`, the
machine with the second copy; `state`, `current` or `stale`; `copy_age_s`, the
age of that copy in seconds; `max_loss_s`, the limit in seconds; and `node`,
the machine the app runs on.

`failover` is the cluster's own account of a switch to the standby. It's
written again when it changes.

| Field | Type, unit | Meaning |
|---|---|---|
| `app` | string | The app |
| `from`, `to` | string | The machines |
| `phase` | string | How far it had got. `completed` means the cluster calls it finished, and `source-independent` that it no longer needs the old machine |
| `automatic` | true or false | Whether the cluster started it by itself |
| `decided_node_ms` | integer, milliseconds, a node's clock | When it was decided |
| `copy_taken_node_ms` | integer, milliseconds, a node's clock | When the copy that the standby started from was taken |
| `max_loss_s` | integer, seconds | The limit in force |
| `said_loss_ms` | integer, milliseconds | The most the cluster says was lost |

### Machines

`members` is one machine's view of the cluster: a list called `members` with
`node`; `state`, `alive`, `suspect` or `dead`; `leader`; `voter`, whether it
votes on changes; and `version`. A `leader` or `voter` that isn't there wasn't
said.

`node_process` is the cluster software on `node`: `boot`, the machine's boot
id; `pid`, the software's process id; and `restarts`, how often the machine has
restarted the software by itself since the boot. The same `boot` and `pid` in
two readings mean one process.

`clock` is `node`'s clock, `node_s`, in seconds.

### Apps and settings

`instances` lists every copy the cluster knew of, running or not, in
`instances`. A copy that has stopped or failed can stay in the list:

| Field | Type, unit | Meaning |
|---|---|---|
| `namespace`, `app` | string | The app |
| `instance` | string | The copy's name. It keeps its name when it's restarted |
| `node` | string | Its machine |
| `state` | string | `ready` and `running` serve requests. Others are `pending`, `preparing`, `starting`, `not-ready`, `stopping`, `stopped`, `failed` and `unknown` |
| `restarts` | integer | How often the cluster has restarted it |
| `pid` | integer | Its process id on the machine |
| `age_s` | integer, seconds | How long that process has run |
| `image` | string | Its image |

A machine that's off is listed with what it last said.

`apps` lists what the cluster meant to run, in `apps`, with `wanted` and
`placed`. An app that isn't in the list isn't known to the cluster. The
cluster itself changes how many copies of `default/soak-autoscale` it wants,
as the load on it changes.

`desired_app` is what the cluster answered when one machine, `node`, was asked
what one app should be: `namespace`, `app`, `image`, `replicas` and `version`.
`known` is `false` when the answer was that there's no such app, and then only
the name is there. Every answer comes from the leader, which first checks with
most of the machines that it still leads. Any other machine passes the question
on to it. So an answer is never a machine's own copy, and when no leader is
known, or it can't be reached, there's no answer and no line. Only the change
clients read this, in rounds: each app in use about every ten seconds through
each machine, and longer when there are more of them. An app is also read once
more through another machine after each `ok`.

`node_instances` is what one machine, `node`, says runs on it, in `instances`,
with the fields above. It asks no other machine. A machine that gave no answer
leaves no line.

The change clients' apps are in the namespace `torture`, and nobody else
changes them. `torture-1-busy-1` and `torture-1-calm-1` belong to `changes-1`,
and so on. The client changes the first most of the time and the second now and
then. After a change that returned `unknown`, the client doesn't use that name
again: it goes on with `torture-1-busy-2`. The old app is left as it is, and
it's still read. Once more than three such apps of one kind have piled up, the
client deletes the oldest, which is a `delete` like any other and the last call
about that name. After that it's read only now and then, and once at the end.
Its policies, `torture-policy-1-1` and so on, are treated the same way. When a
run is picked up again after a stop, every client starts with new names.

`app_version` is what an app said about itself when it was asked: `namespace`,
`app`, `version`, `process`, a name that changes whenever its process starts
again, `boot`, and `values`, hashes of the secrets it holds. The secrets
themselves are never recorded. Its `node` says where it was asked.

`config` is a setting: `name`, `node`, where it was read, `revision`, a
counter the cluster raises with each change, `entries`, the names in it, and `digest`, a hash of the contents.
A `digest` can be compared with other observations, not with a call's. What a
machine says of `policies` is its own copy, which can be behind the others'.

`contents` is a digest of stored data, by `name`, with `entries`, how many
things it holds. The same `name` and `digest` in two readings mean the same
data. A name is an app and a part of its data: `known` for rows or keys, `tree`
for a tree of files with their owners, modes, times and links, and `marker` for
a small file. `late` is something added once, after the rest, with `entries`
`1` when it's there and `0` when it isn't. A `tree` doesn't include it.

`backup` is a backup that existed: `backup`, its name; `holds`, the app as
`namespace/app`, or `settings` for what the cluster is meant to run and who may
change it; and `taken_node_ms`, when it was taken. For an app that's a whole
second, rounded down. Apps' data and the settings are backed up separately, so
their times differ. Backups are taken on a timetable, and nobody asks for one.

`answer_shape` is the `fields` that an answer had, by `name` and
`surface`, at a `version`. Nothing writes it yet.

### Requests from outside

Probes on the recording computer send requests through the cluster's front
door for the whole run. `probe` names one, and `app` is what it asks for.

| `probe` | What it does |
|---|---|
| `bg` | A GET about once a second, and several times a second while a new version goes out. Every answer names the version that gave it. A request has two seconds; a lost idle connection is tried once more |
| `ws` | One WebSocket held open, a message at a time, opened again when it's lost |
| `stream` | A long download now and then |
| `podinfo` | One GET in each round of readings |

| `what` | Meaning | Fields |
|---|---|---|
| `requests_failed` | A run of failures with no success between | `count`; `first_ms` and `last_ms`, when the first and last failed, in milliseconds; `error`. A long run is split into several lines |
| `requests_total` | Totals since `since_ms`, in milliseconds | `sent`, `ok`, `failed`, all counts of requests. Every request ends in `ok` or `failed`, so `sent` is their sum, or one more while a request is under way. A count that hasn't started isn't there |
| `request` | One request | `ok`, true or false; `status`, the HTTP status, not there when there was no answer; `took_ms`, milliseconds |
| `served_version` | A success came from another version than the last one did | `from`, `to` |
| `connection` | A held connection changed | `state`, `open` or `closed`; `reason`, such as `eof` or `close:1001`; `gap_s`, the seconds it was away |

Failures of `podinfo` are only in its `request` lines. Requests made while a
machine is off fail when they went to that machine, and the probe itself can't
tell.

### Jobs

`job_run` is what the cluster said of a job: `run`; `tasks`, how many it has;
`succeeded`, `failed` and `not_run`, how many ended each way; `retried`, how
many more tries were made; `waiting`, how many machines hold tasks whose
outcome isn't known, waiting for a person; and `finished`, whether it's over.

`job_effects` is what the tasks did, by a record kept outside the thing under
test. Each task reports that it has started, before it does anything else, to
a ledger on one of the machines, and goes no further unless a ledger has
stored that. `starts` has one list for each ledger, and each of those holds
`[task, times]` pairs. A task that asks a ledger, gets no answer and asks the
next one is counted by both, for a single start. A ledger forgets a task 15
minutes after its last start.

## Examples

A deploy that was asked for, answered, and seen:

```json
{"event": "call", "id": "deploy-1", "client": "soak", "op": "deploy", "node": "node-1", "source": "soak", "wall_ms": 1798702500120, "mono": 912.4, "apps": [{"namespace": "default", "app": "soak-bluegreen", "replicas": 2, "version": "g4"}]}
{"event": "return", "id": "deploy-1", "outcome": "ok", "claim": "ready", "exit": 0, "source": "soak", "wall_ms": 1798702531877, "mono": 944.2}
{"event": "observe", "what": "served_version", "probe": "bg", "app": "default/soak-bluegreen", "from": "g3", "to": "g4", "source": "evidence", "began_wall_ms": 1798702529310, "wall_ms": 1798702529310}
```

A lock whose renewal got no answer, and was read later:

```json
{"event": "call", "id": 812, "client": 2, "op": "renew", "namespace": "history-a", "lease": "9f2c", "ttl_ms": 300000, "node": "node-2", "mono": 1003.1, "wall_ms": 1798702591000}
{"event": "return", "id": 812, "outcome": "unknown", "status": null, "error": "timeout", "lease": null, "expires_at_unix_ms": null, "cleaning": null, "mono": 1008.1, "wall_ms": 1798702596000}
{"event": "call", "id": 813, "client": 2, "op": "read", "namespace": "history-a", "lease": "9f2c", "ttl_ms": 300000, "node": "node-3", "mono": 1008.2, "wall_ms": 1798702596100}
{"event": "return", "id": 813, "outcome": "ok", "status": 200, "lease": "9f2c", "expires_at_unix_ms": 1798702891000, "cleaning": false, "mono": 1008.3, "wall_ms": 1798702596200}
```

A power cut, and the ledger afterwards:

```json
{"event": "fault_start", "id": "power_off-1", "kind": "power_off", "nodes": ["node-2"], "source": "soak", "wall_ms": 1798702714900, "mono": 1127.0}
{"event": "fault_active", "id": "power_off-1", "outcome": "ok", "source": "soak", "wall_ms": 1798702715400, "mono": 1127.5}
{"event": "fault_clear", "id": "power_off-1", "source": "soak", "wall_ms": 1798702755500, "mono": 1167.6}
{"event": "fault_end", "id": "power_off-1", "source": "soak", "wall_ms": 1798702773100, "mono": 1185.2}
{"event": "observe", "what": "ledger", "ledger": "soak-writer", "copy": "live", "resumed_at": [0, 3310], "check": "heavy-9", "step": 4, "source": "evidence", "began_wall_ms": 1798702790000, "wall_ms": 1798702797000, "resolution_ms": 1000}
```
