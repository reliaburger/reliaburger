# Cluster basics

A Reliaburger cluster is the same `bun` binary on every node, started with
`--cluster`. Membership spreads by SWIM gossip. A Raft council, embedded in the
agent, holds the desired state and schedules work; it starts on the first node
and grows as nodes join, up to seven voters, or to the council size the
cluster was created with (`[cluster] council_size` on the first node, an odd
number from 1 to 7; appliance clusters default to five).

The council always holds an odd number of voters: the largest odd number the
live nodes allow, up to seven. An even council survives no more failures than
the odd one below it and makes every write wait for one more acknowledgement.

| Live nodes | Voters | Survives losing |
|------------|--------|-----------------|
| 1          | 1      | nothing         |
| 2          | 1      | the other node, not the voter |
| 3 or 4     | 3      | any one node    |
| 5 or 6     | 5      | any two nodes   |
| 7 or more  | 7      | any three nodes |

A 2-node cluster has one voter. Losing the other node costs nothing; losing the
voter stops scheduling and writes (apps keep running) until it comes back or
you recover the council on the survivor. Raft can't do better with two
machines. For high availability, run three nodes.

A container cluster needs Linux with rootful runc and eBPF (kernel 5.8+,
cgroup v2, bpffs at `/sys/fs/bpf`). Bun refuses `--cluster` under rootless
runc. On a laptop, `relish setup --quickstart` builds exactly this inside VMs;
the rest of this chapter is for servers.

## Initialise the first node

`relish init` generates the cluster PKI, the first node's identity, a sample
`app.toml` and an mTLS-required `reliaburger.toml`. The root CA's private key
goes only into a backup you keep off the node, so say where (it asks for a
passphrase, or see `security` for scripts):

```sh
sudo relish init cluster --cluster-name prod --node-id node-01 \
    --root-backup /media/usb/prod-root-backup.age
```

Run as root on Linux with `runc` installed, `relish init` writes `[ebpf]` and
`[dns]` with `enabled = true`: namespace isolation and egress allowlists need
the eBPF data path, and Bun refuses to start this node if it can't load it.
Anywhere else it leaves both off, and the node refuses `allow_from` and egress
allowlists rather than run them unenforced. Turn on `[ingress]` if you want it
(see `networking`). Back up
`cluster/prod-master.key`: every node needs it, and it unlocks the cluster's
CA and secret keys. Then start the node:

```sh
sudo bun --cluster --runtime runc --config cluster/reliaburger.toml
```

While the token store is empty, the API is open on loopback only, so you can
mint the first admin token over the generated CA:

```sh
export RELIABURGER_TOKEN="$(relish --ca-cert cluster/identity/root-ca.crt \
  token create --name first-admin --role admin)"
relish --ca-cert cluster/identity/root-ca.crt status
```

Export `RELIABURGER_CA_CERT=cluster/identity/root-ca.crt` to drop the flag.
`security` covers roles and scoped tokens.

## Add nodes

Join tokens are single-use, bound to one node id and short-lived (15 minutes
by default, at most an hour). They're separate from API tokens:

```sh
relish --ca-cert cluster/identity/root-ca.crt \
  join-token create --node-id node-02 --ttl 15m
```

On the new node, enrol an identity against any member's API:

```sh
relish join --token <TOKEN> --node-id node-02 \
  --ca-fingerprint sha256:<ROOT_CA_FINGERPRINT> https://<LEADER>:9117
```

A node id is one DNS label, the same rule as `[node] name`: 1 to 63
lowercase letters, digits and `-`, not starting or ending with `-`. `join-token
create` and `join` refuse any other name before a token is minted or sent.

Pick node names that differ by more than their last two characters. Raft
numbers each member from a hash of its name, and a few short names collide
(`worker-c0` and `worker-ar`, for instance). The council refuses a join token,
and a join, whose name collides with a node that has joined before or been
decommissioned, and the error names that node: choose another name.

`relish join-token list` shows the tokens the council holds (node id, and
whether each is used, expired or still valid, never the token itself), and
`relish join-token revoke node-02` makes node-02's unused tokens worthless.
Like `create`, both are answered by the council leader, whichever member
you ask.

`relish init` printed the root CA fingerprint, and `--ca-fingerprint` is
required: `join` fetches the CA before it can verify anything, so without the
pin someone on the path could offer their own CA and receive your token. With
it, a member offering a different CA is refused before the token is sent.
`--insecure-trust-first-ca` skips the pin and prints the fingerprint it was
offered as a warning; compare it with the one `relish init` printed. `--token-file` reads the token from a
private file instead of the command line. `join` only enrols the identity (into
`./identity` unless you pass `--identity-dir`). The identity directory also
gets `council.json`, the council's voters when the leader signed the
certificate: until the node holds a council seat, it takes Raft replication
only from those voters, or from voters they name, and it keeps the file
current by itself. Keep the directory whole when you move it. Then give the node its own
config with `[cluster] name` matching the cluster and `join` listing an
existing member's gossip address (port 9443), and start `bun --cluster`.

