# Texts users see: #3485

Example throughout: app `db` in namespace `default`, whose volume is on
`node-2`, with a standby copy on `node-3`. Old texts are from `fca07cb46`, new
ones from the head of `1-0/3485-home-problem`. "None" means that there was no
text of its own before. Texts where only punctuation changed aren't here.

## 1. In an emergency: `relish wtf`

Each finding below is about an app that can't start because its volume is on a
node that can't take it. They all share one detail line:

> the scheduler won't start the app on another node, where its volume would be empty

and, except for the first, all end with:

> don't decommission node-2, which would write the app's volume off

(**KEEP** below).

### The node is out of the cluster (critical)

| | Old | New |
|---|---|---|
| Title | app db/default waits for node-2, which holds its volume (0 of 1 replicas running) | app db/default waits for node-2, which holds its volume: it is out of the cluster (0 of 1 replicas running) |
| What to do, with no standby | bring node-2 back (start bun, or the machine) and the app starts there with its data; if node-2 is gone for good, `relish decommission-node node-2 --workloads-stopped --reason <why>` writes its volume off and lets the app start on another node with an empty volume | unchanged |
| What to do, with a standby that a person can fail over to | make sure node-2 is powered off (not paused or cut off), then `relish volumes failover db -n default --yes` starts app db/default from its standby copy on node-3, which may lose up to 3m 39s of writes; or bring node-2 back (start bun, or the machine) and the app starts there with its data; only if you want neither, … | unchanged |
| The same, after a forced drain stopped the app there | the same: the failover first, no uncordon | **`relish uncordon node-2` ends the forced drain that stopped app db/default there; then bring node-2 back** (start bun, or the machine) and the app starts there with its data; or make sure node-2 is powered off (not paused or cut off), then `relish volumes failover db -n default --yes` … |
| What to do, while a rollout is restarting the node (now a **warning**) | the same as without a rollout | wait: the OS rollout is restarting node-2 (`relish os status`), and the app starts there with its data once node-2 is back; if it takes longer than the rollout allows, this turns critical and says what else you can do; KEEP |

For a Bun upgrade, the last one says "the bun upgrade" and `relish upgrade
status`.

### After a forced drain: uncordon first, in every finding about that node

The sentence in bold is new. What follows it is the old text.

| Finding | New |
|---|---|
| `node-dead` | node node-2 is dead; **`relish uncordon node-2` ends the forced drain that stopped app db/default there;** make sure node-2 is powered off (not paused or cut off), then `relish volumes failover db -n default --yes` … |
| `node-dead`, several apps | node node-2 is dead; **`relish uncordon node-2` ends the forced drain that stopped 3 apps there;** … |
| `replicas-unknown` | **`relish uncordon node-2` ends the forced drain that stopped app db/default there;** look at node-2 and the network to it, not at the app: … |
| `rollout-waiting` | **`relish uncordon node-2` ends the forced drain that stopped app db/default there; then** bring node-2 back (start bun, or the machine) and the rollout carries on; … |
| `failover-withheld` | **`relish uncordon node-2` ends the forced drain that stopped app db/default there; if its node doesn't come back,** once you know its node is powered off (not paused or cut off), `relish volumes failover db -n default --yes` starts it on its standby's copy |

### The node is cordoned (new finding)

- **Severity:** critical if an operator cordoned or drained it; a warning if
  only a rollout or a fault did.
- **Old:** the general finding for missing replicas, without the reason. Title:
  app db/default runs 0 of 1 replicas. What to do: the scheduler replaces
  replicas on a lost node within a minute or two; if this persists, check
  `relish apps db` and `relish logs db`, and bring a stopped node back with
  `relish local start <node>` on a laptop cluster.
- **Title:** app db/default waits for node-2, which holds its volume: it is cordoned (0 of 1 replicas running)

| Who holds it | What to do |
|---|---|
| An operator | `relish uncordon node-2`; the app starts there with its data once node-2 isn't cordoned; KEEP |
| Only the OS rollout | `relish uncordon` doesn't end this cordon: it ends with the OS rollout (`relish os status`); the app starts there with its data once node-2 isn't cordoned; KEEP |
| Both | `relish uncordon node-2` ends one cordon; for the rest, it ends with the OS rollout (`relish os status`); the app starts there with its data once node-2 isn't cordoned; KEEP |

Instead of the OS rollout it can be "the bun upgrade" (`relish upgrade
status`) or "a node-drain fault" (`relish fault list`).

### The node has no room (new finding, critical)

- **Old:** the same general finding.
- **Title:** app db/default waits for node-2, which holds its volume: it doesn't have room for the app (0 of 1 replicas running)
- **What to do:** make room on node-2: move another app off it (`relish move NAMESPACE/APP --to NODE`), or ask for less `cpu` and `memory` in this app's spec and apply it; the app starts there with its data on the next pass; KEEP

### The node isn't ready (new finding, a warning, critical after a minute)

- **Old:** the same general finding.
- **Title:** app db/default waits for node-2, which holds its volume: it isn't ready, or can't run the app (for at least 1m 15s) (0 of 1 replicas running)
- **What to do:** if node-2 has just started, wait: it's normally ready within seconds; if not, `relish nodes` says why it isn't ready; if it is ready, it lacks something the app's spec asks of a node (`relish apps db --spec`); once that's mended, the app starts there with its data; KEEP

### The node hasn't reported (new finding, a warning, critical after a minute)

