# Diagnostics

When something is wrong, you don't want to assemble a runbook from ten
commands. Four diagnostic tools ship in the binary. Each one reports through
its exit code, so you can wire them straight into CI or an alert.

## `relish wtf`: what's broken and why

`wtf` fans authenticated requests across the expected nodes, correlates the
evidence, and sorts every result into CRITICAL, WARNING, UNKNOWN or OK.
It doesn't just list problems. It links a crashloop to the recent deploy and
the error log line behind it. A crashloop is three `restart` events for one
app inside 15 minutes; Bun records one for every restart, so `relish events`
shows the same history `wtf` read. A high lifetime restart count in
`relish apps` on its own isn't one, and nor is an app with a standby that
waits for its writer lease on a node cut off from the leader: the node
doesn't try to start it without one, so it records no restarts
([#3351](https://github.com/reliaburger/reliaburger/issues/3351)).

You only need to reach one node. `wtf`, `inspect`, `path`, `test`, `exec` and
`port-forward` send every per-node request through the node you're connected to
(`/v1/nodes/<node>/relay/...`), carrying your own credential, so they work
from a laptop whose VMs sit behind Lima's private network. The relay forwards
only the handful of read-only diagnostic calls these commands make, plus two
`POST`s: the path probe (`POST /v1/path`) and `relish exec` into an instance
on another node (`POST /v1/exec/<app>/<namespace>`). An exec session (`relish
exec` at a terminal) is a WebSocket, which the relay passes through as it is
(`GET /v1/ws/exec/<app>/<namespace>`). Each target repeats every
authentication and authorisation check, so an exec through the relay needs
the same Deployer role and `exec` permission as one sent straight to the
node. The relay builds the target's path one segment at a time and refuses a
path that would need any percent-encoding, and a node-only route on the
target refuses a relayed request. A relayed request ends within 30 seconds,
body included, or answers 504, and the relay refuses a followed event stream
(`v1/events?follow=true`) with 400: `/v1/events?follow=true` on the node
you're connected to already follows every node. One stream does go through:
`relish port-forward`'s tunnel (`/v1/ws/port-forward/<app>/<namespace>`), a
WebSocket. The relay repeats its handshake to the target with your
credential, and once the target accepts, joins the two connections byte for
byte until either side closes; the 30-second limit covers only the
handshake.

```sh
relish wtf                       # diagnose the whole cluster: one row per check
relish wtf --short               # just the counts and what isn't OK
relish wtf --explain             # every check, what it tests, and where to read more
relish wtf --app payments        # scope to one app for a faster, deeper look
relish wtf --watch               # re-run every 30s until Ctrl-C (human output only)
relish wtf --watch --interval 5  # re-run every 5s instead
relish --output json wtf         # one exact report for machines
```

### Three ways to read it

By default `wtf` prints a table with one row per check, the worst first. A
check that isn't OK gets a one-line summary of its first problem, and `(+2
more)` when there are others:

```text
Reliaburger diagnosis: test (2 nodes)
collected at unix 10

CHECK       STATUS    SUMMARY
crashloops  critical  app api/default restarted repeatedly
disks       warning   node node-1 filesystem for images is 88.0% full (+1 more)
alerts      unknown   node node-2: alerts: timed out after 5s
nodes       ok
council     ok

Summary: 1 critical, 2 warning, 1 unknown, 2 OK
```

A check that had nothing to look at gives no row: `gitops` without a GitOps
configuration, `policies` without a policy, `os` on nodes that aren't
appliances. `exports`, `images`, `volumes`, `rollouts` and `jobs` show up
only when something is wrong. `runc` shows up only with a note, and the table
prints it ([a runc that loses exec exits](#a-runc-that-loses-exec-exits)).

`--short` prints the counts and then only what isn't OK, each finding with its
`next:` step. When everything is OK, it's the counts line alone, which suits a
prompt or a status bar:

```text
Summary: 1 critical, 2 warning, 1 unknown, 2 OK
CRITICAL [crashloop] app api/default restarted repeatedly (app.api/default)
  next: app api is crashlooping; inspect its recent logs and run `relish rollback api` if this started after a deploy
WARNING [disk-high] node node-1 filesystem for images is 88.0% full (node.node-1)
  next: node node-1 disk is at 88.0%; list images with `relish images`, delete tags you no longer need with `relish images delete <repository:tag>` (untagged images expire after [images] gc_retain_days), or lower log and metric retention in node.toml
WARNING [disk-high] node node-2 filesystem for images is 90.5% full (node.node-2)
  next: node node-2 disk is at 90.5%; list images with `relish images`, delete tags you no longer need with `relish images delete <repository:tag>` (untagged images expire after [images] gc_retain_days), or lower log and metric retention in node.toml
UNKNOWN [alerts] cluster: node node-2: alerts: timed out after 5s
```

`--explain` is for when you want to know what a green row actually checked.
Every check gets several lines: each finding with its evidence and next step
(or the OK row's own words), what exactly the check reads and the rule it
applies, the numbers that decide it, a link to the manual section and the
`relish manual` chapter that covers it:

```text
crashloops: critical
  CRITICAL [crashloop] app api/default restarted repeatedly (app.api/default)
    instance api-0 restarted 3 times in the last 15 minutes
    related restart at 9: exit code 1
    next: app api is crashlooping; inspect its recent logs and run `relish rollback api` if this started after a deploy
  tests: Counts each instance's `restart` events in every node's event ring (the
         same ones `relish events` shows) inside a recent window. Enough of them
         for one instance is critical, with any recent deploy and the app's
         first error log line attached. Replicas that restarted once each are
         not a crash loop, and a lifetime restart count is not an input.
  threshold: 3 (CRASHLOOP_RESTARTS): restarts of one instance inside the window that make a crash loop
  threshold: 15 minutes (CRASHLOOP_WINDOW_SECONDS): the window restarts are counted in
  threshold: 30 minutes (RECENT_DEPLOY_SECONDS): a deploy started this recently is named as the likely cause
  docs: https://github.com/reliaburger/reliaburger/blob/main/docs/manual/07_diagnostics.md#relish-wtf-whats-broken-and-why
  manual: relish manual diagnostics
```

`--short` and `--explain` can't be combined, and both work with `--app` and
`--watch`. They change only the human report: with `--output json` or `yaml`
they're refused, because the machine report always carries every finding, and
its shape doesn't change.

`relish status` runs the same checks with a 2 s budget and counts what they
find on its `wtf` line, naming the worst finding, so a glance at status tells
you whether `wtf` is worth running. `relish status --quick` skips them.

An OK row always rests on an observed, timestamped fact; a missing or
inherently incomplete source becomes UNKNOWN, never a green pass. The exit code
is the contract:

- `0`: every selected check was observed and healthy.
- `1`: at least one CRITICAL finding.
- `3`: warnings or unknown evidence only, nothing critical.

`wtf` also asks every node which `bun` it runs: the version, the commit it was
built from and the binary's SHA-256. When they all match, the OK row names the
build. When they don't, a `version-skew` warning names the odd node(s) and
lists every node's build. Nodes count as the same build when their version and
commit match, so one commit built for arm64 and x86_64 isn't skew; the SHA-256
decides only for a build that doesn't know its commit.

A node that doesn't answer (a dead one, say) leaves its build unknown, so
there's no OK row. You get one UNKNOWN `[builds]` row instead, which says what
the nodes that answered run and names the one that didn't. If the nodes that
answered disagree, the `version-skew` warning carries the silent node in its
details.

When desired apps span more than one namespace, `wtf` checks that every node
can keep them apart. A node without the live eBPF hooks (rootless runc,
ProcessGrill, eBPF off) gets a `namespace-isolation` warning naming it: there,
any namespace's workloads reach any other's, and `allow_from` is refused.

When the cluster has a GitOps configuration, `wtf` asks every node how it
sees it. A secret-looking `env` value that's plaintext in the repository is a
`gitops-plaintext-secret` warning naming the app and the key (never the
value); GitOps still applies it, so encrypt it with `relish secret encrypt`.
A node whose own `[gitops]` in `node.toml` differs from the cluster's gets a
`gitops-local-config` warning listing the settings that differ: the cluster's
configuration in Raft is the one that runs, and the node's is ignored. A node
that can't unseal the cluster's GitOps credentials (no master key) gets a
`gitops-config-unreadable` warning, since as leader it couldn't sync. With none
of these, the `gitops` OK row says so. A token scoped to some apps or
namespaces isn't shown the cluster's GitOps configuration or the sync's
warnings, so with one the `gitops` row is UNKNOWN: "GitOps needs an unscoped
token". (If the node that answers hasn't compared its own `[gitops]` with
the cluster's yet, there's no row, as on a cluster without GitOps.) See
[GitOps](12_operations.md#gitops).

When the cluster declares failover addresses, `wtf` asks the leader who holds
each. An address nobody holds is an `address-unheld` critical, with the
leader's reason: no eligible node, and each node's own reason (a rootless
Bun, no interface on the address's segment, an ingress that isn't ready). An
address another device answered for when a node probed it is an
`address-conflict` critical naming that device's MAC; the cluster doesn't
fight it, so pick another address or move the device. A held address is
watched too: every 30 seconds the other ingress nodes probe it, and a device
answering that isn't the holder is an `address-intruder` critical, naming the
device and the node that heard it; for 30 seconds after a move another cluster node's answer doesn't count.
Those nodes also send the address a plain HTTP request; when none gets an
answer from the holder, and at least two checked, it's an
`address-unreachable` critical, and a warning when only some don't or only
one node checks, with each node's error. With every address held and
reached, the `addresses` OK row says so. See
[An address that moves](03_networking.md#an-address-that-moves).

For `tls = "acme"` routes, `wtf` reads the cluster's ACME state. An account
the leader can't create or open (a contact the CA refuses, a directory it
can't reach, no master key to seal it with) is a critical `acme-no-account`
with the reason. A host with
no certificate whose last order failed is a critical `acme-no-certificate`
naming the CA's error: its clients get the cluster CA's certificate and warn.
The leader renews in the CA's suggested window or two-thirds of the way
through a certificate's life, so a certificate a third of its remaining life
past that point is an `acme-renewal-overdue` warning, and one with seven days
or less left is a critical `acme-expiring`. `relish acme` shows each
host's dates and last failure. A token scoped to some apps or namespaces
reads only its own apps' hosts and nothing about the account. With one, a
host's own failure and dates are still judged, `acme-no-account` is never
raised, and in place of the OK row the `acme` row is UNKNOWN: "the ACME
account needs an unscoped token". Run `wtf` with an unscoped token when a
first certificate doesn't arrive. See [Ingress](03_networking.md#ingress).

`wtf` asks every node what its council backup loop is doing. A node with
`[cluster.backup]` set whose loop can't run (no master key, or a destination
the object store can't open) is a critical `backup-disabled` finding with the
reason. The leader's last export failing, or no node having exported for three
intervals, is a `backup-failing` warning. One council member without
`[cluster.backup]` while others have it is a `backup-not-configured` warning.
With no member configured, the `backups` OK row says backups aren't
configured; otherwise it says the leader is exporting. With no leader
observed, there's no `backups` row. See
[Backing up the council](12_operations.md#backing-up-the-council).

`wtf` also asks every node for its own view of the council, because a split
brain looks healthy from either half. It reports CRITICAL when a node is
fenced out of a council `relish council recover` replaced, when nodes serve
different recovery epochs, or when more than one node is named leader. Each
finding names the nodes and the way back (`relish council re-enrol`, see
`operations`). A voter that doesn't answer is a warning while quorum holds,
naming the missing voter, and CRITICAL once quorum is gone. A voter that
answers but has applied more than 100 log entries fewer than the others is a
warning too: it counts towards quorum but isn't applying the log, which is
what a voter whose disk filled up looks like. `relish council status` shows
the same comparison as a table.

For the image registry, `wtf` warns (`registry-redundancy`) when a node's
registry isn't listening, peers can't reach it, or some layers have fewer live
copies than `[images] redundancy` asks for. Heal fixes the last on its own
within a minute or two. A one-node cluster can't hold a second copy of
anything, so there `wtf` says so under OK instead (`one node: Pickle keeps one
copy of each layer; add a node for redundancy`), and `relish status` doesn't
count it as a problem. A *lost* image is worse: some layer it needs has no
live copy anywhere, so nothing can pull it. That's a CRITICAL
`registry-lost-images` finding listing each `repository:tag`, and the only fix
is to push the image again (or bring back the node that held it). `relish
status` prints the same list on one line. See `images-and-volumes`.

`relish inspect <app>` uses the same relay to list every instance of an app on
every node, with the node it runs on, under a `desired` vs `running` replica
count. A node that doesn't answer, or that gossip already considers dead, gets
a warning line naming it instead of silently shrinking the list. An app its
namespace quota keeps unplaced gets a `Blocked:` line with the quota it would
break (see `deploy-an-app`), and `wtf` reports it as a `quota-blocked` warning
rather than a generic under-replication.

An app that has been through a recovery rehearsal gets a `Rehearsed:` line
with how the last one went, when, the recovery point it restored and whether
its scratch copy is gone (see `images-and-volumes`), and `wtf` warns with
`rehearsal-failed` when that one failed:

```text
  Rehearsed: failed (wrong_key), started 2026-12-27T10:02:11Z, recovery point 2026-12-27T03:00:00Z; scratch copy removed (rehearsal 5f0c2a9d81e4b7c3)
```

An app the scheduler could place only in part gets an `Unplaced:` line saying
how many of its replicas found a node and why the rest didn't: no ready node,
no node with its required labels, none that can enforce its needs or run its
host binary, or no room. `relish apps` prints the same reason, and `wtf`
reports it as an `unschedulable` warning with that reason (see
`deploy-an-app`).

A replica placed on a node gossip calls suspect or dead is a different
matter: it may still be running there, and nobody can see it. That's typical
of a network partition, and of an app pinned to the node with a required
label, which the scheduler keeps where it is because no other node may take
it. While such replicas make up what an app is missing, the app is
`unknown`, not `down`, and isn't counted as unschedulable. `relish status`
names where they were last seen on its `apps` line, `relish apps` prints the
same as the reason, and `wtf` reports a `replicas-unknown` warning instead of
`unschedulable`:

```text
apps     3: 2 running, 1 unknown; ledger: 1 replica on gym-3, state unknown since 2026-12-08T13:41:40Z (node unreachable)
```

The time is when the node you asked first saw `gym-3` stop being alive. Look
at the node and the network to it, not at the app's labels or capacity.
`unschedulable` is kept for a real shortfall: replicas that have no node at
all.

`wtf` asks every node directly, so a node cut off from the cluster may still
answer it and say the replica runs. On a node gossip calls dead, `wtf`
doesn't count that replica, because the cluster can't use it.

`relish inspect` and the Brioche dashboard read it the same way. `inspect`
counts such replicas as unknown and names their last-known node instead of
printing `Unplaced:` for them (`-o json` lists them under `unseen`):

```text
App: ledger (namespace default)
  Replicas:  1 desired, 0 running, 1 unknown
  Placed:    gym-3 1
  Unknown:   1 replica on gym-3, state unknown since 2026-12-08T13:41:40Z (node unreachable)
```

The dashboard's app table and the app's page show `unknown` with the same
line under it, not `down`.

The scheduler still records such an app as short, since it can't move the
replica elsewhere. Every reader of that record treats it as detail, not as
the app's state. `relish apps ledger` prints the app as unknown, not
unschedulable:

```text
ledger (namespace default) is unknown: 1 replica on gym-3, state unknown since 2026-12-08T13:41:40Z (node unreachable); can't move it elsewhere: no ready node has its required labels
```

`relish agent explain --placement ledger` leaves `unplaced_reason` null and
says the same in `unknown`, with the node under `unseen` and the scheduler's
reason, `no_label_match`, in `cannot_move_reason`. The scheduler's own event
in the timeline reads `default/ledger is unknown: 1 replica on gym-3, which
the leader can't reach; can't move it elsewhere: ...`, and its
`placement.short` decision names the node under `unreachable`.

An app whose current spec failed to roll out on a node is marked
`RolloutFailed`: the leader holds its other nodes on the previous version and
won't try the failed spec again. `wtf` reports it as a `rollout-failed`
warning naming the node and the reason, and `relish apps` prints the same
line. Applying a different spec (a scale change counts), or `relish rollback`,
clears it; applying the same spec again doesn't (see `deploy-an-app`).

A node that left the cluster in the middle of a rollout step keeps the step,
and with it part of the rollout's budget, so the rest of the rollout waits.
`wtf` reports it as a `rollout-waiting` warning naming the node: bring it
back, or retire it with `relish decommission-node` so its replicas move and
the step ends. An app with a `[standby]` starts empty then, so the warning
names its failover first.

An instance whose binary isn't on its node, or isn't executable, is `failed`
with the reason, such as `binary not found: /usr/local/bin/ghost-server`.
`relish apps NAME` prints it under the instance table, and `wtf` reports a critical
`launch-failed` finding naming each instance, its node and the reason, in place
of a generic under-replication (see `deploy-an-app`).

When a node dies, an app pinned to it has nowhere to go, so it also reports
`replicas-unknown` while its replicas may still run there (`unschedulable`
or `under-replicated` for a real shortfall) and, if it serves traffic,
`no-backends`. `wtf` ties them to the node: the `node-dead` finding gets a
`strands app api/default (pinned to it)` line for each such app, and each of
the app's findings ends with `caused by node node-3, which is dead: ...`, its
next step starts with the node, and it sorts after every finding of its
severity that has no cause. `replicas-unknown` already names the node and
what to do, so it gains only the `cause`. `--short` adds a `caused by:`
line, and `--output json` carries `cause` and `strands` (see
`working-with-an-ai-agent`). The ids don't change. A `cause` looks like
`{"id": "node-dead", "affected_resource": "node.node-3", "relation":
"pinned"}`, and `relation` is one of `pinned` (no live node has the app's
required labels), `no_other_placement` (no other node can take it, for room
or another reason), `volume_home` (the node holds its volume) or
`awaiting_replacement` (the scheduler will move it soon). `relish agent
diagnose` gives each such finding `relish nodes --unhealthy` as its first
next step, and starts its answer's `next` with the node that causes the most.

A forced drain is linked the same way, with the relation `forced_drain`
(see [cordons and drains](#cordons-and-drains)).

A Smoker fault is linked the same way. An app a fault acts on, as its target
or as the caller a `delay` or `partition` is limited to with `--from`, gets a
`fault-on-app` warning: "calls from web to api are delayed 300 ms by fault 4,
injected by dana at 2026-12-09T07:00:00Z, for 30 m (20 m left)". The
cluster-wide `active-faults` warning lists every fault with its namespace,
start and duration, and names the apps in `strands`. An app finding the fault
explains (a crash loop or missing replicas after a `kill`, throttling under
a `cpu` fault, an alert under any of them) ends with `caused by a fault: ...`
and carries a `cause` with `"id": "fault-on-app"` and `"relation":
"fault"`; `relish agent diagnose` gives it `relish fault list` as its first
step. A fault doesn't explain an app that can't be placed or launched, so
those keep no cause. `relish wtf --app web` keeps the faults on web and its
calls, and none of the others.

`cpu-throttling` reads each instance's stored CPU throttling counters
minute by minute, as kubernetes-mixin's `CPUThrottlingHigh` alert does: "web
throttled 38% of periods in the last 5 m, 25% or more for 15 m; CPU limit
250m". It's a warning only when the share over the last 5 minutes has stayed
at 25% or more for 15, so a burst raises nothing, and it clears within 5
minutes of the throttling stopping. An app that no longer runs on a node,
because you deleted it or it moved, drops out of that node's counters at
once, so a deleted app is never named. It's never critical. While a CPU
autoscaler on the app has room to add replicas, it isn't raised at all, and
its OK row says so (why: `observability`). `fault-on-app` is why an app
misbehaves, so `relish agent context` ranks it with the other causes, ahead
of `no-backends` or an alert on the same app, and points `next` at `relish
fault list`. Throttling ranks with the symptoms, as an alert does: a
critical on the same app keeps its own step, a crash loop's step answers
it, and its own step is `relish metrics web --name
process_cpu_throttled_percent`.

With a token scoped to some apps or namespaces, each node answers with the
counters of that token's apps only, so the `cpu-throttling` row, and the
`latency-knee` row below, say nothing about anyone else's.

`latency-knee` reads each instance's stored latency histogram over the last
20 minutes, adds an app's instances up minute by minute and groups the
minutes by request rate, as `relish metrics web --by-load` does: "web p99
rose to 995.0ms at 85.00 req/s and up, 40x its 24.9ms at 30.00 req/s". It's
a warning when the busiest rate band holds 3 or more whole minutes, its rate
is at least 1.5 times the quieter half of the minutes', and its p99 is at
least 100 ms, 3 times the quieter half's and twice what the extra load
explains. So a steady load, one slow minute, a fast app and latency that
merely grows in step with load raise nothing. A histogram whose name says
neither `_seconds` nor `_milliseconds` isn't judged, since the 100 ms floor
needs a unit. Its details list every band's p99, and its next step is
`relish metrics web --by-load`. `relish agent context` and `relish agent
diagnose` run the check too.

### Cordons and drains

`wtf` reads the cordon record, as `relish nodes` does, and each draining
node's drain, as `relish drain status` does. A cordon is something someone
did on purpose, so by itself it's an OK row, not a warning. The row names
every reason the node is held for and who set each: an operator, a drain, the
bun upgrade, the OS rollout or a node-drain fault.

```text
cordons  ok  node node-2 is cordoned by an operator (set by alice at 2026-12-19T10:00:00Z) and by the bun upgrade (set by upgrade up-1 at 2026-12-19T10:02:11Z): it takes no new work (relish nodes, relish upgrade status)
```

A drain that's still moving work is an OK row too, and so is a drained node
waiting for its maintenance:

```text
cordons  ok  node node-3 is draining (started by alice at 2026-12-19T21:28:45Z, times out 2026-12-19T21:58:45Z): 2 replicas still moving, 1 replica still stopping; `relish drain status node-3` follows it
cordons  ok  node node-3 is drained and stays cordoned (started by alice at 2026-12-19T21:28:45Z): do the maintenance, then `relish uncordon node-3`
```

A drain an [OS rollout](17_appliance.md) started says so, and its row is
about what the rollout does next, because that drain isn't yours to force
or to end with `relish uncordon`:

```text
cordons  ok  node node-3 is draining (started by OS rollout os-3 at 2026-12-19T21:28:45Z, times out 2026-12-19T21:58:45Z): 1 replica still moving, 1 workload that can't move; OS rollout os-3 reboots node-3 once everything it waits for is off it, with what can't move still on it, and uncordons it after (`relish os status`)
cordons  ok  node node-3 is drained (started by OS rollout os-3 at 2026-12-19T21:28:45Z): OS rollout os-3 updates and reboots node-3, and uncordons it after (`relish os status`)
cordons  ok  node node-3 is being updated by OS rollout os-3 (its drain: started by OS rollout os-3 at 2026-12-19T21:28:45Z, timed out 2026-12-19T21:58:45Z; no fresh report from node-3 yet): the rollout uncordons it once it's back (`relish os status`)
```

The last row is a node in the middle of its update: it has stopped
reporting, and its reboot may outlast the drain's timeout. That's the
rollout running, so it's no warning. After `relish os resume --skip-drain`
the row says the rollout `was told not to wait on this drain`.

A drain counts the replicas moving cold off its node: the ones it moves
itself (`--move-volumes`), and any move of yours off the node that has
activated. With one, the row says where it's going and how far its move has
got, in the phase's name from `relish move status`:

```text
cordons  ok  node node-3 is draining (started by alice at 2026-12-19T21:28:45Z, times out 2026-12-19T21:58:45Z): 1 replica moving cold to node-1 (source-fenced); `relish drain status node-3` follows it
```

A drain becomes a warning when it needs you to decide something:

- `drain-blocked`: workloads on the node can't move, because each keeps its
  data in a managed volume or a host path there. A drain never stops them
  by itself, so it can't finish. The details list each one with its reason
  as the API names it (`managed_volume`, `host_path`). An OS rollout's
  drain never raises it: the rollout doesn't wait for such a workload,
  which stays on the node through the reboot, and the row above says so.
- `drain-waiting`: the drain would move a replica, but no other node can
  take its replacement: a required label only this node has, no room
  elsewhere, or every other node cordoned or down. The replica keeps
  running where it is and moves by itself once a node can take it. The
  details list each one with the scheduler's reason. The ways on are to
  give another node what the reason names, to stop the replica with `relish
  drain NODE --force` (its app then runs short until you uncordon the
  node), or `relish uncordon`. `--force` stops what waits when it runs, so
  on a drain that's already forced the next step says to run it again. An
  OS rollout's drain never raises it.
- `drain-timed-out`: the timeout passed with work left. Nothing was stopped
  and the node stays cordoned. The details list what's left: blocked
  workloads, replicas still moving, waiting for a node or stopping, and job
  runs holding work.
  For an OS rollout's drain it means the rollout has paused on the node,
  and the next step is the rollout's: `relish os status`, then `relish os
  resume` for a fresh timeout, `relish os resume --skip-drain NODE` to
  reboot without waiting, or `relish os abort`. The rollout stays paused
  until you do one of them, so the warning stays too, even after the work
  the drain timed out on has moved and the node reads as drained. A timeout
  that passes while the rollout is updating the node, or with only
  workloads that can't move left, pauses nothing, and there's no warning.
- `drain-forced-stops`: `relish drain --force` stopped the workloads that
  couldn't move, and holds them stopped until you uncordon the node. While
  the node is still stopping one, its line says `stopping: ... forced, its
  data left in place`; once it has stopped, `stopped: ... stays stopped
  until uncordon`. A replica it stopped because no other node could take it
  (`no_node`) keeps no data on the node: its lines say `no other node could
  take it` with the scheduler's reason, and the next step says its app runs
  short until the drain ends.

- `drain-move-unfinished`: a move off the node is `recovery-required`: its
  target keeps the replica and keeps trying it. Such a move holds the
  drain, whoever asked for it, so the drain doesn't report drained until
  you resolve it. The next step names `relish move status ID` and `relish
  move resolve ID`
  ([moving a replica](12_operations.md#moving-a-replica-to-another-node)).
- `drain-move-released`: a move off the node was released (its target was
  lost, or you resolved it) and nothing has moved the replica since. It
  doesn't hold the drain, which can read `drained`. It's a warning all the
  same, in place of the "do the maintenance" row, because the copy the
  move set aside on the node may be the replica's last good one. The details
  say where in the sentence `relish drain status` prints: `released
  default/db replica 0 (move m4): don't wipe node-3 until you've checked db#0
  has its data elsewhere; its last good copy was set aside as
  /data.move-tombstone-m4-e1 on node-3; `relish volumes` lists it if it's
  still there`. Nothing has looked for the copy on the node, so check with
  `relish volumes`. Nothing has read the replica's data either, and a
  replica can run healthy on an empty volume, so don't go by `relish
  status`: look at the data. Every other drain warning on the node carries
  that line too.

Each cold move has a `cold:` line in a drain warning's details. One the
drain didn't ask for says who did: `cold: app web/default replica 0: move m5
to node-1 is active, requested by alice`.
- `drain-move-stuck`: a cold move has had no progress recorded for longer
  than the leader allows its phase: ten minutes before activation, ten for
  the target to start the replica, fifteen for it to turn healthy. A move's
  clock restarts when its phase changes and when the leader records
  progress (a volume's copy, or the hashing before it), so a big volume
  that's still copying isn't stuck. The details name the phase and the
  time: `is source-fenced, with no progress recorded for 14m`. The leader
  cancels the move or marks it `recovery-required` at those deadlines by
  its own count, which a new leader starts again, so this shows after a
  change of leader, or when the leader can't write.

A replica that's moving cold never counts as blocked. Every drain finding
lists each one on a `cold:` line, as `relish drain status` does: `cold: app
db/default replica 0: move m4 to node-1 is source-fenced`, or `no move yet:`
and why before its move is requested: the council's reason for refusing one
(`app default/db already has 1 replica(s) moving, and may have 1 down at
once`), or `the leader is finding a node to move it to`. With one replica
moving cold, the row and the "left" line give the same reason.

The details also name each job run whose chunks went back to the queue while
the node is still stopping their tasks.

```text
$ relish wtf --short
Summary: 0 critical, 1 warning, 0 unknown, 17 OK
WARNING [drain-timed-out] node node-3's drain timed out with work left; it stays cordoned (node.node-3)
  next: the timeout stopped nothing, and what can move carries on: `relish drain status node-3` lists what's left; `relish drain node-3 --force` stops what can't move and leaves its data on the node, or `relish uncordon node-3` gives up the drain
```

An app a forced drain stopped still reports `under-replicated`, and
`no-backends` if it has no other replica. `no-backends` stays critical: the
service is down for its callers whoever stopped it, as it is under a `kill`
fault. What changes is that each finding says the drain did it. It ends with
`caused by a forced drain of node node-3 (started by alice at ...)`, carries
a `cause` with `"id": "drain-forced-stops"` and `"relation": "forced_drain"`,
and its next step is `relish uncordon node-3`, not the app's logs. The
drain's own finding names the apps in `strands`. If forced drains of two
nodes stopped the app's replicas, the finding names both.

That holds when the drain explains the whole finding: the app is short by no
more replicas than drains stopped, or, for `no-backends`, drains stopped
every replica it wants. An app with one replica force-stopped and another
crashing is short for two reasons. Its finding keeps its own next step and no
`cause`, and gains a line: `a forced drain of node node-3 (...) holds 1 of
its replicas stopped until relish uncordon node-3; that explains part of
this, not all of it`. `relish wtf --app db` leaves
the node's finding out and keeps the cause on the app's. `relish agent
diagnose` gives all of them `relish drain status node-3` as their first
step.

With no node cordoned there's no `cordons` row. The check needs an unscoped
token, like `relish nodes`; with a namespace-scoped one the row is UNKNOWN
and says so. A node whose drain couldn't be read makes the row UNKNOWN too,
naming the node, and that node gets no OK row. A node that has stopped reporting to the leader is asked for its
drain, but its other cordons aren't shown until it reports again.

### If a node dies

Three replicas look safe. They aren't if all three sit on one node, or if
the two nodes left after one dies have no room for the third. `relish
inspect` and `wtf` answer the question directly: what happens to this app
if one node dies?

The leader works it out. Its scheduler runs its own placement pass with the
node taken out, once for each node, so the answer is the one it would give
if that node really went: the same labels, the same room on each node, the
same namespace quotas, and the same rule that a volume app waits for the
node holding its data. Asking moves nothing and reserves nothing.

`relish inspect` prints a line for each node the app runs on:

```text
$ relish inspect web
App: web (namespace default)
  Replicas:  2 desired, 2 running
  Placed:    node-1 1, node-2 1
  Node loss: if node-1 dies: it keeps serving on 1 replica, and node-3 takes the replacement
             if node-2 dies: it keeps serving on 1 replica, but no node can take 1 replacement: no node has room
```

Four things are told apart, because they fail apart. An app can keep
serving and still not get its replica back: here, node-2's replica has
nowhere to go. A volume app's replica waits for its node, `the only copy of
its volume is there`, whatever room the others have. And when the node is
the council's only voter (or one of two), the line ends `nothing can be
rescheduled until the council has a majority again`, since the leader can't
commit a placement without one. The replicas left keep running, but a minute
after the leader goes each node routes only to the replicas on itself: no
leader renews the lease on its view of the others. So "keeps serving" then
means through the nodes that run a replica. `inspect` adds a `Council:` line
when the app runs on such a node. A council of three voters keeps its
majority without any one of them.

A daemon set's line ends `and a daemon set needs no replacement`, and its
JSON `replacement` is `not_needed`. A daemon set runs one copy on each node
that passes its filter, so the dead node's copy goes with it and nothing
starts in its place: on three nodes, losing one leaves it at 2 of 3 until
the node comes back. That's the app as you declared it, not a shortfall.

A volume app with a `[standby]` is judged by the leader's own failover
rules. Its standby takes over when it holds a whole copy whose failover
can't lose more than the app's `max_loss`, the app doesn't say `failover = "manual"`, the standby isn't
held back, the home isn't cordoned, draining, or held by an OS rollout or
an upgrade, the standby is alive and can fence the app's writer, and the
council keeps its majority to commit the failover. Then the line says when
it comes back, and what it loses:

```text
  Node loss: if node-1 dies: it stops serving: every replica is there, and node-2, its standby, starts it at least about 2m later, once gossip calls node-1 dead and the leader fails it over, losing up to the last 5m of writes (the copy there is 1m 40s old now)
```

The two minutes are the least the leader waits: gossip must call the node
dead first, and the leader fails over at most two apps at a time, so
several apps of one node come back one pair after another. The app's own
start comes on top. The copy's age is counted to now, as if the node died
this moment, while the leader counts it to when it last heard from the
node, so a copy right at the edge of its window may go either way. If the council's voters aren't known, the line doesn't
promise a failover and says so. Otherwise the replica waits for its node, and
the line names every reason the standby doesn't take over, then the
`relish volumes failover` that would start it by hand when there's a copy
to start from:

```text
  Node loss: if node-1 dies: it stops serving: every replica is there, and its replica there waits for node-1 to come back: its standby doesn't take over, as the app says failover = "manual"; `relish volumes failover db` starts it on node-2 by hand, from its 1m 40s old copy
```

A standby still stops the app for those minutes, so it doesn't meet
`survive_node_loss` below: that goal means it keeps serving.

Say what you expect, and `wtf` checks it for you. Two goals go under
`[placement]`, one line each:

```toml
[app.web]
image = "nginx:1.27"
replicas = 3

[app.web.placement]
survive_node_loss = true   # keep serving, and get every replica back, whichever node dies
spread_across = "zone"     # the same, for losing every node with one value of the zone label
```

`survive_node_loss` holds when, for every node the app runs on, it keeps
serving and the survivors take every replacement. `spread_across` holds
when its replicas span at least two values of the label and it comes through
losing all the nodes with any one of them. Replicas that share a zone fail
it however many nodes they're on. A node without the label doesn't count as
a zone of its own: the goal is unknown until you label it.

A goal is something `wtf` checks, not something the scheduler places by.
Declaring one restarts nothing, and the scheduler won't move replicas to
meet it; `required` and `preferred` labels do that. A goal the cluster
can't meet is a warning, one line per loss it doesn't come through. Its next
step names what closes the gap for those losses, and the council only when
its majority is one of them:

```text
WARNING [resilience-goal-unmet] app default/web doesn't meet its goal spread_across = "zone" (app.web/default)
  every replica is in zone=a
  next: `relish inspect web` shows what losing each node does; more replicas, nodes with room, nodes with the label close the gap
```

A goal that holds says what it takes on trust on its `Goal:` line in
`inspect`: `met, if the nodes left can still get nginx:1.27`. A replacement
has to get the image from somewhere, and where its copies are isn't checked
here (`registry-redundancy` reports images with too few copies). If the
replacement can't be decided at all, as when the leader's pass is full and
leaves the app to the next one, the goal is unknown, unless another loss
already fails it.

Apps without a goal raise nothing, because one replica may be exactly what
you meant. They count towards the `resilience` OK row, `apps that keep
serving whichever node dies: 4 of 6`, which names up to ten of the ones a
single node would stop, and apart from them the ones that would stop only
until their standby takes over.

The answer is honest about what it can't see. If any member isn't alive or
hasn't sent the leader a fresh report, the whole assessment is UNKNOWN and
says which node: there's no way to say what losing a node does while
another is already in doubt. If the council still places a replica on a node
gossip has already forgotten (it does that a minute after the node dies), only
that app is unknown, naming the node, and the rest are assessed as usual.
That goes for an app with a standby too: while its home is forgotten, the
assessment promises no failover for it (the leader's own failover rules
still decide what happens). `wtf` gives it its own UNKNOWN row and leaves it out of the OK row's count:

```text
UNKNOWN [resilience] app.web/default: app default/web: node-4 holds a replica but sent no fresh report, so whether it still runs is unknown
```

`inspect` prints `Node loss: unknown (...)` with the same reason, and each of
its goals as `unknown`. It counts placed replicas, not healthy ones
(the other checks report replicas that are placed but failing). It doesn't
look at image copies (`registry-redundancy` does), nor at volume archives
in the object store, so a volume app without a standby waits for its node.
The check needs an unscoped token, like `relish nodes`.

The leader runs one assessment at a time. A question asked while one runs
gets that one's answer, and one nobody waits for any more stops early, so
an agent polling `relish wtf` costs one at a time. On 50 nodes running 500
apps of three replicas it took 0.4 s on a debug build on our Mac Studio.

`relish inspect -o json` carries the whole answer: `resilience` holds one
entry per namespace with the app's name (its `losses`, each with `serving`,
`replacement`, `data` and `council_keeps_quorum`, and its `goals`, each
with its `verdict` and `caveat`; a standby's `replacement` is `fails_over`
with `onto`, `after_secs` and `max_loss_secs`, or `waits_for_volume` with
`no_failover` and `by_hand`, and its `data` is `standby_copy` with the
copy's age), `resilience_error` says why the leader
couldn't assess when it couldn't (and `resilience` is then `null`), an app's
own `unknown` says why that one app couldn't be assessed (its `losses` are
then empty), and
`council` has the voters, the ones answering and the majority. A standalone
agent leaves all three out. `GET /v1/resilience` answers the same for
every app.

### A runc that loses exec exits

runc 1.3.0 to 1.3.5 and 1.4.0 to 1.4.1 can lose the exit of a `runc exec`
command that finishes in a millisecond or so
([runc#5208](https://github.com/opencontainers/runc/issues/5208)): the
command has ended, and runc waits for it for ever. Ubuntu 24.04 ships 1.3.4,
and Ubuntu 26.04 ships 1.4.0. The appliance doesn't use Ubuntu's runc: it
builds a pinned upstream release with the fix, so an appliance node never
has this row. On a Linux server, Reliaburger works around it. When a
command stays a zombie under runc for 2 seconds, `relish exec` and `relish
test` get its exit code and output anyway, and the node's log says so each
time:

```text
bun: runc missed the exit of an exec in default__redis-0; its owner answered with the command's own exit (runc#5208, #2881); runc 1.3.6 or 1.4.2 fixes it
```

Bun also logs a note when it starts on such a runc, and `wtf` names the
nodes in its `runc` row. It's an OK row, not a warning, because nothing
needs doing now:

```text
runc  ok  node-1, node-2: runc 1.3.4 can miss a fast exec's exit (runc#5208, https://github.com/opencontainers/runc/issues/5208); Reliaburger works around it; upgrade to runc 1.3.6 or 1.4.2 (or later) when your distro ships it
```

Upgrade runc when your distribution ships 1.3.6, 1.4.2 or later. A node on
any other runc gives no row.

### Every finding

Each finding has a stable id. `relish agent explain <id>` prints what it
means, the numbers that decide it and the line of code that does (see
`working-with-an-ai-agent`).

| Id | Severity | Means |
|----|----------|-------|
| `unreachable-nodes` | critical | A node's Bun API didn't answer |
| `node-dead` | critical | Gossip marks a node dead or suspect |
| `version-skew` | warning | Nodes run different `bun` builds |
| `os-update-failed` | warning | An appliance couldn't update its OS; the rollout stopped there |
| `os-skew` | warning | Appliances run different OS versions |
| `council-recovery-split` | critical | Two recoveries claimed one epoch; both councils fenced themselves |
| `council-fence-unpersisted` | warning | A recovery fence couldn't be written to disk |
| `council-fenced` | critical | Nodes belong to a council `relish council recover` replaced |
| `council-epoch-split` | critical | Nodes serve different recovery epochs |
| `council-voter-lagging` | warning | A voter answers but has applied more than 100 fewer log entries |
| `council-retired-identities-nearly-full` | warning | 90% of the 65,536 retired node identities are used |
| `council-multiple-leaders` | critical | More than one node is named leader |
| `no-leader` | critical | The council has no leader. After 60 s, service calls and ingress routes with no instance on the same node fail ([why](03_networking.md#when-the-council-has-no-leader)) |
| `quorum-loss` | critical | Fewer than a majority of council members answer. After 60 s without a leader, service calls and ingress routes with no instance on the same node fail ([why](03_networking.md#when-the-council-has-no-leader)) |
| `council-member-down` | warning | A council member is missing, quorum holds |
| `active-faults` | warning | Smoker faults are active; `strands` names the apps they act on |
| `fault-on-app` | warning | A Smoker fault acts on this app or its calls: what, who, when and for how long |
| `drain-blocked` | warning | A node is draining and workloads on it can't move (a managed volume or a host path); the drain can't finish by itself ([draining](12_operations.md#taking-a-node-out-of-service)). Never raised for an OS rollout's drain, which doesn't wait for them |
| `drain-waiting` | warning | A node is draining and no other node can take a replacement for a replica it would move (a required label, no room, every other node cordoned or down); the replica stays and the drain can't finish until a node can, `relish drain --force` stops it (its app then runs short), or `relish uncordon`. Never raised for an OS rollout's drain |
| `drain-timed-out` | warning | A drain's timeout passed with work left; nothing was stopped and the node stays cordoned. For an OS rollout's drain, raised while the rollout is paused on the node, until `relish os resume` or `relish os abort` |
| `drain-forced-stops` | warning | A forced drain holds replicas stopped until the node is uncordoned: ones whose data is on the node, and ones no other node could take, whose apps run short meanwhile; `strands` names their apps |
| `drain-move-unfinished` | warning | A move off a draining node is `recovery-required`; it holds the drain, whoever asked for it, until `relish move resolve` |
| `drain-move-released` | warning | A move off a draining or drained node was `released` and is still its replica's latest move; it doesn't hold the drain, but the copy it set aside on the node may be the replica's last good one, so don't wipe the node until you've checked the replica has its data elsewhere |
| `drain-move-stuck` | warning | A cold move a drain waits on has had no progress recorded for longer than the leader allows its phase (10 minutes before activation or to start, 15 to turn healthy) |
| `disk-high` | warning, critical | A filesystem is 85% full (critical at 95%) |
| `export-failing` | warning | A node can't export its logs or metrics, so their caps and retention are on hold |
| `image-collection-failing` | warning | A node's image collection keeps failing or being refused, so it removes no unpacked image; the finding says how many bytes the node's unpacked images take, counted as `du` counts them |
| `volume-orphaned` | warning | A managed volume no app claims any more (its app was deleted, dropped it from its spec, or keeps its volume on another node) holds disk on its node; the finding names the node, the size and the `relish volumes delete` command that removes it. A copy a move left half-moved on its target (`<volume>.move-orphan-<id>`) is one, and its reason names the move. A move's tombstone isn't one: `relish volumes` lists it as `tombstone` |
| `move-tombstone-kept` | warning | A node holds the tombstone of a move that didn't complete: the move was `released` or is `recovery-required`, so the node keeps the old copy until you remove it, and it may be the replica's last good one. The finding names the move, the volume, its node and size, and the `relish volumes delete` command, for once you've checked the replica has its data: it can run healthy on an empty volume, so its health isn't the test. A failover's or a restore's tombstone says so, since it may hold writes the new copy doesn't have. A tombstone its node's drain already names (`drain-move-released`, `drain-move-unfinished`) isn't reported again ([remedy](12_operations.md#moving-a-replica-to-another-node)) |
| `volume-owed-copy` | critical | A cold move or a failover handed a managed volume to a node and its copy isn't live there, so the node won't make the volume empty and the app doesn't start there. The finding names the move to follow with `relish move status`, and the `relish volumes delete` that accepts an empty start once the app is stopped and the council no longer lists the move |
| `move-fence-blocked` | critical, warning | A node's move fence keeps it from acting on placements: critical when `move-fence.json` can't be read, a warning while the leader's answers name a council the fence has left (the node follows that council after about a minute) ([remedy](12_operations.md#moving-a-replica-to-another-node)) |
| `cert-expired` | critical | A certificate has expired |
| `cert-expiring` | warning | A certificate expires within 14 days without healthy rotation |
| `registry-lost-images` | critical | No live node holds every layer of an image |
| `registry-needs-mtls` | warning | A plaintext cluster's registry can't replicate |
| `registry-redundancy` | warning | A node's registry is down, unreachable or under-replicated |
| `api-listen-misses-advertise` | warning | A node's API listens on an address (loopback, say) that doesn't cover its advertise address, so peers and its own image pulls can't reach it |
| `token-expired` | warning | An API token has expired (not one `relish mcp` made) |
| `token-expiring` | warning | An API token expires within 14 days (not one `relish mcp` made) |
| `admin-token-old` | warning | An admin token's secret is over 90 days old |
| `environment-overrides-context` | warning | `RELIABURGER_ENDPOINT`, `RELIABURGER_TOKEN` or `RELIABURGER_CA_CERT` is set and differs from the saved context, so relish uses it instead ([how relish connects](10_security.md#how-relish-connects)) |
| `namespace-isolation` | warning | A node can't keep namespaces apart |
| `gitops-plaintext-secret` | warning | A secret is plaintext in the GitOps repository |
| `gitops-local-config` | warning | A node's own `[gitops]` is ignored |
| `gitops-config-unreadable` | warning | A node can't unseal the GitOps credentials |
| `address-unheld` | critical | No node holds a failover address |
| `address-conflict` | critical | Another device answers for a failover address |
| `address-intruder` | critical | Another device answers for a failover address a node holds |
| `address-unreachable` | warning, critical | Other nodes get no HTTP answer from a held failover address |
| `acme-no-account` | critical | The leader can't create or open the cluster's ACME account |
| `acme-no-certificate` | critical | A `tls = "acme"` host has no certificate and its last order failed |
| `acme-renewal-overdue` | warning | An ACME certificate passed its renewal point a third of its remaining life ago |
| `acme-expiring` | critical | An ACME certificate has 7 days or less left, or has expired |
| `backup-disabled` | critical | A node has `[cluster.backup]` but its backup loop can't run |
| `backup-not-configured` | warning | One council member lacks `[cluster.backup]` while others have it |
| `backup-failing` | warning | The leader's last backup failed, or none for 3 intervals |
| `policy-broken` | warning | A policy in force can't be evaluated |
| `policy-would-deny` | warning | A committed app or job breaks a deny policy |
| `policy-audit` | warning | A committed app or job breaks an audit policy |
| `crashloop` | critical | An app restarted 3 times in 15 minutes |
| `orphaned-workload-refused` | critical | A host app's process owner died and Bun refused to stop its workload, which runs unsupervised; the finding names the node, the reason and the process group to kill by hand |
| `last-snapshot-failed` | warning | An app stopped on a node, and the node couldn't take the last snapshot of its volumes: what it wrote since the scheduled snapshot before is on that disk alone |
| `no-backends` | critical | A service has no healthy backend |
| `never-ready` | warning | A node gave an instance up: it never passed its health check within its `startup_timeout` |
| `health-flapping` | warning | An instance was withdrawn 4 times in an hour without a restart, so its traffic comes and goes |
| `launch-failed` | critical | The runtime refused to launch an app |
| `sidecar-refused` | warning | An app runs without a sidecar the node refused to start again |
| `sidecar-crash-loop` | warning | An app runs, but a sidecar beside it is in backoff or restarting after 3 or more restarts |
| `sidecar-down` | warning | An app runs, but a sidecar beside it is down short of a crash loop: `not-ready` (failing its own health check), or in backoff or restarting after fewer than 3 restarts |
| `quota-blocked` | warning | A namespace quota keeps an app unplaced |
| `standby-stale` | warning | An app's standby copy is late: too old for the app to fail over by itself within its `max_loss`, or soon to be. While the app's node is silent, the age is the one the copy had when the node was last heard from, as the leader counts it |
| `standby-lost` | warning | An app has `[standby]`, but no node holds its copy |
| `standby-seeding-slow` | warning | An app's standby has been seeding its first copy for longer than its `max_loss` and an hour more |
| `standby-new-volume` | warning | An app was started afresh on another node with a new volume, and its standby keeps the last copy of the old one until you drop `[standby]`; meanwhile the volume it runs on has no standby, also once the app is back on its old node ([how to start over](images-and-volumes#standby-copies)) |
| `failover-needs-recovery` | warning | An app failed over onto its standby, and the new home never started it: the failover holds the app until an operator resolves it |
| `failover-withheld` | warning | An app isn't running, and the leader won't fail it over by itself (`failover = "manual"`, an old or unsettled copy, a cordoned node, or a standby node that can't fence it or whose reports to the leader are overdue) |
| `volume-unprotected` | warning | An app with one replica and a managed volume has no standby, and its node uploads no archives |
| `volume-held-after-recovery` | critical | After a council recovery, a volume app isn't started on a home that doesn't hold its volume: `relish stop` it, then restore and apply it, or apply it to start it empty |
| `volume-home-away` | critical, a warning while a rollout is restarting the node | An app waits for the node holding its volume, which is out of the cluster. If a forced drain stopped the app there, `relish uncordon` comes first, because the drain still holds it. With a usable standby copy, the suggestion is `relish volumes failover`, or to wait for the leader to fail the app over by itself; writing the node off starts the app empty |
| `volume-home-unheard` | warning, critical after a minute | An app that requires a label waits because the node holding its volume is back, but hasn't said yet which labels it has |
| `volume-home-mislabelled` | critical | A replica with no placement waits because the node holding its volume doesn't have a label the app requires. Change `placement.required` to match the node, or put the label back; the app starts there with its data, and you can move it from there |
| `volume-home-unreported` | warning, critical after a minute | An app waits because the node holding its volume hasn't reported fresh state. Every node reports again within seconds of a restart or a new leader |
| `volume-home-not-ready` | warning, critical after a minute | An app waits because the node holding its volume isn't ready, or can't run the app as its spec asks |
| `volume-home-cordoned` | critical, a warning when only a bun upgrade, an OS rollout or a fault holds the cordon | An app waits because the node holding its volume is cordoned. The suggestion is `relish uncordon` for an operator's cordon or drain. The others end their own cordon, and the suggestion names the command that follows them |
| `volume-home-full` | critical | An app waits because the node holding its volume doesn't have room for it. Move another app off the node, or ask for less |
| `volume-home-problem` | critical | An app waits for the node holding its volume for a reason this `relish` doesn't know. The title has the leader's words. If the cluster runs a later release, upgrade `relish` |
| `placement-label-mismatch` | warning | An app with a managed volume runs on a node that doesn't have a label it requires. It stays with its data until you `relish move` it to a node that matches, or change the requirement |
| `replicas-unknown` | warning | An app's replicas are on a suspect or dead node: they may still run |
| `unschedulable` | warning | Some of an app's replicas have no node |
| `under-replicated` | warning | An app runs fewer replicas than it wants; names the move when a cold move is carrying the missing replicas |
| `rollout-failed` | warning | An app's spec failed to roll out on a node |
| `rehearsal-failed` | warning | An app's last recovery rehearsal failed, so its archives may not bring it back; the finding gives the code and whether the scratch copy is gone (see `images-and-volumes`, "Rehearsing a recovery") |
| `rollout-waiting` | warning | A node out of the cluster holds a step of an app's rollout, so the rest of it waits |
| `rollout-waiting-for-drain` | warning | A drain is moving an app's replicas off a node, so the rollout gives the node no step and completes once they've moved |
| `jobs-waiting-on-nodes` | warning | A job run waits because every node that could run it is not ready, retired or cordoned (by an operator, a drain, a bun upgrade, an OS rollout or a node-drain fault); a cordoned node is named with every reason and who set it |
| `resilience-goal-unmet` | warning | An app's `survive_node_loss` or `spread_across` goal doesn't hold: losing a node (or every node of one label value) stops it serving, leaves a replacement with no node, waits for the node holding its volume, or takes the council's majority |
| `deploy-stuck` | warning | A deploy has been active for over 15 minutes |
| `alerts-firing` | warning | An alert is firing |
| `cpu-throttling` | warning | An app ran out of CPU quota in 25% of its periods over the last 5 minutes, held for 15, without a CPU autoscaler that has room |
| `latency-knee` | warning | An app's p99 at its busiest request rates (3 or more whole minutes) is at least 3 times the quieter half of its minutes', twice what the extra load explains and at least 100 ms, over the last 20 minutes |

A wait for a volume's node is critical unless it normally ends by itself. "After
a minute" is how long the current leader has seen the same problem, so a new
leader starts the minute again.

A node that's out of the cluster is critical, because nothing in the cluster
brings it back. The exception is a node that an OS rollout or a bun upgrade is
restarting right now: that's a warning, and the suggestion is to wait. It turns
critical when the rollout pauses or can't be read, when you cordon or drain the
node too, and when the node takes longer than the rollout gives it: 45 minutes
for an OS rollout, 5 for a bun upgrade. `node-dead` stays critical throughout.

When a forced drain stopped an app on a node that's gone, every finding that
names the node puts `relish uncordon` first, before a failover to a standby:
the drain holds the app stopped even when the node is back.

An app that's short of replicas while the leader can't say whether it waits for
its volume's node is an `UNKNOWN` row from `volume_homes`, not a finding. That's
normal for a few seconds after a new leader. Run `relish wtf` again.

## `relish timeline`: what changed, and why did it do that?

A finding tells you what's wrong now. In an incident you also want to know
what changed just before, and why the cluster did what it did. `relish
timeline` answers the first:

```sh
relish timeline --app web --since 15m
relish timeline --since 10m --until 1762560000
```

It merges four sources into one list, newest first: each node's events
(deploys, restarts, health, placement, alerts, faults, cordons, drains,
moves, recovery rehearsals, audited operations), the audit log (applies, policy changes, refused deploys, faults, tokens,
including the ones that have left the events ring), the steps of the OS
rollouts the council keeps (each node's drain, update, reboot and return;
source `os`, kind `os_rollout`; left out with `--app`) and, with `--app`,
the app's deploy history. `--since` and `--until` take a duration or epoch
seconds, and a window covers at most a day; `--limit` (100 by default, at most
500) keeps the newest. Set `--until` to when it broke to see the minutes
before.

Above the list, each source says how much of it was seen. Events live in
memory, the newest 1,024 per node, so on a busy node the start of a long
window may be gone, and the timeline says so instead of showing a quiet hour.
A node that didn't answer is named, and a token that may not read the audit
log gets the rest of the timeline with the audit source marked unknown. `-o
json` prints the same data `relish agent timeline` returns.

An app's spec (`relish history`, `GET /v1/apps/{app}/{namespace}/spec`) shows plain env config such as `WORKERS = "4"` and hides secret-looking values, saying why in `reasons`; `[security] spec_redaction = "all"` hides every value (see `security`).

### Decisions and their rules

Some entries are decisions, with a `rule` and the evidence it compared. The
scheduler, a node's restart loop and the apply path record them at the moment
they decide, because a moment later the evidence is gone: the scores, the
failed probes, the policy that said no. `relish agent explain` reads them
back:

```sh
relish agent explain --restart web-0
relish agent explain --placement web-1 --namespace payments
relish agent explain --placement reports
relish agent explain --refusal web
relish agent explain --rules
```

Each answer gives the rule, what it means, the evidence, the line of code
that decides it and what happened on the same node in the two minutes before.
A decision the records no longer hold comes back with `not_found`, saying how
far back the records reach: unknown, not "it didn't happen". `--placement`
given an app, `reports`, answers for every replica: each one's newest
placement, how many the scheduler wants and has placed now, and why the rest
have no node.

| Rule | Means |
|------|-------|
| `placement.scored` | The scheduler put a new replica on the node running fewest of the app's replicas, then the highest score; the evidence has the score's parts, how many nodes passed the filter and the runner-up |
| `placement.jobs_yield_to_apps` | No node had free room, so a replica went to the node with the most room after apps, where job work gives it back at the next task boundary |
| `placement.daemon` | A daemon set runs on every node that passes the filter |
| `placement.volume_home` | An app with managed volumes went back to the nodes that hold them |
| `placement.short` | Some replicas found no node, and why: the first constraint none met. With `unreachable`, the only ones missing sit on that node, which the leader can't reach: the app is unknown there, not short |
| `placement.quota_blocked` | The namespace quota has no room for the app |
| `placement.drain_moved` | A drain moved a replica off its node: its replacement was placed elsewhere first (that `placement.scored` names it under `leaving`), and the old replica stopped once the app could spare it: it wasn't serving, or enough others were. `stopped` names the replica and the node. A replica dropped because the app was scaled in during the same scheduling pass is recorded here too, though nothing replaced it ([#3194](https://github.com/reliaburger/reliaburger/issues/3194)) |
| `placement.drain_blocked` | The app keeps its data on a draining node, so its replica stays and blocks the drain until `relish drain --force` or `relish uncordon`. Under an OS rollout's drain it's an info line: the replica stays through the reboot and the rollout doesn't wait for it. `blocker` is `managed_volume` or `host_path`; the first four replicas are named and `more` counts the rest |
| `placement.drain_waiting` | A drain would move the app's replica, but the scheduler finds no node that can take a replacement, so the replica keeps running where it is and holds the drain until a node can, until `relish drain --force` stops it (the app then runs short), or until `relish uncordon`. `reason` is the scheduler's (`no_label_match`, `no_room`, `every_node_cordoned` and the rest), `required` the app's required labels when they're the reason, and `waiting` names the replicas. Under an OS rollout's drain it's an info line |
| `placement.drain_forced` | A forced drain stopped a replica that couldn't move. Its data stays on the node, nothing starts it elsewhere, and it starts there again once the drain ends. With `blocker` `no_node` it stopped a replica that waited because no other node could take it (`reason` is the scheduler's): that one keeps no data there, and its app runs that many replicas short until the drain ends |
| `placement.move_target` | A drain started with `--move-volumes` moves a volume replica cold, and the leader chose where: of the nodes that can take it (alive, not draining, retired or cordoned, admitted by the scheduler's filter, holding no replica of the app), the one with the fewest placements. The node the replica's last move was cancelled to sits the request out, unless it's the only one left. The evidence has that count, how many nodes could take it, the runner-up, the move's id under `move` and the node that sat out under `sat_out` |
| `placement.move_no_target` | A drain should move a volume replica cold and no node can take it, so it stays and the drain waits. The evidence gives the leader's reason; recorded once per wait. A replica that has a node to go to and waits for its app's budget, a rollout or another relocation isn't recorded here: `relish drain status` says why it has no move yet |
| `restart.process_exited` | The process exited, so the node restarted it within the restart budget, after the backoff. `exit_code` says what it exited with, when the runtime knows |
| `restart.start_failed` | The runtime couldn't start the instance, so the node cleaned up and tried again |
| `restart.awaits_writer_lease` | The instance stopped, and it runs under a writer lease the node doesn't hold: the lease ran out with no leader to renew it, or the app failed over. The node doesn't start it again, and counts no restart, until a leader grants the lease. Recorded once per wait, as a `stop` event; `refusal` says why ([#3351](https://github.com/reliaburger/reliaburger/issues/3351)) |
| `restart.health_failed` | The instance failed `threshold` health probes in a row, so the node withdrew it from traffic, and it went on failing for `restart_after`, so the node restarted it. The evidence names the probe, `not_ready_seconds` and `restart_after_seconds` |
| `restart.budget_exhausted` | The instance used its whole restart budget, so the node gave up and marked it failed |
| `restart.never_healthy` | The instance never passed its health check within its `startup_timeout` (in the evidence as `startup_timeout_seconds`), so the node stopped it and marked it failed instead of restarting it. When the node couldn't run the probe at all, `probe_error` says why |
| `restart.identity_missing` | The instance never passed its health check within its `startup_timeout` while it still had no workload identity, so the node restarted it instead of failing it |
| `restart.sidecar_exited` | A sidecar exited and was restarted on its own |
| `restart.sidecar_unhealthy` | A sidecar failed its own health check for `restart_after`, so the node killed it and it restarts on its own. The evidence names the probe and `restart_after_seconds` |
| `health.not_ready` | A ready instance failed `threshold` health probes in a row, so the node withdrew it from traffic. It keeps running; it's restarted only if it stays not ready for `restart_after` |
| `health.ready` | A not-ready instance passed `threshold_healthy` probes in a row, so the node put it back in service without a restart |
| `health.flapping` | An instance was withdrawn 4 times in an hour without a restart. The node records the first three withdrawals and returns of each hour and this one, then stops, so a flapping app can't flood the event log; `relish wtf` raises `health-flapping` |
| `deploy.refused.policy` | An enforcing policy denied the apply |
| `deploy.refused.owner` | The apply named an owner the caller can't speak for |
| `deploy.refused.council` | The council refused the write: a lease, an owner elsewhere, a quota |

A placement that a cordon changed says so. `placement.scored`,
`placement.jobs_yield_to_apps`, `placement.daemon` and `placement.short` carry
`cordoned` when a cordoned node could otherwise have run the app: the nodes
and why, as in `node-2 (drain), node-3 (operator, upgrade)`, the first four by
name and the rest as a count. A cordoned node the app couldn't have used
anyway, for want of room or a label, isn't listed. So "no room" on a cluster
with a drained node explains itself. [Taking a node out of service](12_operations.md#taking-a-node-out-of-service)
shows a drain's whole timeline.

The leader records one placement decision per app per change; a pass that
changes nothing records nothing. Jobs and task arrays don't record
placements: at a million runs they'd flush every other event out of the
ring. Restart and placement records live in the events ring, so they don't
survive a node restart. Refused deploys also go to the audit log, which does.

## `relish path`: can A reach B?

`path` walks the network path between two apps hop by hop. It finds a running
instance of the source app and gathers real evidence at each hop to the
destination: a DNS query, the virtual IP and the eBPF service map (including
which backend the VIP sends connects to), the firewall verdict, the fault
experiments active on the path, and a TCP connect from inside the source's
network namespace. Each step is labelled `observed`, `inferred` or
`unavailable`; incomplete evidence can't turn green. It isn't request tracing:
it follows one connection's route, not a request through your services.

The probe runs on the node you're connected to when that node runs the source
app, and otherwise on the lowest-named node that does; the first line of the
answer (`source_node` with `-o json`) names it. To see the path from one
node's instance, point `relish` at that node with `--endpoint`.

Right after `relish apply`, a destination may not have a healthy backend in
the source node's view yet. `path` waits up to 30 s for one and says so on
stderr, then reports whatever it finds. A destination that has no instances
anywhere after a few seconds is treated as a wrong name and fails at once.

```sh
relish path web --to redis                     # internal service, port derived
relish path frontend --to redis --count 10     # ten connects: success rate, timing
relish path api --namespace frontend \
  --to db --to-namespace storage --port 5432   # cross-namespace, explicit port
relish --output yaml path web --to redis       # machine-readable steps
```

Flags: `--to <dest>` (required: an app, hostname or IP), `--namespace` for the
source, `--to-namespace` for an internal destination, `--port` (internal
services derive it when omitted; external destinations require it) and
`--count N` (1-10, default 1) to repeat the TCP connect. Probing an external
destination needs an Admin credential, the `probe_external_destination` grant
and a matching `host:port` entry in the server's
`[testing] external_probe_allowlist`.

The **Active faults** step lists every `relish fault` that acts on this
source's calls to this destination (one on the destination for every caller,
or one `--from` this source), with its id, parameters and time left. Where the
node can read them it adds the live `fault_connect_map` entry and the netem
delay on the source's interface. A partition, `dns nxdomain` or 100% drop
fails the path and names the fault; a delay or a partial drop makes it
`DEGRADED`.

The **TCP probe** times each connect inside the source container, not the
time to start the probe. It uses `date +%s%N` where the image's `date` has
nanoseconds and `/proc/uptime` otherwise (BusyBox images such as podinfo's),
in which case the output says `10 ms clock`. With `--count`, it reports how
many connects succeeded (`7/10 connects ... succeeded`) and the minimum and
median connect time; some succeeding is `DEGRADED`, none is `FAIL`.

Under `relish fault delay redis 300ms --from frontend` on the podinfo demo:

```text
  4. Active faults [DEGRADED; observed]
     fault 2: delay 300ms from frontend (54s left)
     live netem on the source's eth0: delay 300ms
     reason: fault 2 (delay 300ms from frontend) is active on this path
  5. TCP probe [PASS; observed]
     5/5 connects to 127.128.202.174:6379 succeeded (connect time min 300 ms, median 300 ms, 10 ms clock)
Overall: DEGRADED (5/5 connects, median connect 300.0 ms)
  because fault 2 (delay 300ms from frontend) is active on this path
```

The exit code mirrors `wtf`: `0` every step passes, `1` a step failed, `2` the
evidence was incomplete (`UNKNOWN`) or the path is `DEGRADED`. `FAIL` wins the
overall verdict, then `DEGRADED`, then `UNKNOWN`.

## `relish test`: does the cluster do what it says?

`test` runs a catalogue of live checks against the cluster: scheduling,
service discovery, deployments, health checks, secrets and config, firewall,
workload identity, ingress, volumes, process workloads, jobs, the image
registry and cluster coordination. Each case runs in its own leased `rbtest-*`
namespace and cleans up after itself. Only an apply carrying that case's
lease changes an app in its namespace: anything else, `relish scale` and
`relish set env` included, is refused with 409 before it starts. While the council changes leader, the
server refuses new leases with a 503 "retry shortly"; the runner asks again
for up to 30 seconds before it gives up on the case. The image-registry cases
do the same with the registry: a push the registry refuses with 503, because
it can't confirm the write with the council leader just then, is made again
every half second for up to 30 seconds. Any other refusal fails the case at
once. Every case that runs a job holds a job lease, in the `jobs` group and
the `process-workloads` group alike, because an application lease refuses
jobs. Its jobs run through the cluster's common job lifecycle like any other
job, and releasing the lease cancels their runs and forgets their
definitions. With a council the lease itself lives in Raft, so any node can
check it.

```sh
relish test                                  # every group, four at a time
relish test --filter scheduling,firewall     # just these groups
relish test --filter process_job_with_exit_zero_succeeds   # just this case
relish test --profile full-runc              # stricter acceptance profile
relish --output json test                    # report for CI
```

Group names are `scheduling`, `service-discovery`, `deployments`,
`health-checks`, `secrets-config`, `firewall`, `workload-identity`, `ingress`,
`volumes`, `process-workloads`, `jobs`, `image-registry` and
`cluster-coordination`. A `--filter` entry can also be an exact case name,
as the report prints it, to run one case on its own; groups and case names
mix. The default `development` profile accepts a skip with
a known reason, such as a capability this node lacks. A node with
`[process_workloads] mount_isolation` on, the Linux default, doesn't advertise
host workloads, because it refuses them until #714 lands; its host
`process-workloads` and `jobs` cases skip with that reason rather than
waiting for work that never starts. The workload cases launch
`bun testapp` as an `exec` app of `/usr/local/bin/bun`, and the job cases run
`/bin/sh`, so on the process runtime the node's `allowed_binaries` must name
both. Bun doesn't add them for you: that would let anyone who can deploy run
the node agent's own binary, or a shell, as root.

```toml
[process_workloads]
allowed_binaries = ["/usr/local/bin/bun", "/bin/sh"]
mount_isolation = false
```

The `image-registry` cases need the cluster's mTLS: the registry refuses
replication over plaintext transports. On a one-node cluster, also set
`[images] redundancy = 1`, or a push waits for a second copy that no node
can hold. A probe that hangs from the start is given up on after 60 failed
probes. At the cases' 1 s interval and 1 s timeout that's about three
minutes, longer than the default `--timeout 120s`, so the full profiles
want `--timeout 300s`.

The full profiles
(`full-runc`, `process-grill`) fail on required skips, unknown evidence,
timeouts and unconfirmed cleanup. The server must grant
`provision_isolated_workloads`. Any failure exits non-zero. `--chaos` runs the
destructive recovery catalogue instead; see `chaos`.

`--profile move` is a conformance profile: it runs the `moves` cases and
judges them against a versioned manifest (`move/1`) that names every case it
requires. The report says `conformant` only when each required case ran and
passed on observed evidence; a missing, skipped, failed or unknown case, or
one that passed on inferred evidence alone, makes it `not conformant`, and a
run narrowed with `--filter` is `partial`. Anything but `conformant` exits
non-zero, and `-o json` carries the verdict in `conformance`. Until cold
moves ship (#657) the catalogue has none of the manifest's cases, so every
move run names them all as missing.

From a laptop, `relish test` works against a `relish local` cluster with or
without `--endpoint`. It reaches the other nodes through the node it's
connected to when it can't reach them directly, and it uses the registry and
ingress forwards from the local context whenever the connection trusts that
cluster's CA (`--ca-cert` pointing at the same certificate). `--chaos` works
the same way: node faults go through the connected node, which routes them to
their target and back.

## `relish bench`: is it fast enough?

`bench` deploys leased benchmark workloads, measures the real data plane
(scheduler throughput, service-discovery latency, network throughput, deploy
speed, image distribution), confirms teardown, and prints a schema-versioned
report.

```sh
relish bench --quick                     # abbreviated suite for CI
relish bench --compare baseline.json     # flag regressions vs a saved report
relish --output json bench --quick       # machine-readable report
relish bench --disruptive --yes          # include leader-failure reconstruction
relish bench --capacity --yes            # saturate the cluster with leased apps
```

`--compare` flags a direction-aware regression only when it exceeds 10%, and it
refuses to compare unlike topology, runtime or workload parameters rather than
inventing a number. The two risky suites gate behind an explicit `--yes`:
`--disruptive` kills the observed leader, and `--capacity` fills the cluster.
Capacity needs the live council scheduler. It counts workloads only after they
run, stops on a typed placement refusal, and rechecks all counted workloads.
An API failure, incomplete evidence or deadline expiry is a failed measurement.
Once a suite has started, a timeout, API error or uncertain cleanup fails the
run (non-zero exit) instead of becoming a green skip.

For job throughput, select a fixed-window scenario instead of the ordinary
suite. For example, `relish bench --scenario jobs-shared-containers` runs for
60 seconds with concurrency 27 by default. The `jobs-containers`,
`jobs-host-processes` and `jobs-vm-baseline` scenarios provide the other isolation
levels and a local Linux raw reference. See `relish manual batch` for the
resource profile, binary allowlist, matched-node requirements and cutoff/cleanup
semantics. Daily rates are explicitly extrapolated from the measured window.

## When the CLI can't reach anything

The error names the endpoint `relish` dialled and why the connection failed,
and each cause has its own fix:

| The error says | What to do |
|---|---|
| the host name doesn't resolve | check the host in `--endpoint`, `RELIABURGER_ENDPOINT` or the current context |
| connection refused | nothing listens on that port: check Bun runs on that machine and the port is right |
| TLS handshake failed | pass the cluster CA with `--ca-cert` or `RELIABURGER_CA_CERT`, and check the endpoint starts with `https://` |
| no answer before the connect timeout | the host is down, or a firewall drops packets to the port; `relish` gives up after 10 seconds |

- `relish` talks to `--endpoint`, then `RELIABURGER_ENDPOINT`, then the
  saved `~/.reliaburger/context.json`, then `http://127.0.0.1:9117`. An
  explicit endpoint gets the context's token and CA only when it's one of
  the context's nodes: for any other, pass `--token` and `--ca-cert` too.
- A 401 right after `relish machines claim` or `relish setup` usually means
  `RELIABURGER_*` variables from another cluster are still exported. The
  error names them; `unset` them, or check with `relish wtf`
  ([variables and the saved context](10_security.md#variables-and-the-saved-context)).
- A 503 "can't verify credentials while partitioned from the council" is
  not a token problem: that node is cut off from the council and doesn't
  know tokens created since. Look for the partition with
  `relish council status` and `relish fault list`, or ask another node.
- "the relish context for … can't be used: its CA certificate … is gone"
  means `context.json` still points at a cluster whose directory was
  deleted. Remove `~/.reliaburger/context.json` if that cluster is gone,
  or create a new cluster with `relish setup` or
  `relish machines claim --create`, which replaces it. To reach another
  cluster meanwhile, pass `--endpoint`, `--ca-cert` and `--token`.
- Plain `http://` works only to a loopback address. Anything remote needs
  HTTPS and the cluster CA (`--ca-cert` or `RELIABURGER_CA_CERT`).
- On a laptop cluster, `relish local status` checks every VM and its API. Node
  1 carries the CLI's endpoint, so while it's stopped `relish` can't reach the
  cluster even though the other nodes keep running.
- A node's own logs are in its service manager's journal; on a laptop cluster,
  `relish local status` prints the VM names for `limactl shell`.

## When Bun's memory looks high

Bun allocates through the C library's `malloc`. On Linux, glibc keeps memory
that Bun has freed, ready for its next allocation, so after a burst (a slow
disk that queued writes, a big log query) `top` and `relish nodes` can show
Bun's resident memory well above what it's using. Bun hands those pages back
every ten minutes. To see the split at once, send Bun `SIGUSR2` on the node:

```sh
sudo kill -USR2 "$(systemctl show -p MainPID --value reliaburger.service)"
journalctl -u reliaburger.service -n 30 -o cat
```

Bun writes glibc's `malloc_stats()` report to its journal, then gives every
free page back and logs `bun: malloc point on SIGUSR2:` with how long the
trim took. In the report, `in use bytes` is what Bun holds and `system bytes`
is what malloc had from the kernel. Resident memory that falls after the
signal was free memory, not a leak; `in use bytes` that keeps rising from one
signal to the next is worth an issue. The trim locks each of malloc's arenas
while it walks it, so Bun's threads wait to allocate for that long, usually
a few milliseconds and rarely over 100 ms on a big heap. It's the same call
Bun makes every ten minutes anyway. On macOS there's no glibc to ask, and
Bun just says so.

Bun catches `SIGUSR2` from the moment it starts, but a Bun from before
0.4.0 doesn't, and the signal's default action ends the process. If you
aren't sure which you're running, check first: the hex mask on the `SigCgt`
line of `/proc/<pid>/status` must have bit 11 set (`0x800`).