List more than one member in `join` if you can. After a restart a node looks for
the cluster through these addresses and through the council members it had
saved. A node without a council seat has saved none, so if the only address it
lists is down, it stays out until that node is back. `relish setup` lists just
the first node.

On Linux as root, Bun runs its own nftables perimeter: only cluster members
reach the API (9117) and the cluster ports. List a joining node's address in
the members' `[security] bootstrap_peers` so it can enrol before gossip knows
it, and list your own laptop's network in `[security] operator_cidrs` so
`relish` can reach the API from there (see `security`).

## Watch it

```sh
relish status           # the whole cluster on one screen
relish status -n shop   # the same, counting only shop's apps
relish nodes            # gossip membership, version, usage and allocation
relish council status   # every node's view of the council
```

`relish status` gives a verdict (`HEALTHY`, `DEGRADED`, or `DOWN` when the
council has lost its quorum or its leader), then one line each for nodes, the
council, gossip, versions, capacity, apps, jobs, logs, faults, alerts,
certificates and agents (leases held, proposals waiting for approval). It's the same size on three nodes or three hundred: a line that
needs attention ends in the command that shows the detail, such as
`relish nodes --unhealthy` or `relish apps --unhealthy`. With
`-n`/`--namespace` the `apps` line (and the instances behind it) counts only
that namespace, as `relish apps -n` lists it. The `instances` line counts the
[sidecars](01_deploy-an-app.md#sidecars) beside the instances that run too
(`12 of 12 running; 12 sidecars running`). A sidecar that's down beside its
instance (`not-ready`, in backoff, restarting or refused) makes it a
warning, and the verdict `DEGRADED`: the app runs, but what the sidecar does
for it doesn't happen. The line points at `relish apps --instances`, which
lists each sidecar under its instance.

`relish nodes` shows every member's gossip state: `alive`, `suspect` (missed
its probes, not yet declared dead), `dead`, or `left` (it shut down cleanly,
which is often a reboot), with `cordoned` or `disk` (85%
full or more) added to an alive node's state. A cordoned node takes no new
work. The cluster keeps one cordon record, and a node can be cordoned for
several reasons at once: by an operator (`relish cordon`), by a drain
(`relish drain`), by a bun upgrade or an OS rollout restarting it, or by a
`relish fault node-drain`. An operator's cordon and a bun upgrade's leave what
the node runs where it is. A drain, an OS rollout and a node-drain fault also
move it: a drain starts each replica elsewhere before stopping it, the rollout
is about to reboot the node, and the fault withdraws the node's readiness, so
the scheduler moves its replicas to other nodes.
[Taking a node out of service](12_operations.md#taking-a-node-out-of-service)
covers the operator's verbs. A line under the table names every reason, who set it and
when (`node-2 is cordoned by the OS rollout (set by OS rollout os-1 at
2026-12-19T10:00:00Z)`), and the node stays cordoned until the last reason is
cleared. A node holds one operator cordon, whoever set it: a second operator's
cordon replaces the first's name and time, and any operator's uncordon clears
it. If every node is cordoned, an app that can't be placed says so. Beside it are the node's Bun
version, its CPU, memory and disk use, and what the scheduler has allocated
there. Nodes with a problem come first, and `--unhealthy` keeps only them. A dead or left node stays listed for up
to a day after it was last heard from, so you can see what went missing and
whether it still holds a council seat. It drops off sooner if it comes back,
or if you retire it with `relish decommission-node`.

`relish council status` asks every node, through the one you're connected to,
for its own view: its role, recovery epoch, Raft term and log position. Above
the table it prints the epoch, the leader and quorum (`3/3 voters, quorum
ok`), and it lists any node that didn't answer. One node's answer can't show a
split, so it compares them all and calls out fenced nodes, two epochs or two
leaders. A cluster created with a council size shows it on a `Size:` line
(`up to 5 voters`). `--output json` gives the same report to scripts.
`relish status` sums it up on its `council` line: the leader and its term,
the voters, and whether quorum holds.

The council heals itself: lose a voter and the reconciler swaps a caught-up
node in for it, in one membership change, so the voter count stays odd. A voter whose disk is at least 95% full for ten minutes
(measured on the filesystem holding `<data>/raft`) asks to be replaced the same
way, and a leader hands over first. The `max_storage_mb` caps on logs and
metrics only decide what gets pruned; they never move a council seat. If a
voter's disk fills before it's replaced, its Raft log stops accepting writes:
bun logs `council Raft core stopped`, exits non-zero, and the service manager
restarts it. Once there's space again, it catches up from the leader. If every
voter is lost, `relish council recover` rebuilds the council from a stopped
voter's own snapshot and committed log, or from a sealed backup (see
`operations`). Read its `--help` first: writes after the last backup are lost.