- **Old:** the same general finding.
- **Title:** app db/default waits for node-2, which holds its volume: it hasn't reported fresh state (for at least 1m 15s) (0 of 1 replicas running)
- **What to do:** wait: every node reports again within seconds of a restart or a new leader; if this stays, check that node-2 reaches the leader on the reporting port (9445 unless `[cluster] reporting_port` says otherwise), and look for lines starting `report worker:` in the Bun log on node-2; KEEP

### The node lacks a label (critical)

| | Old | New |
|---|---|---|
| Title | app db/default waits for node-2, which holds its volume but doesn't have disk=ssd (0 of 1 replicas running) | app db/default waits for node-2, which holds its volume: it doesn't have the labels the app requires (0 of 1 replicas running) |
| Detail | none | node-2 doesn't have disk=ssd |

What to do is unchanged.

### The node hasn't said which labels it has (a warning, critical after a minute)

| | Old | New |
|---|---|---|
| Title | app db/default waits for node-2, which holds its volume, to say which labels it has (0 of 1 replicas running) | app db/default waits for node-2, which holds its volume: it hasn't said yet which labels it has (for at least 4s) (0 of 1 replicas running) |
| Detail | node-2 has been in the cluster for 4 s, but the leader hasn't heard from it directly; the app requires a label, and the scheduler won't start it on another node, where its volume would be empty | node-2 is in the cluster, but the leader hasn't heard from it directly, and the app requires a label |

What to do is unchanged.

### A reason this `relish` doesn't know (new finding, critical)

- **Old:** the same general finding.
- **Title:** app db/default waits for node-2, which holds its volume: *the leader's own words* (0 of 1 replicas running)
- **What to do:** this `relish` doesn't know what ends this wait; if the cluster runs a later release, upgrade `relish` and run `relish wtf` again; KEEP

### `wtf` can't tell (new UNKNOWN rows)

- 0 of 1 replicas run, and the leader can't say yet whether the app waits for the node that holds its volume; run this again in a few seconds
- this `relish` can't read what the leader says about **why rollout 7 waits on node-2**; if the cluster runs a later release, upgrade `relish` and run `relish wtf` again
- The same sentence, about **how its last recovery rehearsal ended**, or about **where its standby copy stands**

## 2. The everyday commands

### The sentence, the same everywhere

> waits for node-2, which holds its volume: *reason*

| Reason | Old words ("log": only in the Bun log) | New words |
|---|---|---|
| Away | is out of the cluster | it is out of the cluster |
| Labels not heard | to say which labels it has (4 s so far) | it hasn't said yet which labels it has (for at least 4s) |
| Label missing | log: it doesn't have the labels the app requires | it doesn't have the labels the app requires |
| Not reported | log: it hasn't reported fresh state | it hasn't reported fresh state |
| Not ready | log: it isn't ready | it isn't ready, or can't run the app |
| Cordoned | log: it is cordoned | it is cordoned |
| No room | log: it has no room yet | it doesn't have room for the app |

With more than one replica, it says which one, and how many more wait:

> waits for node-2, which holds the volume of its replica 1: it is cordoned, and 1 more of its replicas waits too

When the leader can't tell (new):

> may wait for the node that holds its volume: the leader can't say yet; ask again in a few seconds

### Where it appears

| Where | Old | New |
|---|---|---|
| `relish apps`, under the table | db (namespace default) waits for node-2, which holds its volume and is out of the cluster | db (namespace default) waits for node-2, which holds its volume: it is out of the cluster |
| `relish apps`, the reason for one app, and `relish apply --wait` | waits for node-2, which holds its volume | waits for node-2, which holds its volume: it is out of the cluster |
| `relish inspect` | Waiting:   for node-2, which holds its volume and is out of the cluster | Waiting:   for node-2, which holds its volume: it is out of the cluster |
| Dashboard, the app's page | Not placed, blocked: waiting for node-2, which holds its volume and is out of the cluster | This app waits for node-2, which holds its volume: it is out of the cluster |
| `relish agent explain --placement`, why a replica has no node | none | waits for node-2, which holds its volume: it is out of the cluster |
| Bun log | scheduler: db/default waits for node-2, which holds its volumes: it is out of the cluster; decommission it to move the app | scheduler: db/default waits for node-2, which holds its volume: it is out of the cluster |

### New lines elsewhere

- **`relish apps db`, on stderr.** Old: none, the list looked complete. New: warning: the leader didn't say what the apps wait for (*error*); this lists only what runs
- **`relish agent context`, why it suggests `relish nodes`.** Old: none. New: whether the node with the app's volume is ready, and what cordons it

## 3. Values this release can't read

All new. Before, one such value made the whole answer unreadable.

| Where | New |
|---|---|
| In place of the value | a value this release can't read (no_gpu_driver) |
| `relish wtf`, an app with no node | this `relish` can't read the reason the leader gave; if the cluster runs a later release, upgrade `relish` and run `relish wtf` again |
| A rollout that waits | rollout 7 waits on node-2, for a reason this `relish` can't read; if the cluster runs a later release, upgrade `relish` to see it, and don't decommission node-2 over it |
| The last recovery rehearsal, in `relish inspect` | ended in a way this `relish` can't read |
| Its scratch copy, in `relish inspect` | unknown whether its scratch copy is removed |
| Its scratch copy, in `relish wtf` | this `relish` can't read whether its scratch copy is gone |
| A standby | standby on node-3, copy 20s old, in a state this release can't read (max_loss 5m) |
