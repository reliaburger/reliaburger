# What the torture history covers

**Status:** Partly shipped: what the V02 soak records today. Each promise names the issue that adds the rest.
**Reconciled against:** not reconciled
**Sketches:** none

This page is for us: which of the [thirteen promises](../1.0.md#1-thirteen-promises-hold)
the [torture history](torture-history.md) has evidence for, and what nothing
records yet. **It isn't for the independent checker's author**, who should hear
neither what we think is covered nor where we expect trouble.

## What the checker's author gets

Exactly two files, in `docs/design/torture-handover/`:

- `format.md`: the format page without its status header.
- `promises.md`: the promises from [the 1.0 page](../1.0.md) without the
  "Today" column, and "What we don't promise".

Neither links to an issue or to another page. They're copies, so change the
sources and then run `python3 scripts/release/torture_handover.py write`. A
test fails when a copy has fallen behind. The author gets no access to this
repository, its issues or an earlier session.

The histories we run the finished checker on aren't part of the handover: the
checker is written before its author sees one of ours.

## Promise by promise

For each: what the soak's history holds, and what nobody records yet. "Will be
recorded by" names the issue that adds it, and until then a history can't
settle that part.

### Promise 1: an accepted change stays accepted

*Through crashes and power cuts, while most council nodes keep their disks.*

- **Recorded:** every `grant`, `renew` and `release` with its answer, and
  every `read` after it; each deploy, scale, settings and job call with its
  answer; `config`, `apps`, `app_version`, `served_version`, `job_run` and
  `standby` afterwards; the kills and power cuts.
- **Not recorded:** a read of every accepted change after every fault. Most
  apps' versions aren't read back, and neither is the image a copy was asked
  to run. A soak started with `--with-features changes` records it for the
  change clients' own apps and policies: every change, and then a reading
  through every node, over and over ([#3415](https://github.com/reliaburger/reliaburger/issues/3415)).
  **No such run has happened yet.** A change that the next one replaces within
  seconds is read back once at most, and that the new secret value reached the app isn't
  read at all.

### Promise 2: the smaller side of a split can't accept changes

- **Recorded:** calls by `node` while two of three machines are off
  (`power_off`), and while one is `node_isolated`; `members`, with who each
  reading calls the leader.
- **Not recorded by the gate's soaks:** a real split. With `--with-features
  changes` there are whole, partial and one-way ones and `packet_loss`, and one
  client for each node asks it for changes all the while, so both sides are
  asked ([#3415](https://github.com/reliaburger/reliaburger/issues/3415)).
  **No such run has happened yet.** Still missing: a split of five nodes, two
  faults at once on purpose, a `clock_jump` and a `freeze`.

### Promise 3: what an app has flushed survives

*Crashes, power cuts and upgrades, unless that disk dies.*

- **Recorded:** `acknowledged`, and each `ledger` with `resumed_at`,
  `steps_back` and `missing`; the kills, power cuts and upgrades around them.
  Before some power cuts there's an extra round of readings.
- **Not recorded:** the last number printed before most power cuts, only a
  lower one; and disks that die.
- **By `qualify-power-cut-endurance.sh`**
  ([#2067](https://github.com/reliaburger/reliaburger/issues/2067)), in a
  history of its own, hundreds of cuts to a run: every `power_off` with its
  start and end, `acknowledged` shortly before it, and each `ledger` after it.
  With `--nodes 3` it cuts all machines at once, or one, or brings them back
  minutes apart, some of them with a full or slow disk; half the cuts come
  within seconds of an accepted change. `steps_back` and `desired_app` are
  only in those; a `desired_app` there is the cluster's answer, asked through
  one node, and not that node's own copy. **It hasn't run with the history yet, and `--nodes 3` hasn't
  run at all.**
- **What a killed virtual machine can't show:** it loses what the machine
  hadn't written to its disk yet, which is only the last few seconds of
  writes. Each line of the run's `cuts.jsonl` says how long before the cut, at
  most, the last known writes were (`seconds_since`). What the machine had handed to its
  disk without a flush may be kept. That isn't measured yet
  (`calibrate.sh --raw`), and if it is kept, a write our software forgot to
  flush can pass. Five machines, and cuts at chosen moments, are missing too.

### Promise 4: never two writers, and no more lost than `max_loss`

*For an app with a standby.*

- **Recorded:** the ledger just before the cut, on the new machine, and the
  copy left on the old one, each with its `sessions`; `failover`; `standby`
  with the copy's age; `max_loss_s`; the fault.
- **Not recorded:** a session's times are its own machine's, to the second. No
  failover happens under a `clock_jump` or a `freeze`. Runs
  before 0.4.2 have no standby.
- **By `qualify-failover-recovery.sh --rounds N`**
  ([#3416](https://github.com/reliaburger/reliaburger/issues/3416)), in a
  history of its own: every ledger on both machines before and after each
  fault, every machine's `clock` at both ends, and failovers under a
  `network_split`, a `control_pause` and a second fault in the middle of one.
  **It hasn't run with the history yet.** Still missing: PostgreSQL, a full
  disk on the standby, freezing the app itself, and why a failover that would
  lose too much was held back.

### Promise 5: a bad deploy doesn't take down a working app

- **Recorded:** for `default/soak-bluegreen`, deploys whose version ends in
  `-bad`, with `requests_failed`, `requests_total` and `served_version` around
  them.
- **Not recorded:** other ways to be bad, such as an image that doesn't exist
  or an app that crashes after its first check; requests to other apps; each
  successful request. Will be recorded by
  [#3417](https://github.com/reliaburger/reliaburger/issues/3417).

### Promise 6: upgrading doesn't restart apps

*And a machine whose new version won't start goes back by itself.*

- **Recorded:** `upgrade` calls; `instances` before and after with `pid`,
  `age_s` and `restarts`; `node_process`; `members` with each version.
- **Not recorded:** an upgrade to a version that won't start, and one between
  releases whose stored formats differ. Other faults may overlap an upgrade.
  Will be recorded by
  [#3418](https://github.com/reliaburger/reliaburger/issues/3418).

### Promise 7: the cluster recovers by itself

*Once a fault ends and most of the council is back, within a published time.*

- **Recorded:** each `fault_end`; the council client's calls, about six a
  second, answered or not; `members`, `instances`, `apps` and requests
  afterwards.
- **Not recorded:** the exact moment a fault ended, only the latest it can
  have been; in an old run (`live` is `false`) that can be many seconds late.
  Apps are read every few minutes, so when each came back isn't known better
  than that. The published time isn't in the history.
  `--with-features changes` adds what runs on each node every five seconds, and
  changes asked for through each node every few seconds
  ([#3415](https://github.com/reliaburger/reliaburger/issues/3415)). **No such
  run has happened yet.** A `fault_end` there is when the command that removed
  the filter had answered, so it's late by that command's time.
- **By `qualify-power-cut-endurance.sh --nodes 3`**
  ([#2067](https://github.com/reliaburger/reliaburger/issues/2067)): after every
  cut, when every app was ready again, to about five seconds, with `members`
  and each machine's `node_process` and `clock`. When the council had a leader
  again is in `cuts.jsonl` (`quorum_seconds`), not in the history. **It hasn't
  run yet.**

### Promise 8: a one-off job never silently runs twice

*If its outcome is unknown, it waits for you.*

- **Recorded:** `job` calls with their `request`, `max_attempts` and
  `replay_unknown`; every `replay` and `cancel`; `job_run` with `waiting`; and
  `job_effects` for the `audit` and `timeout` jobs.
- **Not recorded:** the starts of the other jobs, a job's machine being cut at
  a chosen moment, and the one-off jobs in a deploy's `jobs`. A bulk job may
  repeat tasks, and these jobs are all arrays of tasks. Old runs have no
  `job_effects`. Will be recorded by
  [#3419](https://github.com/reliaburger/reliaburger/issues/3419).

### Promise 9: nothing changes without a valid token

*And nothing an agent proposes happens until it's approved.*

- **Recorded:** `access` with a `read_only` and an `other_namespace` token,
  once a run.
- **Not recorded:** calls with no token, or a forged, expired or revoked one;
  every other kind of request; anything about `propose` and `approve`. Will be
  recorded by
  [#3420](https://github.com/reliaburger/reliaburger/issues/3420).

### Promise 10: a backup restores onto new machines

*You lose only what came after it.*

- **Recorded:** by `qualify-clean-restore.sh`, in a history of its own for each
  restore ([#3421](https://github.com/reliaburger/reliaburger/issues/3421)):
  every `backup` there was, the `restore` of the settings and of each app, the
  `contents` of a file tree, PostgreSQL, Redis and a marker before and after,
  and the apps the restored cluster knows. `torture-restores.sh` does it over
  and over. **Neither has run with the history yet.**
- **Not recorded:** schedules, namespaces, quotas, tokens, secrets, policies,
  alerts and proposals after a restore; a damaged, cut-short or foreign backup;
  which backup of the settings was used, since `relish council recover` doesn't
  say. The first two will be recorded by
  [#3421](https://github.com/reliaburger/reliaburger/issues/3421).

### Promise 11: when it says it worked, it worked

*If it can't tell, it says so.*

- **Recorded:** each `return` with `outcome`, `claim` and `exit`, and what was
  seen afterwards.
- **Not recorded:** `warnings`, so not whether one is in the text and missing
  from the JSON; why a command failed; and a reading taken for each claim.
  Will be recorded by
  [#3417](https://github.com/reliaburger/reliaburger/issues/3417).

### Promise 12: what works on 1.0 works on every 1.x

*Config files, API calls, JSON output and the cluster itself.*

- **Recorded:** nothing. A run uses one version, and a copy of it under
  another number for its upgrades.
- **Not recorded:** `compat` and `answer_shape`. Will be recorded by
  [#3418](https://github.com/reliaburger/reliaburger/issues/3418).

### Promise 13: one team's secrets stay with that team

- **Recorded:** `use_secret` in both directions, once a run, between a
  namespace with a key of its own and one without, and `access` to the first
  with a token for the second.
- **Not recorded:** two namespaces that nobody set up specially, and other
  ways to read a secret, such as an answer, a log or a backup. Will be
  recorded by
  [#3420](https://github.com/reliaburger/reliaburger/issues/3420).