## How fast it should feel

Every release is soaked for hours on a quiet three-node cluster (three small
VMs on one laptop), and each soak record has a table of these latencies,
measured while no fault is running. On a cluster like that, 99 in 100 of each
should come in under:

| What you do | Under |
|---|---|
| A job task waits for a pooled executor to start it | 256 ms |
| `relish status` or `relish nodes` answers | 1 s |
| `relish apply` returns, its change committed | 2 s |
| A new instance of an app passes its health check | 10 s |
| A rolling update reaches every node | 30 s |

`relish status` answers from one summary call to the node you're connected
to. It also runs `relish wtf`'s checks alongside, with their own 2 s budget;
past that its `wtf` line says `not checked in time`, and `--quick` skips them.

A release fails its soak when any of them goes well past what earlier
soaks measured. The other four were first measured in October 2026, and
their gates sit about twice as high as the slowest soak so far, so a release
can't quietly get much slower. Bigger clusters, real networks and slow image
pulls add to all of them, and none of them holds while a node is down or a
leader is being elected.

## When a node is gone for good

Every node that reads the service catalogue promises to confirm when it stops
routing to a retired address. A node that dies never confirms, so its promises
pile up with every deploy. When they fill three quarters of the ledger, the
leader's `discovery:withdrawal-backlog` readiness check turns degraded and its
log names the nodes that owe confirmations:

```text
scheduler: endpoint withdrawal ledger is 78% full; catalogue updates stop at 100%.
Receipts owed by: node-03 (800 generations, not alive), ...
```

The leader also exports the reading as the metrics
`discovery_withdrawal_ledger_occupancy_ratio` (0 to 1) and
`discovery_withdrawal_pending_generations`, if you'd rather alert on a trend.

At 100% the cluster stops publishing catalogue changes: new instances and
scale-ups don't become reachable. If a node is permanently gone, stop or isolate
whatever it was running, then retire it:

```sh
relish decommission-node node-03 --workloads-stopped --reason "disk failed"
```

This discharges only that node's confirmations. The name can't rejoin; a
replacement machine enrols fresh with `relish join`. Don't decommission a node
that might still be running, such as one behind a network partition: it could
still be sending traffic to addresses the cluster would then hand out again.

Retirement is permanent: the council keeps every retired name for good, so
an old disk can never come back as the old node. A cluster can hold 65,536
retired names. At that limit `relish decommission-node` is refused with
`retired identity limit reached`, and nothing frees a name. `relish council
status` shows how many are used (`Retired: 3 of 65536 node identities`), and
`relish wtf` warns with `council-retired-identities-nearly-full` from 90%. If
you replace workers often, give a returning machine its old name back rather
than retiring it and enrolling a new one.

**Never do that with a machine that has a council seat and lost its disk.**
Under its old name it would still have a vote, but no memory of what the
council had accepted, and an accepted change could be lost. Enrol it as a new
node, under a new name. While most of the council is up, the leader gives the
dead member's seat to a live node that has caught up, which can be this one.
That worked in our one trial, on three virtual machines.

Without node certificates (`require_mtls = false`), give it a new address too:
there the leader knows a member only by its address, and would take the new
node for the old one. We haven't tried that.

The old name is free to use again once its seat is gone. To check, ask the
leader as in step 1 of [A node that lost its
seat](12_operations.md#a-node-that-lost-its-seat-while-it-was-down): the name
must be in neither `council` nor `learners`.

## Contributors: clusters from a checkout

`relish dev create` builds `bun` and `relish` from your source tree inside a
Lima build VM and starts a cluster from them. Like any cluster it runs mTLS:
it creates the CA on your machine and enrols each VM with `relish join`. Its
administrator token is named after the cluster, so `relish token list` on the
`default` dev cluster shows `dev-default-admin` where a quickstart cluster
shows `laptop-admin` and one built with `relish setup --ssh` shows
`<cluster>-admin`, such as `servers-admin`. It's for working on Reliaburger itself; everyone else
wants the quickstart.

```sh
relish dev create --nodes 3
relish dev shell reliaburger-default-1
relish dev destroy
```

Each node's `bun` writes its log to `/var/log/bun.log` inside the VM. If the
command that starts a node's agent hasn't returned within a minute, `relish
dev create` (or `relish dev start`) stops with an error that names the node.

## Run a cluster on your own Linux servers

Already have Linux VMs or bare-metal servers? You can run Reliaburger on them
directly. The [Linux servers guide](https://github.com/reliaburger/reliaburger/blob/main/docs/linux-servers.md)
walks through a three-node cluster, from firewall rules to systemd units.
