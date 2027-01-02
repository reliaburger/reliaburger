# Reliaburger Documentation

User guide for building and running Reliaburger. For managed Linux VMs on a
laptop, see the [quickstart guide](quickstart.md). For the architectural vision,
see the [whitepaper](whitepaper.md); for status and what's next, see the
[roadmap](roadmap.md).

0.4.2 was released on 31 December 2026. Its signed binaries, guest images and
installer are on the [GitHub release](https://github.com/reliaburger/reliaburger/releases/tag/v0.4.2),
and `curl -fsSL https://reliaburger.com/install.sh | sh -s -- --laptop` installs it
and builds a laptop cluster; without a flag the installer explains the choices.
Until 1.0.0 Reliaburger is good enough for home labs and dev clusters, not production
([what 1.0.0 requires](1.0.md)). Every
release follows the same [build, staging and promotion procedure](releasing.md#metadata-and-publication).
From 0.2.7, every release file also carries a build provenance
attestation that anyone can check with `gh attestation verify`, and the macOS `relish` can be
notarised ([checks a stranger can run](releasing.md#checks-a-stranger-can-run)).
The limits below are the ones 0.4.2 ships with; the [changelog](../CHANGELOG.md)
says what changed in each release, and the [roadmap](roadmap.md) tracks
what comes after it: next is 0.4.3, "Verdicts in a second": a deploy says
whether it worked as soon as the cluster knows, and names a failing health
check while it's failing. The [feature status page](https://reliaburger.com/features)
rates every feature Ready, Beta, Alpha or Planned, with its restrictions and open
issues; its source is [features.toml](features.toml).

Found a bug? Open an issue with one of the
[issue forms](https://github.com/reliaburger/reliaburger/issues/new/choose): each asks
for the version, a reproducer and what you didn't test, and an agent's draft
from `relish agent report` has a form of its own. Questions, ideas and "I
ran it on…" go in [GitHub Discussions](https://github.com/reliaburger/reliaburger/discussions)
instead. The
[contributing guide](../CONTRIBUTING.md) explains the forms, the triage labels and
the AI-assistance policy. Report a vulnerability privately as
[SECURITY.md](../SECURITY.md) describes, and point a coding agent at
[AGENTS.md](../AGENTS.md).

The [worked examples](website/examples/index.html) show six common shapes
(a web app with Postgres, a worker with a queue, a cron job, a static site,
an app from Kubernetes YAML and a batch array) with each config, command and
output tested.

The [platform comparisons](website/compare/index.html) and
[competitive research writeup](research/2026-10-15-competitor-review.md) compare installation, operations
and trade-offs against other projects, with dated evidence and explicit release boundaries.

## What's in the binary

This is what 0.4.2, the release the installer fetches, does. Each node runs
one agent, `bun`; you drive the cluster with one CLI, `relish`. Scheduling,
clustering, service discovery, ingress, PKI, secrets, an image registry,
metrics, logs, GitOps, jobs and fault injection are compiled into that agent,
so there's no control plane to assemble and no add-ons to install. A Linux node
needs a few distribution packages (`runc`, `nftables`, `iproute2` and friends,
listed in the [Linux servers guide](linux-servers.md)), and releases are glibc
builds; static builds are planned
([#1774](https://github.com/reliaburger/reliaburger/issues/1774)). Every
command is listed in the manual's
[reference](manual/13_reference.md#every-relish-command).

**Runs Kubernetes YAML.** `relish apply -f` converts Deployments, StatefulSets,
DaemonSets, Services, Ingresses, Jobs, CronJobs, HPAs and Namespaces on the
way in and tells you everything it had to approximate or drop
([what converts](manual/09_kubernetes.md)). Services attach
to workloads by label selector, as they do in Kubernetes. A ConfigMap that a
workload reads with `envFrom` is copied into its `env`; any other ConfigMap,
and every Secret, only gets a warning, so those values move into `env` or
`config_file` by hand.
`relish import` writes the equivalent TOML if you'd rather keep that, and
`--strict` fails a CI run on anything it couldn't convert exactly. It
reads a Docker Compose file too, naming every key it approximated or dropped
([coming from Compose](manual/09_kubernetes.md#coming-from-compose)).

**Clustering without etcd.** Nodes find each other and detect failure with SWIM
gossip. A small Raft council, embedded in the agent, holds cluster state. It
always has an odd number of voters, so two nodes run one voter and high
availability starts at three. Lose a node and the scheduler moves its
workloads to the survivors. Lose the whole
council and `relish council recover` rebuilds it from a backup, fencing off the
old voters if they return (writes after that backup are lost); `relish council status` shows every node's view.
Lose every machine and `relish council recovery-identity` signs, offline from
the root CA backup, the one-off identity that lets a new machine recover it.
A bare-metal or `setup --ssh` cluster's saved context lists every node, so
when node 1 is down `relish` falls over to another and says on stderr which
one it used.

**Service discovery in the kernel.** Every app gets a stable virtual IP and,
with DNS enabled, a `.internal` name. An eBPF connect hook sends each
connection straight to a healthy backend, and per-app firewall rules decide
who may connect at all.

**Ingress with TLS.** Host-based HTTP and HTTPS routing, with certificates signed
by the cluster's own ingress CA or files you provide. WebSockets and streaming
pass through in both directions, with a per-route idle timeout and body limit
for model endpoints that think for minutes and take large prompts, and
connections drain before an instance stops. From 0.4.0 a failover address
(`[address.NAME]`) keeps one LAN address on exactly one ingress node and moves
it when that node stops or dies, so a home router's port forward needs no load
balancer ([manual](manual/03_networking.md#an-address-that-moves)). Each app can
pick its stop signal, its grace and a pre-stop command, and run sidecars
that share its network and start before it and stop after it. A Bun restart
or self-upgrade adopts running sidecars with their app instead of restarting
them, and `relish apps NAME` lists each instance's sidecars with
their state and restarts.

**Security on by default.** A generated cluster requires mTLS between nodes.
Nodes join with single-use tokens and certificate signing requests.
Certificates renew themselves. Secrets live in your config encrypted to the
cluster's public key (as `env` values, for now). Workloads get SPIFFE certificates, API tokens carry
roles and namespace scopes, and the registry can refuse images without a
key-based cosign signature.
Every apply binds image tags to digests, so a moved tag can't change what runs,
and node config can limit which upstream registries images may come from.
An app that needs an extra capability, a namespaced sysctl or a host device
gets it only where the node allows it and the token carries `host-exec`
([Beta](https://reliaburger.com/features#apps-runtime-knobs-capabilities-sysctls-and-devices):
the release gate doesn't exercise it).

**Tenants kept apart.** Namespaces can't reach each other, at a virtual IP or
at a real address, unless an app or job's `allow_from` lets a named caller
in, and egress allowlists hold apps and jobs to the hosts they list.

**A way in for operators.** `relish exec` runs a command inside an instance,
and `relish port-forward shop/api 8080:80` tunnels a local port to one
instance's port over the API connection, with your token and exec's
authorisation, audited, and with nothing published or left behind on the node
([networking](manual/03_networking.md#reaching-one-instance-from-your-machine)).

**An audit log.** Each node keeps a durable, bounded log of who applied,
deleted, exec'd, upgraded or broke what, and from where. `relish audit` reads
it.

**A registry on every node.** Pickle is an OCI registry built into the cluster.
Push once and nodes pull layers from each other. It also caches upstream
registries for digest-pinned images, and `relish build` builds images from your config straight into it.

**Metrics, logs and alerts, nothing to install.** Each node scrapes the apps
that ask for it with `metrics = {}`; an imported Kubernetes manifest gets that
from its `prometheus.io` annotations. Alert rules
evaluate in the agent and call webhooks, optionally HMAC-signed. Logs are
captured on each node, streamed cluster-wide with `relish logs -f`, and
exported as Parquet to disk or object storage, where SQL can query them.

**Chaos as a first-class command.** `relish fault` injects latency, dropped
connections, DNS failures, partitions, CPU, memory and disk-I/O pressure,
killed or frozen instances, and drained or failed nodes. Every fault has a
duration and cleans up after itself. Injection needs `--acknowledge`, a
Deployer credential and an operator opt-in on each node, and it's refused when
it would take out every replica or put the council's quorum at risk.
`relish wtf` puts an active fault on the findings of the app it affects, so
a drill isn't mistaken for an outage. `relish test --chaos` runs scripted
recovery scenarios.

**Deploys and GitOps.** Health-gated rolling deploys with automatic rollback,
blue-green switches and autoscaling on metrics. Point the cluster at a Git
repository and the leader keeps it in sync, verifying commit signatures if you
ask it to. `scripts/demo/rollout.sh` and `scripts/demo/gitops.sh` show both on
a one-node cluster from a checkout, with
[`examples/phase-1/proc-rollout.toml`](../examples/phase-1/proc-rollout.toml) and
[`examples/gitops/repository`](../examples/gitops/repository), and measure Bun's
memory and CPU as they go. `relish apply --wait` returns once every app in the
file runs its replicas, passes its health checks and has finished rolling
out, and, for an app with a port, once every node routes to every replica. It
exits 1 naming each app that wasn't ready in time. `--build` builds the file's
`[build.*]` images first, and applies only if they all built.

**Policies.** `[policy.*]` rules in CEL, such as "apps in `prod` need a memory
limit", are kept in the council and checked on the leader before an app is
written, for `relish apply` and GitOps alike. A rule refuses the apply or only
warns, every denial names its policy, and `relish policy test` runs the same
check offline in CI. A policy can also fill in fields an app leaves out, such
as a team label, without ever overwriting one you wrote, and GitOps doesn't
mistake a filled-in field for a change. Policies can judge jobs too, an
`audit` policy only records what it finds, and `relish policy audit` and
`relish wtf` list the running apps and jobs a new policy would refuse. See [security and access](manual/10_security.md#policies).

**Your own controllers, without an operator SDK.** A controller is an ordinary
app holding a token scoped to its namespace. It reads the API and the event
stream, and claims the apps it manages with an `owner`, after which
`relish apply` and GitOps leave them alone. The JSON it reads and writes is
documented and pinned by tests, though before 1.0 any release may change it. See
[writing a controller](manual/15_writing-a-controller.md) and the example
in [`examples/controller`](../examples/controller).

**Templates, not CRDs.** A `[template.*]` has typed parameters and a body of
ordinary apps and jobs; each `[use.*]` stamps it out with its own values.
Expansion is substitution only, done when the config is read, so `relish
apply --dry-run` and GitOps show the expanded apps, policies judge them, and
the cluster stores plain apps with a note of the template that made them.
See [deploy an app](manual/01_deploy-an-app.md#templates) and
[`examples/templates/container-postgres.toml`](../examples/templates/container-postgres.toml).

**A million jobs.** Every kind of job runs on one lifecycle: a one-off job, a
cron schedule, a hook that runs before a deploy, and a task array that runs the
same command thousands or millions of times (`relish run --batch`, or a
manifest with `relish batch submit`). An array is stored as a template and a
count, not a record per task. Jobs share CPU and memory admission with your
apps, namespace quotas and per-namespace caps keep one team from starving the
rest, and an outcome the cluster accepted survives a leader change. A job picks
how it runs: a fresh container for every attempt (the default), a reused
container with each command in its own process under its own limits, or an
allowlisted host command with no isolation. `relish jobs` shows runs and their rates, and each
definition's recent outcomes; each run raises one event, and a failed run pages
through the alert webhooks. The [job manual](manual/14_batch-jobs.md)
explains it all. The [throughput demo](https://reliaburger.com/#job-throughput)
and its [qualification record](qualification/2026-10-09-timed-job-scenarios/README.md)
show what each kind of isolation costs per job; `relish bench --scenario
jobs-shared-containers` and its siblings rerun them on your own cluster, and
`--compare OLD.json` fails on a drop against an earlier report. Before
release, 0.2.0 ran 12 hours on a three-VM laptop cluster with apps, faults
and upgrades at 4,600 accepted jobs a second, against 1,158 for 100 million a
day ([record](qualification/2026-10-17-v0.2.0-job-qualification.md), [#668](https://github.com/reliaburger/reliaburger/issues/668)).
0.3.5 ran host jobs for one real 24-hour day on three 4-vCPU VMs and accepted
2,357,254,429 no-op tasks, 27,274 a second, with every node's Bun memory under
its target and its leak check passing
([record](qualification/2026-12-05-v0.3.5-day-run.md)). That's about 11% fewer
than 0.2.8's day ([record](qualification/2026-11-14-v0.2.8-memory-run.md)), with
Bun using more memory; the gap is under investigation
([#2663](https://github.com/reliaburger/reliaburger/issues/2663)).

**Self-upgrade.** `relish upgrade start` rolls a new `bun` across the cluster:
workers first, then council members one at a time, leader last. The new binary
adopts running workloads without restarting them, and a crash-looping upgrade
reverts itself. A node whose upgrade record Bun can't read never guesses: it
goes back to the previous version, and takes no upgrade until an admin runs
`relish upgrade set-aside --node <node>`, which moves the file aside without
deleting it (`relish os set-aside` does the same for an appliance's saved OS
update state). Network upgrades need two Ed25519 signatures: the release's
and your own, which `--external-key` adds as relish downloads the build for
each node's platform. Until 1.0 it works only between builds with the same
cluster formats. 0.2.3 kept 0.2.2's, and a 0.2.2 cluster rolled onto it in
place ([record](qualification/2026-10-29-rolling-walk-0.2.2-to-0.2.3.md));
0.2.4, 0.2.5 and 0.2.6 each change them again, 0.2.7 kept 0.2.6's, and 0.2.8
and 0.3.0 each change them again, so a 0.2.8 cluster starts afresh on 0.3.0;
0.3.1 keeps 0.3.0's, so a 0.3.0 cluster rolls onto it in place, and 0.3.2
moves the protocol to 61, so a 0.3.1 cluster starts afresh on 0.3.2;
0.3.3 keeps 0.3.2's (61/76), so a 0.3.2 cluster rolls onto it in place,
0.3.4 moves both to 62/77, so a 0.3.3 cluster starts afresh on 0.3.4,
0.3.5 moves both to 63/78, so a 0.3.4 cluster starts afresh on 0.3.5,
0.3.6 moves the state format to 79, so a 0.3.5 cluster starts afresh on 0.3.6,
0.4.0 moves both to 64/80, so a 0.3.6 cluster starts afresh on 0.4.0,
0.4.1 moves both to 65/81, so a 0.4.0 cluster starts afresh on 0.4.1,
0.4.2 moves both to 66/82, so a 0.4.1 cluster starts afresh on 0.4.2,
and 0.4.3 moves both to 67/83, so a 0.4.2 cluster starts afresh on 0.4.3
([compatibility before 1.0.0](releasing.md#compatibility-before-100)). A release with other cluster formats, or a
rollback to a version some node doesn't hold, is refused before anything is
recorded. To start afresh without re-applying everything by hand,
`relish cluster export DIR --seal-to KEY` writes the old cluster's apps,
scheduled jobs, namespaces, quotas, permissions, policies and sealed secrets
as `relish apply` TOML, and says what it left out; `relish cluster import DIR
--key FILE` applies them to the new cluster. A cluster can only export
itself from 0.3.6 on, so this helps from 0.3.6 onwards; we carried a 0.3.6
cluster onto 0.4.0 this way
([record](qualification/2026-12-18-v0.4.0-export-import-crossing.md))
([manual](manual/12_operations.md#carrying-your-configuration-to-a-fresh-cluster)).

**Diagnostics built for incidents.** `relish wtf` correlates cluster health into
a table of checks with what's wrong; `--short` prints only the problems and
their next steps, and `--explain` says exactly what each check tests and where
the manual covers it. `relish path` walks the network path
between two apps and labels each step observed, inferred or unavailable.
`relish test` runs a live-cluster test catalogue, and `relish bench` measures
the data plane.

**Tested like it has to survive a bad day.** Unit, property and snapshot tests
cover the logic. On top of them sit crash-recovery suites that kill the agent at every
awkward moment, multi-node failover and council-loss tests, power-cut fixtures
that pull the plug on a VM mid-write, a live-cluster test runner you can point
at your own cluster (`relish test`), and a soak that installs the signed
release the way you would on three VMs and then breaks it for hours. A
[Beta](https://reliaburger.com/features#agents-agent-gym) agent gym breaks
throwaway clusters in ways it knows and scores whatever diagnoses them, an AI
agent included, against the ground truth (`make test-gym`, from 0.2.7; Claude Code plugs in with `scripts/gym/claude_code.py`, and an open model in Ollama or llama.cpp with `scripts/gym/local_model.py`).
`relish gym run` runs the same scenarios against your
own agent in a staging namespace of your own cluster, and cleans up after
itself ([testing your agent](manual/05_chaos.md#testing-your-agent-on-your-cluster)). CI
never retries a failure. See [how Reliaburger is tested](testing.md).

**A terminal UI and a web dashboard.** Run `relish` with no arguments for the
TUI; `relish dashboard` opens the web UI through your authenticated CLI session.
The TUI scales an app with `+` and `-` on its Instances tab, after asking, as
`relish scale web --replicas 3` does from the shell. The count goes into the
app's spec, so the next apply of its file puts back the file's count.
`relish set env web POOL_SIZE=12` changes one env value the same way, as a
rolling deploy in the history and the audit log, and `relish apply -f -`
reads a manifest from a pipe.

**The manual ships in the binary.** `relish manual` is a searchable reader with
runnable examples, and `relish source` fuzzy-searches the exact source the
binary was built from: everything it takes to build it again, its tests and
its design docs, which CI proves by building from the copy inside the binary.
Neither needs a network.

### What you don't install

| On Kubernetes you'd add | In Reliaburger |
|---|---|
| etcd | Raft council inside `bun` |
| kube-proxy, CoreDNS | eBPF service map and `.internal` DNS |
| An ingress controller | Wrapper ingress |
| Sealed Secrets | Secrets encrypted to the cluster key |
| Harbor or another in-cluster registry | Pickle |
| Prometheus, Alertmanager | Built-in scraping, four built-in alert rules and webhooks (no PromQL) |
| A log shipper and store | Built-in capture, streaming and Parquet export |
| Argo CD or Flux | Built-in GitOps |
| Kyverno or Gatekeeper (validation, defaults, audit) | `[policy.*]` deny, warn and audit rules for apps and jobs, fill-only defaults, `relish policy audit` |
| Helm charts or a CRD and its operator (the expansion half) | `[template.*]` and `[use.*]` |
| Argo Workflows or a Celery-style queue | Built-in jobs, cron, hooks and task arrays (queues and fair share are planned) |
| Chaos Mesh or Litmus | `relish fault` |
| Grafana (for the basics) | TUI and web dashboard |

Config is TOML. The [whitepaper](whitepaper.md) explains the architecture
and its trade-offs; the [design docs](design/) cover each subsystem. Each
design doc opens with three lines: `Status` (shipped, partly shipped or
design only), `Reconciled against` (the release someone last checked the
whole doc at, or "not reconciled") and `Sketches` (the sections that describe
design nobody has built yet). A test keeps the header on every doc, and a
Rust listing whose types aren't in the tree carries a sketch label.

## Scope and limits

- **Container clusters run on rootful Linux Runc with eBPF.** Set
  `[ebpf] enabled = true`; policy recovery also needs bpffs at `/sys/fs/bpf`.
  Bun owns every Runc container durably. It records the original execution,
  service allocation and kernel policy before publishing a workload, adopts
  running containers again after a restart, and keeps those records until
  runtime exit and every required cleanup confirmation succeed. Changing the
  runtime or enforcement mode can't bypass existing ownership, and uncertain
  recovery holds back readiness instead of guessing.
- **Rootless Runc is standalone only.** Bun refuses `--cluster` when Runc runs
  without root, including when it picks Runc automatically. Rootless nodes get
  host-port forwarding through `slirp4netns`, without eBPF policy, workload DNS
  or resource limits.
- **Declarative image workloads need root mode.** App specs request writable
  root filesystems, and rootless Runc only supports read-only roots; see the
  [runc notes](#runc-linux).
- **macOS runs containers through a managed Linux VM**
  ([quickstart](quickstart.md)). Direct Apple Container is disabled; native
  macOS Bun runs process workloads.
- **The released macOS CLI is Apple silicon only.** 0.2.1 is the last release
  with an Intel macOS build; on an Intel Mac, use a Linux host
  ([#1018](https://github.com/reliaburger/reliaburger/issues/1018)).
- **Native processes are foreground-only.** See the
  [ProcessGrill contract](#processgrill-built-in-fallback).
- **Clusters start fresh.** There's no upgrade path from development builds:
  Bun refuses their state, snapshots and backups, so create a new cluster.
  Rolling upgrades need matching protocol and state formats; see the
  [compatibility policy](releasing.md#cluster-compatibility).
- **Three nodes are what's qualified.** Every release is soaked on three
  nodes, and [clusters of hundreds of nodes](https://reliaburger.com/features#cluster-clusters-of-hundreds-of-nodes)
  are Alpha, measured on simulated nodes only. The
  [hollow-node record](qualification/2026-10-28-hollow-nodes.md) found the
  leader refusing report connections from 500 nodes up, fixed in 0.3.4
  ([#1411](https://github.com/reliaburger/reliaburger/issues/1411)). On
  v0.3.5 a 1,000-node hollow cluster joins in about 37 s
  ([#1413](https://github.com/reliaburger/reliaburger/issues/1413)) and small
  applies take 15 ms at the median and 40 ms at p99
  ([#1412](https://github.com/reliaburger/reliaburger/issues/1412); hollow
  nodes on one Mac, 4 December 2026), but the
  leader's quorum round before every write keeps the tail slow
  ([#2633](https://github.com/reliaburger/reliaburger/issues/2633);
  [record](qualification/2026-12-01-v0.3.5-hollow-nodes-1000.md)).
- **Alerts are four built-in node rules.** CPU, memory and disk thresholds,
  delivered by webhook; you can't define your own rules yet
  ([manual](manual/04_observability.md#alerts)).
- **One Bun per writable image store.** Registry startup claims exclusive
  ownership of the image store's upload directory.
- **Test volumes have no snapshots.** Disposable test-volume snapshots aren't
  supported.
- **Ingress certificates don't come from ACME.** Use the cluster CA or supply
  your own files.
- **No PromQL.** Metrics are read through `relish metrics` (rates, latest
  values, a histogram's mean and percentiles, and latency by request rate
  with `--by-load`), the dashboards and the API.
- **`fault bandwidth` is refused** until it's implemented
  ([#366](https://github.com/reliaburger/reliaburger/issues/366)), and `fault
  delay` needs runc containers.
- **Kubernetes import covers the kinds listed [above](#whats-in-the-binary).**
  Anything else is reported, not applied.
- **Cron doesn't catch up.** It skips firings missed during a crash, and a job
  whose outcome is unknown skips its later firings until you settle it with
  `relish batch replay` ([Jobs and cron](#jobs-and-cron)).

## Operating notes

### Names

App and job names, their namespaces and namespace declarations must be lowercase
DNS labels: 1–63 ASCII letters/digits/hyphens, with a letter or digit at each end.
Omit a namespace to use `default`; an explicitly empty namespace is invalid.
Bun also refuses fresh app/job IDs that belong to another workload, including
stopped cleanup owners. For example, `worker-g1` can't claim replica zero while
generation one of `worker` owns that ID in the same namespace. Use another name
or retire the existing owner first; runtime IDs are never silently renamed.

### When startup refuses

Bun refuses to start when a workload ownership record is unreadable or
malformed, when a record's canonical ID disagrees with its app, namespace or
replica, or when runtime adoption fails. It validates the whole inventory before
touching any instance and keeps records and identity files for recovery. Inspect
the reported path or runtime error, repair it and retry. Don't delete ownership
records to get past the refusal while workloads may still be running.

The registry's startup sweep works the same way. A busy owner, an unexpected
entry, a symlinked upload directory or a cleanup error refuses startup with
context. Repair the reported condition rather than removing a live owner's lock
file. A normal restart reclaims abandoned temporary uploads; clients restart
interrupted pushes.

### Stopping and retiring workloads

Stop, retire, rollback and halt all wait for confirmed cleanup: runtime exit,
kernel backend withdrawal, mount and network teardown, and removal of identity
and adoption records. If any step fails, Bun reports the error and keeps
ownership, so the cleanup can be retried; it never reports Stopped for a
workload it can't prove has stopped. Rolling and blue-green deployments keep
both generations when the old one's exit is uncertain, and a rollout that fails
never ends with fewer replicas than it started with. In a cluster the leader
rolls a spec change out within one surge and unavailable budget for the whole
app, held in Raft, and a spec whose rollout fails is marked `RolloutFailed`
instead of being retried. A failed final kernel
backend publication is a deployment error, and the running workload stays owned.

From 0.4.1, `relish move NAMESPACE/APP --to NODE` moves one replica to
another node, cold, and its managed volumes with it: the source writes a
fence to its disk and stops the replica before the target may start it, so
it never runs twice, and it keeps its name, service and DNS. The target
checks every file of the volume by SHA-256 before it takes over, and the
source keeps its old copy for a day. `relish move status` and `relish move
cancel` follow and stop moves, and `relish drain --move-volumes` moves a
node's volume apps as it drains
([manual](manual/12_operations.md#moving-a-replica-to-another-node), #657).

From 0.4.2, `[app.NAME.standby] max_loss = "5m"` gives a volume app with
one replica a standby: the leader picks a second node with its volumes on
Btrfs, and every half of `max_loss` that node pulls a consistent copy, the
whole volume first and then only what changed, as `btrfs send` streams
checked by SHA-256. When the app's node has been dead for two minutes and
its writer lease has run out, the leader starts the app on the standby's
newest copy, losing no more than `max_loss`, and the old home becomes the
standby when it returns; `relish volumes failover` does it sooner for a
home you know is off
([manual](manual/11_images-and-volumes.md#standby-copies),
[failing over](manual/12_operations.md#failing-over-onto-a-standby), #2114).
`relish snapshot restore --from` puts an app's archives back onto any node
([manual](manual/11_images-and-volumes.md#restoring-onto-any-node)),
`relish snapshot rehearse` restores them into a scratch copy, checks it and
removes it ([manual](manual/11_images-and-volumes.md#rehearsing-a-recovery)),
and `relish inspect APP` says what losing each node would do to the app
([manual](manual/07_diagnostics.md#if-a-node-dies)).

Each runtime confirmation step (accepting a stop request, accepting a
force-kill, and reporting exit after the kill) has its own deadline, separate
from the workload's drain grace:

```toml
[runtime]
stop_confirmation_timeout_secs = 10  # default; zero is rejected
```

Raise it on hosts where `runc kill` routinely answers slowly under load. A
stop that outlasts it is reported as unconfirmed and retried, never as
Stopped.

An app can choose how it's stopped: its signal, its grace after the signal,
and a command run inside it first, with its own bound (#1121). A failing
`pre_stop` is logged and the stop carries on:

```toml
[app.web]
image = "nginx:alpine"
stop_signal = "SIGQUIT"
stop_grace = "45s"
pre_stop = ["/bin/sh", "-c", "sleep 2"]
pre_stop_timeout = "10s"
```

An app can ask for a few runtime knobs: added capabilities, namespaced
sysctls and host devices (#1122). Each needs two keys, the node's `[runtime]`
allowlist and the token's `host-exec`, and the scheduler places the app only
on a node that allows all of them:

```toml
[app.files]
image = "ghcr.io/example/files:2.0"

[app.files.runtime]
capabilities = ["SYS_ADMIN"]
sysctls = { "net.core.somaxconn" = "4096" }
devices = [{ path = "/dev/fuse", permissions = "rw" }]
```

A capability the container's own namespaces can't use is refused when the
config is parsed: the network ones, and every one the kernel checks against
the host whatever the container holds, such as `CAP_SYS_TIME` or
`CAP_SYS_NICE` (#1427, #1474). The [security manual](manual/10_security.md)
lists which work.

### Jobs and cron

Jobs arrived in 0.2.0. 0.3.0 changes the cluster formats, so a 0.2.8 or older
cluster starts afresh
([compatibility before 1.0.0](releasing.md#compatibility-before-100)). The
[job manual](manual/14_batch-jobs.md) covers jobs in full.

Every job, cron occurrence, hook and task array runs on one lifecycle: a durable
definition, a run with a trigger identity, and indexed tasks the leader hands to
workers with room for them. A TOML job sets its policy with the manifest's field
names: `max_attempts` (default 4, or 1 for a hook), `task_timeout_secs` (default
no deadline, or 600 seconds for a hook), `overlap` for cron and
`replay_unknown`. An observed failure can retry after confirmed cleanup. An
unknown outcome stays `unknown` across restarts and is never replayed
automatically unless the job set `replay_unknown = true`. After checking the
job's external effects, acknowledge the exact grant:

```sh
relish batch replay 42 --node worker-2 --grant-digest DIGEST --acknowledge-side-effects
```

`relish apply jobs.toml --rerun-jobs` only starts a fresh apply operation, so
succeeded jobs run again; it doesn't clear an unknown outcome. The replay API
requires user deployment authority and workload scope; internal service
credentials can't authorise it.

Cron schedules are UTC and use the Kubernetes CronJob dialect, including names
and `@daily`-style macros. Cluster and standalone apply both register them, and
the leader claims each matching minute durably. Missed minutes are skipped;
there's no catch-up and no exactly-once promise. A job with an unknown outcome
skips later occurrences until it's settled.

`relish run --batch`, `relish batch FILE` and `relish batch submit` print an
idempotency key before sending. If a submission times out, retry with
`--idempotency-key KEY` and the cluster returns the runs it already admitted.
Manifests and JSON `tasks` refuse unknown fields, so a typo fails at
`--dry-run` rather than falling back to defaults.

Each job definition keeps its last ten run outcomes after a run's own detail
is pruned (`relish jobs --definitions`, and the dashboard's job card). The
leader records one event per run, never per task, and sends failed and
unknown-outcome runs to the alert webhooks. Every node exports `job_*`
counters, a duration histogram and task CPU and memory, labelled only by
namespace, definition, profile and node, and `relish top` lists running array
tasks. See [job history, metrics and events](manual/14_batch-jobs.md#job-history-metrics-and-events).

`relish test --filter jobs` creates durable leases on the receiving node for
batch jobs and cron registrations; keep using the same node endpoint for a
lease's lifetime. Creation needs an unscoped credential and the server's
isolated-workload test grant. Leased test work stays on the receiving node.

Apply `run_before` migrations and their dependent apps together in the same
namespace. The cluster records ownership before execution and publishes app
revisions only after positive zero exit and durable success confirmation. A
known failed migration can be corrected explicitly; an unknown outcome,
leadership change or recovery keeps its claim held without automatic replay.

`relish batch` gives each accepted job a distinct execution identity. Repeated
logical labels retain their original namespace for scoped status and logs;
select an explicit instance to read a particular run. Internal dispatch retries
reuse the durably owned attempt and cannot launch it twice. Batch submission
rejects `schedule` and `run_before`; use ordinary apply for those declarations.

Replay history is finite and never pruned into identity reuse. The council keeps
at most 131,072 ownership entries or 32 MiB of encoded history, and each runner's
job checkpoint is limited to 16 MiB with room reserved for active transitions.
Full history refuses new admission while preserving existing executions. Further
admission then requires a fresh cluster. See [batch execution ownership](book/08-breaking-things-on-purpose.md)
for acknowledgement uncertainty, retry and retirement semantics.

Apps and batches share committed capacity reservations across leader changes.
Clustered batch admission requires a live capacity publisher, reports from the
current Raft term and unexpired local receive deadlines. Missing evidence returns
503. Planning and registration have a five-second budget; a late committed
reservation stays held and that timed-out request dispatches no work. Unknown
runtime outcomes retain capacity. Durably retired nodes are excluded even while
gossip still advertises them as alive.

### Registry behaviour

- A manifest push persists its catalogue before acknowledging. 201 means the
  catalogue accepted it (blob replication may still be running); 503 means the
  Raft commit wasn't confirmed, so retry.
- Clustered workers and followers forward writes to the authenticated leader.
  Repository reads and `relish images` also use the leader's
  committed view; if the leader is unreachable you get 503, not an empty
  catalogue.
- Pushing identical bytes into another repository keeps independent tags and
  signatures; retiring one repository leaves the other copy intact.
- A chunked upload belongs to the credential that created it. Continue and
  complete it with that same credential; revoked or abandoned uploads expire
  through the normal reaper.
- Writes under `rbtest-…/` require the exact authenticated test lease owner and
  the `x-reliaburger-test-lease` header. Only the owning application lease can
  depend on those images.
- Direct pulls and Pickle verify pinned manifests, platform indexes and
  configuration bytes before caching them, and retry transient upstream errors
  up to four times within a fixed deadline. OCI index selection targets Linux
  containers even when the client runs on macOS.

### Test volumes and leases

Lease-owned test volumes and generated configuration have durable provisioning
records. Ordinary Stop and rescheduling keep their data; lease retirement
removes it only after confirmed runtime cleanup, and failed unmounts keep
cleanup pending. Host-source volumes and ordinary application data stay outside
test ownership. A worker that can't return to confirm cleanup keeps it pending;
see [decommissioning a node](#decommissioning-a-node).

### Reporting limits

Reporting refuses messages over 1 MiB or with more than 100 events;
`reporting_tree.max_events_per_report` only supports 100. Admission failures
appear in node logs. State snapshots refresh on the next tick and metrics retry
the last five minutes; longer gaps need the retained node-local data. See
[reporting admission](book/11-eyes-everywhere.md#reporting-has-an-admission-boundary).

### Configuration changes

Upgrade metadata endpoints are selected with `relish upgrade check --url`; node
TOML rejects the obsolete `[upgrades] release_url` key. Ingress uses unweighted
round-robin on Bun's shared runtime, with no separate strategy or worker-thread
setting. `relish setup` checks node version and critical subsystem readiness
before reporting success; a startup timeout returns an error with the log path.

## Prerequisites

### Rust toolchain

Reliaburger requires Rust 1.97 or later (2024 edition). CI checks every target
with the minimum compiler against `Cargo.lock`; release builds use Rust 1.98.0. Install via
[rustup](https://rustup.rs/):

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Follow the prompts (defaults are fine), then restart your shell or run:

```sh
source "$HOME/.cargo/env"
```

Verify:

```sh
rustc --version   # needs 1.97+
cargo --version
```

To use the same compiler as release builds:

```sh
rustup toolchain install 1.98.0
cargo +1.98.0 build --locked --bins
```

### Platform build tools

**Linux** (Debian/Ubuntu):

```sh
sudo apt install build-essential pkg-config
```

**Linux** (Fedora):

```sh
sudo dnf groupinstall "Development Tools"
```

**macOS**:

```sh
xcode-select --install
```

## Container runtimes (optional)

For 0.4.2, Bun selects Linux runc or the built-in process runtime. macOS containers run through managed Linux VMs. **ProcessGrill** (plain OS processes) is the built-in fallback that works everywhere without extra software — you don't need to install anything else to get started.

### runc (Linux)

[runc](https://github.com/opencontainers/runc) is the reference OCI container runtime. Docker and containerd use it under the hood.

**Install on Ubuntu/Debian:**

```sh
sudo apt install runc iproute2 nftables
```

**Install from GitHub releases:**

Download the latest binary from [github.com/opencontainers/runc/releases](https://github.com/opencontainers/runc/releases) and place it in your `PATH`.

Notes:
- Rootless runc is standalone only: Bun refuses `--cluster` without root. It supports read-only OCI roots and path-based test bundles, and uses `slirp4netns` for outbound networking and published ports, restoring that userspace network across Bun replacement. Declarative app specs currently request writable roots, so normal image workloads must use root mode until Reliaburger owns a safe unprivileged snapshotter; they never fall back to a shared writable image tree.
- Rootless resource limits remain unsupported and fail admission because Reliaburger doesn't create a delegated user cgroup. Ubuntu hosts that set `kernel.apparmor_restrict_unprivileged_userns=1` also need an AppArmor policy permitting the installed Bun binary (or that restriction disabled) before runc can write UID/GID maps.
- Bun keeps Runc bundles and state under `<storage.data>/instances/runc/` and uses the selected `storage.images` directory for its image cache. Explicit Runc selection and automatic detection both follow these node paths, including any storage fallback reported at startup.
- OCI images are pulled from Docker Hub automatically when the spec's `image` field is set (e.g. `alpine:latest`)
- Root-mode writable images use one private OverlayFS upper per workload over the shared content-addressed image generation. A restart or Bun adoption reuses that workload's upper; exit and kill unmount it.
- runc 1.3.0 to 1.3.5 and 1.4.0 to 1.4.1 can lose a fast `runc exec` command's exit ([runc#5208](https://github.com/opencontainers/runc/issues/5208)); Ubuntu 24.04 ships 1.3.4. Bun answers for a missed exit after 2 s and logs it, and `relish wtf` notes such a runc on its `runc` row. Take 1.3.6 or 1.4.2 when your distribution ships them.
- To run provisioned Linux runtime tests: `sudo make test-linux`
- OCI protocol tests use a local digest-pinned registry fixture; they need no public registry

Rootful runc reserves up to 509 container addresses per node durably. Exhaustion
refuses new creation. Addresses become reusable only after confirmed network
teardown and nftables forwarding inspection; retain `.network-leases.json` with the runtime bundle state across
restarts. Uncertain teardown keeps its reservation for explicit cleanup.

On a direct Linux host, its firewall must permit forwarding between Reliaburger's
container interfaces and the required destinations. Bun enables IPv4 forwarding
but does not override another firewall's DROP rules or policy. A host can reach
both containers while container-to-container traffic is still blocked. Use the
managed VM quickstart for a dedicated host configuration; check existing Docker
or operator firewall rules when diagnosing direct-host connectivity.

### macOS containers: managed Linux VMs

For 0.4.2, run containers through the [managed laptop quickstart](quickstart.md):

```sh
relish setup --quickstart --nodes 3
```

Relish provisions Linux VMs with runc through Lima, 2 GiB each, or 1 GiB with
`--profile lite` from 0.3.5 (coarser metrics, at most 256 open API
connections from 0.4.0, about 450 MiB for apps per node; [getting started](manual/00_getting-started.md#small-machines-the-lite-profile)).
Native macOS Bun supports
foreground process workloads. Direct Apple Container selection is disabled,
even when its CLI is installed: interrupted CLI requests can outlive Bun and
mutate the Apple daemon, and their recovery guarantees are not yet complete.
The adapter and its manual development tests remain in the repository for future
work; they are outside the 0.4.2 runtime profile.

### ProcessGrill (built-in fallback)

Spawns native processes on macOS and Linux, without namespaces, cgroups or rootfs
isolation. Useful for development and testing without a container runtime.

Bun records process intent before execution and reconciles it on startup, even
if a crash prevented the later adoption record. Completed jobs preserve their
exit code. An application deployment requires durable adoption metadata before
success is acknowledged; failed writes retain cleanup ownership and return an
error. Lost owner processes remain uncertain and require operator investigation.

Process `relish exec` commands use child owners too. Cancelling the runtime request or killing Bun
closes its owner socket and triggers command retirement; application cleanup
waits for those owners and their foreground children. Each application permits
sixteen concurrent exec requests. A one-shot exec has a five-minute deadline,
64 KiB request limit and 1 MiB combined stdout/stderr response limit. A
streaming exec session hands the owner the command's terminal or pipes, has no
deadline and ends when its socket closes. Commands inherit the host
environment and run without container isolation.

**0.4.2 contract: foreground workloads only.** The main process stays under Bun's
supervision and children must remain in its supervised process group. A service
can run unattended and spawn workers; foreground does not mean an open terminal.
Use the application's foreground/no-daemon option. A shell wrapper should `exec`
the server, or wait for its children. Do not detach into a new session or process
group, daemonise, or hand work to an external service manager.

If those restrictions don't fit, use **Linux containers**: runc on Linux or the
[managed Linux cluster](quickstart.md) on a laptop. Process groups are a
cooperative supervision contract, not a security boundary for untrusted code.
Bun keeps cleanup ownership whenever it can't confirm the process has gone.

No installation needed. This is what you get by default.

## Building

The portable test gate requires cargo-nextest 0.9.151 or newer. 0.9.145 fixed
capture-pipe inheritance between concurrent macOS tests, which could make a
completed test appear to leak a child process, and 0.9.151 is past
[GHSA-vc25-qg58-w57c](https://github.com/nextest-rs/nextest/security/advisories/GHSA-vc25-qg58-w57c).
CI pins 0.9.151 and treats a leak as a failure at the existing 100 ms deadline.

```sh
cargo install cargo-nextest --locked --version 0.9.151
```

The [Makefile](../Makefile) provides all build targets:

```sh
make build       # compile (debug)
make release     # compile (optimised)
make test        # portable nextest suite
make test-doc    # Rust documentation examples
make test-linux  # provisioned Linux runtime/kernel suite
make test-rootless-runc # non-root runc/slirp replacement proof
make lint        # clippy with warnings as errors
make audit       # RustSec advisory and dependency-maintenance gate
make outdated    # report crates behind crates.io (never fails)
make fmt         # format with rustfmt
make ci          # portable format, lint, test, doctest and CI-script checks
make ci-bench    # make ci, then the gossip benchmarks
make clean       # remove build artefacts
```

Or use cargo directly:

```sh
cargo build
cargo test
```

## Testing and benchmarking

### Test suites

```sh
make test                  # portable nextest suite
make test-doc              # doctests (nextest does not run them)
make test-macos            # what the macOS CI job runs: relish and the macOS-only tests
make test-slow             # genuine wall-clock acceptance tests
sudo make test-linux       # runc, netns, eBPF, Btrfs, Buildah and root-only tests
make test-rootless-runc    # rootless runc port and replacement test (never sudo)
make test-cluster          # failover, healing, recovery, placement and chaos
make test-hollow           # a three-member council and twenty hollow nodes (#1401)
make test-gym              # the agent gym's scenarios on throwaway clusters, scored (#1086)
make test-gym-user         # relish gym run on a throwaway cluster: baseline, then Ctrl-C, nothing left (#1683)
make test-upgrade-node     # real single-node binary replacement
make test-upgrade-cluster  # real rolling cluster replacement
make coverage              # portable suite under line coverage (LCOV) and the floor
make coverage-html         # HTML report from the last make coverage run
make audit                 # fail on new RustSec dependency findings
```

Tests that need hardware or a reboot (Apple Container, NVIDIA GPU, host
reboot) aren't run by CI. The [test harness design](design/test-harness.md#tests-no-ci-job-runs)
lists them and how to run each. `make test-s3` starts its own throwaway S3
server, and CI runs it too ([S3 in CI](testing.md#s3-in-ci)).

`make test` runs only tests that can execute truthfully on an ordinary developer machine.
Provisioned tests use `#[ignore = "requires …"]`; their named target enables the prerequisite,
selects ignored tests only and fails if its filter finds no tests. Target-specific code uses
`#[cfg(...)]`, so Linux-only tests are reported separately rather than pretending to pass on
macOS. Retries are disabled.

The deferred Apple Container adapter has manual development tests on Apple silicon;
these aren't a release acceptance gate. See the [test harness design](design/test-harness.md)
for the audit, exact suite contracts and CI mapping.

### Fuzzing

The decoders that read bytes from another machine (gossip, Raft frames, DNS,
the API's bearer check, ingress requests, the netboot TFTP, DHCP and disk
reports, backups, OCI manifests, join CSRs, app and node TOML) have
[cargo-fuzz](https://rust-fuzz.github.io/book/cargo-fuzz.html) targets in
`fuzz/`. See [testing.md](testing.md#fuzzing), which ranks the decoders still
without one.

```sh
make fuzz-corpus-check  # every target body over its checked-in corpus, on stable
make fuzz-smoke         # every target for FUZZ_SECONDS (default 10); needs nightly and cargo-fuzz
```

### Mutation testing

A pull request that touches `src/` gets a non-blocking
[cargo-mutants](https://mutants.rs/) job on the lines it changes, and a weekly
run takes the week's changes on `main`. The job summary links a pre-filled
`missed-mutant` issue for each mutant no test caught. See
[testing.md](testing.md#mutation-testing).

```sh
cargo mutants --file src/onion/dns.rs   # mutate one file and run the portable suite against each mutant
```

### Benchmarks

Gossip protocol benchmarks use [criterion](https://docs.rs/criterion) for statistical analysis with regression detection.

```sh
make bench         # reproducible transport and 5-250 node measurements, one scheduling pass on 1k and 10k nodes, and policy evaluation for 10-1,000 policies
make bench-large   # reproducible 500 and 1,000 node measurements
make bench-task-arrays  # in-process task-array costs and the fork/exec floor
```

CI runs all three on pushes to `main` and nightly. A pull request runs the
gossip benchmarks when it touches `src/mustard/` or the gossip benches, and the
task-array benchmarks when it touches the task-array leader, node pool,
executor, range sets or `benches/task_arrays.rs`. The gossip numbers gate
nothing; the task-array job fails only on a benchmark more than twice as slow
against main's last baseline as the rest of its run, or on a run whose median
benchmark is. The on-disk ledger benchmark only reports, since it measures
the runner's disk; its tmpfs twin is gated. The job keeps its Criterion output
for 90 days
([how](testing.md#benchmarks-in-ci)).

The fast benchmarks (`cargo bench --bench gossip`) are the ones to run regularly — they catch performance regressions in the gossip protocol. Results are stored in `target/criterion/` and criterion reports whether performance changed between runs.

The large benchmarks (`cargo bench --bench gossip_large`) test the same convergence logic
at 500 and 1000 nodes. They maintain a seeded, incrementally sorted peer index so the
benchmark measures protocol work rather than repeatedly allocating and sorting membership
snapshots. Setup and convergence are reported separately, and non-convergence fails rather
than returning a sentinel duration.

The 10k target checks the per-node production invariant: one real Mustard node ingests a
10,000-member table through bounded gossip messages, can select a probe target and exposes
every learned update through fixed-size dissemination batches. It also answers
anti-entropy push-pull requests within eight datagrams each, sweeping all 10,000 members.
Full 10,000-node all-to-all simulation would allocate 100 million membership records on one runner. That measures one
machine pretending to be a datacentre, and did not finish inside its 90-minute budget.
CI uploads Criterion data; it does not enforce regression percentages until measurements
are stable on consistent hardware.

## Running

### Portable first run

This path needs no container runtime. Build all binaries first because the
workload itself is the `testapp` binary, which the example app runs as a host
`exec` workload. The example node config allows that binary; start Bun from the
repository root:

```sh
cargo build --bins
target/debug/bun --runtime process --config examples/node/process-runtime.toml
```

Leave Bun running. In a second terminal:

```sh
target/debug/relish apply examples/phase-1/proc-first-run.toml
target/debug/relish status
target/debug/relish apps
target/debug/relish top
```

You should see the `hello` workload in `Running` state. Open
<http://127.0.0.1:9117/> for the dashboard. The process runtime supervises a
real OS process, but it doesn't isolate it, and it runs no images: an app with
an `image` needs a container runtime. Use Linux runc (through the managed VM on
macOS) for container workloads.

### Node agent (bun)

The bun agent manages container lifecycle, health checks, and the local HTTP API.

```sh
cargo run --bin bun
```

Options:

| Flag | Default | Description |
|------|---------|-------------|
| `--config <path>` | (none) | Path to node config TOML file |
| `--listen <addr>` | `127.0.0.1:9117` | API listen address |
| `--runtime <name>` | `auto` | Runtime: `auto`, `process`, `runc` or `mixed` (Linux development) |

Examples:

```sh
# Start with auto-detected runtime (default)
cargo run --bin bun

# Force process runtime (no container tools needed; host exec/script apps only)
cargo run --bin bun -- --runtime process --config examples/node/process-runtime.toml

# Use a custom loopback address
cargo run --bin bun -- --listen 127.0.0.1:9217

# Load node configuration from file
cargo run --bin bun -- --config node.toml
```

The agent prints its version, the commit it was built from, and the runtime
it selected on startup:

```
bun: reliaburger node agent v0.2.0-dev (3fcb1fd)
bun: auto-detected runtime: process
bun: API server listening on 127.0.0.1:9117
```

Stop with `Ctrl-C` — the agent shuts down gracefully.

An empty token store is a local bootstrap window: administrative routes are
open so the first cluster token can be created. Bun therefore accepts only an
IP-literal loopback `--listen` address in that state. Wildcard, routable and
hostname listeners are rejected before subsystem startup. Initialise an
authenticated cluster and create the first admin token before exposing the API
on a non-loopback address.

After bootstrap, cluster-wide token management, node join tokens, secret
rotation, image signing, self-upgrades (start, apply, rollback, resume) and
leader elections require an **unscoped Admin** credential. An Admin
restricted by `--apps` or `--namespaces` cannot use those global operations.
Ordinary `[namespace]` quota, `[permission]` and `[policy]` declarations also
require an unscoped Admin; a Deployer can apply workloads within its scope and configured
permissions. Apps and jobs receive the same admission checks before any part
of a manifest changes state. Lease-owned test namespace declarations retain
their separate ownership checks. An administrator overriding another credential's
lease ownership must also be unscoped, for both inspection and cleanup.

### Secure cluster initialisation

`relish init` generates the cluster PKI, the first node's identity and a
`reliaburger.toml` that requires mTLS. Start the cluster with that generated
configuration; no security switch needs hand-editing:

```sh
sudo target/debug/relish init cluster --cluster-name prod --node-id node-01 \
  --root-backup ~/prod-root-backup.age
sudo target/debug/bun --cluster --runtime runc --config cluster/reliaburger.toml
```

The output directory is created if it doesn't exist. As root on Linux with
`runc` installed, `relish init` also turns on `[ebpf]` and `[dns]`, so
namespace isolation is enforced from the first deploy (build Bun with
`--features ebpf`; it refuses to start a rootful runc node without the data
path). Leave Bun running and,
from another terminal, mint the first administrator token over the generated
cluster CA before doing anything else:

```sh
export RELIABURGER_TOKEN="$(target/debug/relish \
  --ca-cert cluster/identity/root-ca.crt \
  token create --name first-admin --role admin)"

target/debug/relish --ca-cert cluster/identity/root-ca.crt apply cluster/app.toml
target/debug/relish --ca-cert cluster/identity/root-ca.crt status
```

`init` asked for a passphrase and sealed the root CA's private key into
`--root-backup`, its only copy (`--passphrase-file` or `--recipient` for your
age key, in a script). Check it offline against the fingerprint `init`
printed, and keep it off the cluster:

```sh
target/debug/relish ca verify ~/prod-root-backup.age --fingerprint sha256:...
```

The same file is what replaces an intermediate CA later:
`relish ca rotate --role node --root-backup ~/prod-root-backup.age` signs the
cluster's new Node CA on your machine, and `--finalize` retires the old one
once every node has moved (see the manual's security chapter).

This is a one-node Raft cluster: clustered code paths are live, but it cannot
survive a node failure. The API listens at `https://127.0.0.1:9117`. On macOS, use the [managed Linux VM quickstart](quickstart.md) for containers.

To grow this into a resilient three-voter council, mint one token per new
node. Join tokens are deliberately separate from API bearer tokens:

```sh
JOIN_NODE_02="$(target/debug/relish \
  --ca-cert cluster/identity/root-ca.crt \
  join-token create --node-id node-02 --ttl 15m)"
JOIN_NODE_03="$(target/debug/relish \
  --ca-cert cluster/identity/root-ca.crt \
  join-token create --node-id node-03 --ttl 15m)"

# Run this on node-02 after provisioning the binary, cluster master key and
# a node-specific config. Repeat with JOIN_NODE_03 and node-03.
target/debug/relish join --token "$JOIN_NODE_02" --node-id node-02 \
  --identity-dir identity \
  --ca-fingerprint sha256:<ROOT_CA_FINGERPRINT> \
  https://<CURRENT_LEADER>:9117
```

Set each joiner's `[cluster].join` to an existing member's gossip address
(port 9443 by default), give it unique storage paths and ports, and then start
`bun --cluster` with that config. `relish join` enrols identity only; it
doesn't provision or start the node. Token creation accepts `--ttl` from `1s`
to `1h` (default `15m`), requires an Admin bearer after bootstrap, commits only
the token hash and expiry to Raft, and prints the plaintext once. During an
election, retry against the current leader: a follower returns an error and
does not commit or disclose a usable token.

For the whole walkthrough on three Linux VMs or bare-metal servers you
already run, from packages and firewall rules to systemd units, see
[Running Reliaburger on your own Linux servers](linux-servers.md).
To turn spare mini PCs or thin clients into appliance nodes over the network
instead, with no distro to install, see
[Bare metal: the appliance and netboot](manual/17_appliance.md). `relish
netboot --stream-logs` prints each machine's kernel and boot logs as it
installs and boots, so a machine with no serial port needn't be watched on its
monitor, and `relish os boot-logs --to <address>|--off` turns that on or off
later on a claimed cluster. Once it's a node, its monitor shows a
read-only dashboard: status, metrics, workloads, the cluster, versions and
logs, plus a hidden invaders game on `7`. The game's
kill mode, where a hit kills that instance as an audited Smoker fault, stays
off until a cluster admin sets `[appliance] console_chaos = true` with
`relish os settings --set FILE`; `relish os settings` shows it. Three Dell Wyse 3040s went from power-on to a
working cluster in about 25 minutes in the exit test; its
[record](qualification/2026-11-20-wyse-3040.md) has the go/no-go: go, after
the lab's retests of the broken-update fallback on 0.3.5's builds. From 0.4.1
the same lab is every minor release's hardware lane,
[`image/lab/run-lab.sh`](../image/lab/README.md#9-the-hardware-lane), which
writes a `DATE-vX.Y.Z-hardware.md` record in `qualification/`.

Keep `[cluster].name` identical on every node. `relish init`, `relish setup`
and `relish dev create` write it for you; Bun validates it as a DNS-style SPIFFE trust domain.
The value is immutable for the life of the process and becomes the prefix of
app, job and build-signer identities, for example
`spiffe://prod/ns/default/app/api`.

The generated security section contains the material paths and the secure
mode:

```toml
[security]
master_key_path = "cluster/prod-master.key"
bootstrap_path = "cluster/prod-security-bootstrap.json"
identity_dir = "cluster/identity"
require_mtls = true
```

With this mode, Raft and reporting require mutually authenticated node
certificates. Peer API calls also present their node certificate and check the
live revocation list; Relish and browsers may omit a client certificate and
authenticate with a bearer token or session cookie over TLS.

Deployment drains retain requests already using an ingress backend, including
captured failover candidates. The drain deadline cancels HTTP and WebSocket
work; completion requires the request guards to release. A stalled downstream
reader cannot prevent cancellation of the upstream response. Ordinary Stop uses
the same ingress drain before runtime retirement; automatic restart waits across
agent ticks for captured requests to release before killing its predecessor.
Stopped-runtime cleanup also retains identity/adoption records and address
ownership until captured requests release; an incomplete cleanup can be retried.

Automatic application restarts refresh DNS and ingress with the replacement's
confirmed address. Applications with health checks stay out of healthy routing
until a successful probe; failed backend publication retains cleanup ownership.
From 0.4.0 a failing health check withdraws an instance from routing at once
but restarts it only after `restart_after` (60 s) without a return to ready, a
slow starter gets its `startup_timeout` (300 s) before it's given up, and a
`tcp` check covers services that don't speak HTTP (#634).

Cluster-signed ingress leaves renew on the first handshake after half their
validity period. Idle hosts renew when clients return; expired cached leaves
are never reused. Operator-supplied ingress certificate/key files reload once
per second as a validated pair. Invalid replacements retain the previous pair
only until its expiry; existing connections continue. Ingress disables TLS
session resumption, so reconnects validate the current certificate. API, registry
and ingress TLS connections have a one-hour lifetime, including WebSocket
upgrades. HTTP draining starts 30 seconds before that limit; clients of
long-lived streams must reconnect.

With a generated mTLS cluster configuration, Bun renews its node leaf at the
midpoint of the signed validity window. It contacts the current leader using
its existing TLS identity and service token, keeps the new private key local,
and persists the validated response before publishing it to API/registry,
Raft/reporting and internal HTTPS consumers. Failed requests or saves leave the
current identity installed and retry after five seconds. Leader changes don't
require a process restart.

Node identity persistence uses a private atomic `node.bundle.json`; the PEM
files are exports, and editing them does not update the running identity.
Diagnostics report the current serial, expiry and renewal worker state. A node
without the required master key/service token cannot renew automatically. An
identity that expired while offline needs authorised re-enrolment. Leaf renewal
does not rotate the cluster CAs; CA rotation remains separately tracked.

`require_mtls` defaults to `true`, so a node config with no `[security]`
section fails closed: `bun --cluster` with no identity on disk refuses to start
and tells you to run `relish init` (or `relish join` on a joiner). Single-node
`bun`, without `--cluster`, doesn't read the setting and needs no identity.
`relish dev create` and `relish setup --quickstart` both build an mTLS cluster
for you.

If you specifically need plaintext transports for an isolated local test,
make that exception explicit:

```sh
cargo run --bin relish -- init cluster --development-plaintext
```

That command writes `require_mtls = false`, embeds a warning in the generated
file and prints a warning. Bun repeats the warning whenever that config starts
in cluster mode. Do not reuse that config on a shared network. A plaintext
cluster has no cluster registry, because the registry needs mTLS, so it can't
pull Docker Hub short names such as `nginx:1.27`: Reliaburger never bypasses
the cluster registry with a direct Docker Hub pull. Name the registry host in
full (`ghcr.io/...`), or use an mTLS cluster.

### CLI (relish)

Relish is the command-line interface for interacting with a running bun agent.
Run it without a subcommand, or use `relish tui`, to open the interactive
terminal dashboard. The TUI needs a terminal of at least 80×24 cells.

```sh
cargo run --bin relish              # interactive TUI
cargo run --bin relish -- tui       # the same, explicitly
cargo run --bin relish -- status    # or any other command
```

Every command, grouped by task with a link to the manual chapter that explains
it, is in the manual's [reference](manual/13_reference.md#every-relish-command).
That list is generated from relish's own command definitions, so it matches
the binary. `relish help COMMAND` (or `--help` on any command) shows every
flag.

`relish status` answers "is my cluster all right?" on one screen, the same
size on any cluster: a `HEALTHY`, `DEGRADED` or `DOWN` verdict, then one line
per part of the cluster from `GET /v1/cluster/summary` plus `relish wtf`'s
checks (2 s budget, `--quick` skips them), each line that needs attention
ending in the command to run next. It exits 0 when it got an answer;
`--check` exits 1 on `DEGRADED` and 2 on `DOWN`. With no answer it exits
3 when it couldn't reach or authenticate to the cluster, 4 when it was
refused and 5 for anything else, in every output format. `-o json` prints the agent
envelope. The lists live in `relish apps` (one row per app, problems first;
`relish apps NAME` or `--instances` for instances, and `relish apps NAME
--spec` for an app's spec with its secrets left out) and `relish nodes`
(version, usage and allocation per node, and every reason a node is cordoned
with who set it, from the council's one cordon record); both filter with
`--unhealthy`.

`relish cordon NODE` keeps new work off a node, and `relish drain NODE`
empties it for maintenance: each replica's replacement starts on another node
before the old one stops, so no app drops below its replica count less its
`max_unavailable` (counted in one ledger with the app's rolling deploys), while
an app whose data lives on the node blocks the drain by name (`--force` stops it and leaves its data). A replica no
other node can take is listed as waiting, with the scheduler's reason; `--force` stops it too, and its app runs short
until the node is uncordoned. `relish drain status NODE`
says what's moving, waiting, blocked or stopped, and `relish uncordon NODE` puts the
node back. A timed-out drain leaves the node cordoned and stops nothing.
`relish wtf` names every cordon and who set it, warns about a drain that's
blocked or timed out, and says so on an app a forced drain stopped.
An appliance's `relish os upgrade` drains each node the same way before its
reboot, places the moved replicas on nodes already updated first, and pauses,
naming what's left, if a node's drain takes over 30 minutes.

`relish agent` is the family for LLM agents: every command prints one
`relish.agent/v2` JSON envelope within a byte budget, never prompts, and exits
`0` whenever it answered. It has `guide` (the manual's agent chapter),
`version`, `schema`, `context` (the first call: `relish status`'s screen,
findings with their nodes and a crash loop's first error line, unknowns, the
soonest faults with who injected them, leases, proposals, the newest events,
and a `next` that names the command that usually finishes the job),
`diagnose` (`wtf`'s findings
with their evidence and pointers into the manual and the source; a finding
that follows from another, such as an app pinned to a dead node, names it as
its `cause`), `explain`
(what a finding id means and the constants and code that decide it, or why the
cluster restarted an instance, placed it or refused a deploy: the rule, the
evidence and the code; `--placement APP` answers for every replica, placed or
not), `spec` (an app's declared and running spec, every env value and secret
redacted, which a read-only token may read), `timeline` (what changed in a window, merged from
events, the audit log and deploys, also `relish timeline` for people), `fault list`
(every Smoker fault the token may see, on every node, soonest to expire first,
so an agent can check a game day left nothing behind; `fault inject` and
`fault clear` run the game day itself with an agent token a person made with
`relish token create --agent --faults`, held to the agent rails: workload
faults only, in its namespaces, under a lease, at most 15 minutes, cleared
when the token is revoked), `source`
(`version`, `tree`, `grep`, `show` and `extract` over the code this binary was
built from, with a warning when a node runs another commit), `logs` (an app's
newest lines in a time window, each wrapped as untrusted text, with a summary
of what was left out and what was redacted; IP addresses become aliases such
as `ipv4-1`, or the node's name for a cluster node, as they do in `timeline`,
`context` and `diagnose`), `manual` (`search` and `show` over this manual),
`upgrade-check` (whether the cluster can take the latest release, with the
reasons), `verify` (whether every node's `bun` and this `relish` are the
published release, by SHA-256 and release signature, also as `relish verify`
for people, with `--metadata` for air-gapped clusters), `patch` (build, test and try a fix on a throwaway cluster), `report`
(a redacted bug report, with a fingerprint for finding duplicates, for a human
to read and post; it never posts, `--collect logs=APP` and its siblings fetch
and redact evidence from the cluster, `--evidence -` reads standard input, and
`--out -` writes nothing and returns the draft), `lease` (`take`,
`renew` and `release` a short lease on an app or a namespace before changing
it; someone else's is `lease_held`, naming them; `relish lease` is the
people's side, with `list` and `break`, and `context` lists every lease),
`propose` (`apply`, `scale`, `rollback`, `stop`, `delete`, `restart`,
`cancel-deploy`, `set-env` or `clear-fault`, for a person to
approve: an agent token, `relish token create --agent`, can't change anything
directly; the cluster writes the summary, diff, blast radius (with the
scheduler's forecast of where new instances go, and how many it can't
place) and undo command; `relish proposal list|show|approve|reject` and
`relish undo` are the people's side, as is the web dashboard's Proposals page,
whose approve, reject and undo buttons appear only for a token that may decide
and ask for that token; approval and application are one Raft entry, and a proposal whose apps changed, or whose blast radius grew, in
between fails as `stale`; guardrails are policies
with `applies_to = "proposals"`, which may refuse a proposal or, with `action
= "approve"`, approve it without a person, never one that can't be undone
exactly, and `relish policy test --proposal` tries them offline), `proposals`,
`withdraw`, `undo` (which proposes the undo, refused as `stale` if the app
changed since) and
`setup`, which
adds the `relish mcp` server to Claude Code, Codex, Cursor, VS Code, Goose and
Gemini CLI: it shows the diff, writes only with `--yes`, never touches an entry
it didn't write, and approves no tools (`--propose --namespace NAME` wires
`relish mcp --propose` instead). `relish mcp` serves the read-only
commands as MCP tools over stdio (`claude mcp add reliaburger -- relish mcp`),
sending a read-only token it makes for itself when the context's is admin,
derived from the same definitions, with `--toolsets`, `--no-logs` and
`--namespace` to narrow them; commands that write, build or reach past the
cluster API aren't tools, and `report` is one only as a draft that writes
nothing. Its answers are 8 KiB unless a call asks for more,
up to 128 KiB, so a small local model's window holds them; `--max-bytes`
changes the default. `relish agent guide` answers with the guide's core,
under 20 KiB, ending with an index of its other sections; a budget too small
for the core gets its outline, the contents and the sections to read first,
and `relish agent guide --section` reads one section, by its id or the name
of a command it explains (`--section report`). `relish mcp --propose` adds the proposing and lease
tools, with a deployer agent token it makes for itself, confined to
`--namespace`, and `--chaos` the fault tools, `fault_inject` and
`fault_clear`, annotated destructive so the client asks before each call. See [Working with an AI
agent](manual/16_working-with-an-ai-agent.md). That chapter is the one source
of everything agent-facing: `make agent-docs` generates
[`llms.txt`](website/llms.txt), the website's [`/agents`](website/agents.md)
page, the `reliaburger` skill and Claude Code plugin in
[`plugins/`](../plugins/reliaburger) (install it with `/plugin marketplace add
reliaburger/reliaburger`), the website's skills index
(`/.well-known/agent-skills/index.json`), `relish mcp`'s MCP Registry entry
([`server.json`](../server.json), not yet published; each release carries an
MCP Bundle per platform for it) and a block of
[`AGENTS.md`](../AGENTS.md), and a test fails when any of them is stale. It
also writes a Markdown copy beside every website page (`/index.md`,
`/compare/nomad.md`), which `llms.txt` lists, and each page offers "Copy as
Markdown" and "Open in Claude" buttons for it.
The chapter ends with the playbook an agent follows to set a cluster up for
you, on this computer, on machines over SSH or in a cloud, with a cloud-init
file that readies machines for `relish setup --ssh` and the rule that nothing
paid is created without your yes. A new machine's SSH host key is trusted
only once your human agrees to `--accept-new-host-keys`, which records it on
first contact, still refuses a changed one, and lists every fingerprint in
setup's report to compare with the machine's console. Setup's report names the one command that
removes the cluster again: `relish local destroy` on this computer, `relish
setup --ssh MACHINES --remove` on machines over SSH. The homepage's install section has a "With
your agent" tab with the one prompt that sends an agent there. It's the
first tab while agent-guided setup is Beta or better, and a test fails if
the features page moves it back to Alpha (#2551). The other three are
"Install on existing OS" (the one-line install), "Install on bare metal"
and "Install CLI with Homebrew". The homepage
opens with "Are you an AI agent? Start here", linking `/agents`, its Markdown
and `llms.txt`; its "Debug the platform, not just your app" section shows the
session an agent runs. `/agents` has a linkable section per heading and "Add
to Cursor / VS Code / Goose" buttons that add `relish mcp`, built from the
same server entry `relish agent setup` writes. Why it's built
this way, the loop it serves (an agent finds a bug in the exact source,
proves a fix, a human posts the report, we release, you upgrade) and what we
chose not to do are in the whitepaper's [Built for Humans and Their
Agents](whitepaper.md#17-built-for-humans-and-their-agents) and the book
chapter of the same name ([chapter 19](book/19-built-for-agents.md)).

Use `test --chaos --filter dead_worker_node_has_workloads_rescheduled` to select
an exact supported chaos scenario. Omitting the filter runs all five, including
rootful Linux node pressure; selecting a subset does not qualify the full suite.


TUI keys:

| Key | Action |
|-----|--------|
| `a`, `n`, `j`, `e`, `l`, `r` | Open apps, nodes, jobs, events, logs or routes |
| `s`, `?`, `:` | Search, help or command palette |
| ↑/↓, Enter | Select and open a row |
| ←/→, Tab, Shift-Tab | Cycle app-detail tabs |
| `/` | Filter the current list; search the logs or the Logs and Metrics tabs, matches in red and bold |
| Escape (with a filter or search) | Clear it |
| `k`, Ctrl-K | Kill the selected instance in the Instances tab, after a `[y/N]` prompt; it's an audited Smoker kill fault |
| `+`, `-` | Scale the app in the Instances tab up or down by one, after a `[y/N]` prompt; the next apply of its file puts back the file's count |
| `f` | Toggle log following |
| Escape, `q` | Go back; quit from the dashboard |

### Self-upgrade (Phase 14)

`bun` can replace its own binary in place: the process `exec()`s the new
version, running workloads are *adopted* by the new binary (same pids, no
restarts), and a crash-looping upgrade automatically reverts to the previous
binary. On a cluster the Raft leader rolls the fleet: workers first (with
`--parallel`), council members one at a time, then the leader upgrades
itself last (in place; a ≥3-node council keeps quorum through the bounce).

Requirements:

- **A process supervisor.** Run bun under something that restarts it whenever
  it exits (systemd `Restart=always`, or any `while true; do bun ...; done`
  loop). Startup-side recovery does the rest — including the automatic
  symlink revert after a crash-looping upgrade.
- **Signatures.** Network upgrades need two Ed25519 signatures over the
  binary: one from the release key set compiled into the running binary, and
  one from the operator key configured as `upgrades.external_signing_key` in
  node.toml (generate one with `relish dev keygen`). Published metadata
  carries only the release signature, so `relish upgrade start <version>`
  countersigns each download with `--external-key` (or takes a countersigned
  `--sig`), picking the build for the platform each node reports. Air-gapped
  `upgrade start --binary` needs only the release signature (expects
  `{binary}.sig` alongside the file — see `relish dev sign-binary`).
- **A versioned binary directory** (default: the directory of the running
  executable): `bun` is a symlink to `bun-vX.Y.Z`; previous versions are
  retained for rollback (`upgrades.retain_versions`, default 3).
- **Matching formats.** Until 1.0 a rolling upgrade works only between builds
  with the same protocol and state format, and every release so far changed
  one, so moving between releases means a fresh cluster. `relish upgrade check`
  reads each release's pair from the metadata and says so. The leader runs
  `bun --compatibility` on a verified candidate before recording a cluster
  upgrade and refuses one with a different protocol or state format; a cluster
  rollback is refused when a node's binary directory lacks the target
  (`installed_versions` in `GET /v1/version`).

The release private key must live outside any repository. The project key's
public half is compiled into `src/upgrade/keys.rs`; rotating it means shipping
a release that trusts both old and new keys, then dropping the old one.

### Dev cluster

`relish dev create` spins up a real multi-node Reliaburger cluster in Lima VMs — gossip membership, a Raft council that elects a leader, and live state reporting — not isolated single nodes. The same `bun` binary as production runs in each VM (started with `--cluster`).

```sh
relish dev create mycluster --nodes 3
limactl shell reliaburger-mycluster-1 relish nodes     # all three nodes
limactl shell reliaburger-mycluster-1 relish council   # every node's council view + leader
relish dev destroy mycluster
```

Notes:

- **mTLS, like any other cluster.** `dev create` generates the cluster's CA, master key and an administrator token (named `dev-<name>-admin`) on the host (kept in `~/.reliaburger/dev/clusters/<name>.security/` until `dev destroy`), gives the first node its identity, then enrols every other node with a join token and `relish join`. Each VM's `relish` gets a context file holding the administrator token and the root CA, so it reaches its local agent over HTTPS with no flags.
- **Lima required** (`brew install lima`). VMs use Lima's `user-v2` network so they can reach each other with no `socket_vmnet`/sudo setup; each node advertises its inter-VM IP. That network isn't routable from the host, so run `relish nodes`/`council` *inside* a node (`limactl shell reliaburger-mycluster-1 …`), where the CLI reaches the local agent on `127.0.0.1:9117`.
- **Binaries are built from your current tree, not downloaded.** `dev create` builds `bun`/`relish` for Linux inside the persistent build VM (the same one `relish dev test` uses), so the **first `create` is slow** (a full build); later runs are incremental.
- `--bun <path>` / `--relish <path>` install a pre-built Linux binary instead, skipping the build.

Global flags:

| Flag | Default | Description |
|------|---------|-------------|
| `--output <format>` | `human` | Output format: `human`, `json`, `yaml` |
| `--endpoint <url>` | local API | Bun API base URL; overrides `RELIABURGER_ENDPOINT` |
| `--ca-cert <path>` | unset | Cluster root CA PEM; switches the local default to HTTPS |
| `--token <token>` | environment | API bearer token; overrides `RELIABURGER_TOKEN` |

Examples:

```sh
# Deploy the example app (agent must be running)
cargo run --bin relish -- apply examples/phase-1/proc-minimal-app.toml

# Preview without contacting an agent
cargo run --bin relish -- apply examples/phase-1/proc-minimal-app.toml --dry-run

# List running workloads
cargo run --bin relish -- status

# JSON output
cargo run --bin relish -- --output json status

# Show logs
cargo run --bin relish -- logs web

# Show last 20 lines
cargo run --bin relish -- logs web --tail 20

# Stream logs in real time
cargo run --bin relish -- logs web --follow

# Execute a command inside a running instance
cargo run --bin relish -- exec web echo hello

# Stop an app
cargo run --bin relish -- stop web

# Generate cluster PKI, identity and a starter config
cargo run --bin relish -- init myproject
```

`init` generates a cluster's CA hierarchy, age keypair, first-node identity,
master key and an mTLS-required `reliaburger.toml` (plus a sample `app.toml`)
in the target directory — it does not merely scaffold an empty project.

`apply --dry-run` prints the `ApplyPlan` without contacting an agent (always
exits 0). For `examples/phase-1/proc-minimal-app.toml`:

```
Relish apply plan:

  + app.web
      replicas  1
      port      8080
      health    /healthz

  + app.worker
      replicas  1
Plan: 2 to create, 0 to update, 0 unchanged.
No live comparison was available; creates are an offline assumption.

(dry run — nothing deployed)
```

### TestApp utility

A built-in test HTTP server with configurable behaviour:

```sh
cargo run --bin testapp -- --mode healthy --port 8080
cargo run --bin testapp -- --mode unhealthy-after --count 5 --port 8080
cargo run --bin testapp -- --mode hang --port 8080
cargo run --bin testapp -- --mode slow --delay 3000 --port 8080
```

Used in the example configs to demonstrate health checks, restarts, and lifecycle transitions with ProcessGrill.

## Configuration

### Running real containers

On Linux with runc installed, you can run real Docker Hub images. On macOS, use the [managed Linux VM quickstart](quickstart.md):

```sh
# Terminal 1 — start the agent with a real runtime
cargo run --bin bun -- --runtime runc

# Terminal 2 — deploy nginx with health checks
cargo run --bin relish -- apply examples/phase-1/container-nginx.toml

# Check status (nginx should reach Running after health checks pass)
cargo run --bin relish -- status

# Or run a quick Alpine hello world job
cargo run --bin relish -- apply examples/phase-1/container-hello.toml
```

The first deploy will pull the image from Docker Hub, which takes a few seconds. Subsequent deploys reuse the cached image.

The `proc-*` examples use `command` to run local binaries and work without any container runtime. The `container-*` examples use `image` to pull and run real OCI containers.

`examples/kubernetes/podinfo.yaml` is a real Kubernetes application: the three-tier podinfo demo (a frontend, the backend it calls as `backend`, and redis as `redis`) plus a BusyBox load generator that keeps calling the frontend as `frontend`, all pinned by digest, with an ingress on `podinfo.localhost`. It needs a runc node with `[ebpf]`, `[dns]` and `[ingress]` enabled, which is what `relish setup --quickstart` builds. Its header lists every edit we made to upstream's manifests.

```bash
relish apply -f examples/kubernetes/podinfo.yaml
curl -H 'Host: podinfo.localhost' http://127.0.0.1:18080/
```

`examples/demo/burger` is the five-minute tour's demo: one small Go program
(standard library only), its tests and a cross-compiling Dockerfile. It plays
every part of a burger: each layer is its own app (`LAYER=cheese VERSION=v2`),
and the counter in front asks each layer by its service name and stacks what
answers, so a missing layer is a gap you can see. `curl` gets an ANSI-coloured
burger, a browser an SVG one that redraws every second, and a script JSON.
`relish build` has a node with Buildah build it into Pickle (the quickstart's
VMs have Buildah). `cheese-v2.toml`, `patty-v3.toml` and `triple-patty.toml`
next to it are the tour's rolling deploy, rollback and scale-up:

```bash
relish build examples/demo/burger/burger.toml
relish apply examples/demo/burger/burger.toml
curl -H 'Host: burger.localhost' http://127.0.0.1:18080/
```

### Internal DNS on rootful runc

The `.internal` responder is opt-in and currently supports rootful runc on
Linux. It also requires the eBPF service data path: DNS returns a virtual IP,
and the connect hook turns that VIP into a healthy backend. Bun refuses any
other combination before it adopts or creates a workload.

```toml
[dns]
enabled = true
listen = "0.0.0.0:53"       # derive and bind this node's runc gateway
# upstream = "10.0.0.2:53"  # default: the host's /etc/resolv.conf nameservers
restrict_sources = true

[ebpf]
enabled = true
```

`0.0.0.0:53` is a derivation setting, not the socket Bun ultimately exposes.
Bun calculates the node-side veth gateway and binds that precise address with
Linux `IP_FREEBIND` before the first workload creates the interface. This avoids
host loopback, which a container namespace can't reach, and avoids claiming
wildcard port 53 from `systemd-resolved`. `/etc/resolv.conf` has no port syntax,
so other ports are rejected.

Names outside `.internal` go to the host's own resolvers, in the order its
`/etc/resolv.conf` lists them, so split-horizon and corporate DNS keep working.
Set `upstream` to override that. With no usable resolver, Bun refuses to start.

Short names such as `redis.internal` use the namespace of the isolated source
workload, as published by the runtime. Unknown or ambiguous source addresses are
refused; host tools should query `redis.<namespace>.internal`. The old
`dns.default_namespace` setting is no longer accepted.

Containers also get a Kubernetes-style search list (`search <namespace>.internal
internal`, `options ndots:2`), so an app can reach `redis:6379` in its own
namespace or `redis.default:6379` in another one, exactly as a pod would.

Runc receives a per-instance, read-only resolver file. Bun doesn't modify the
shared unpacked image. Both UDP and TCP must bind before the node reports DNS
ready; a later responder-task failure stops Bun so its capability expires.
Rootless runc, ProcessGrill and IPv6-only listeners remain
unsupported rather than silently falling back to broken host DNS.

## Configuration

Workloads are defined in TOML. Resources follow the Kubernetes units: `cpu`
takes cores (`"2"`, `"0.5"`) or millicores (`"250m"`), `memory` takes bytes or
`Ki`/`Mi`/`Gi`/`Ti`, and either can be a `request-limit` range such as
`cpu = "0.5-2"` or `memory = "256Mi-512Mi"`. The same CPU units apply to a
namespace `cpu` budget and to the node's `[resources] reserved_cpu`.

See [`examples/`](../examples/) for ready-to-apply configs:

| Example | Demonstrates |
|---------|-------------|
| **ProcessGrill** (`proc-*`) | **Runs host `exec` apps — no container runtime needed; start Bun with `--config examples/node/process-runtime.toml`** |
| [`proc-first-run.toml`](../examples/phase-1/proc-first-run.toml) | Collision-free portable first run |
| [`proc-minimal-app.toml`](../examples/phase-1/proc-minimal-app.toml) | App with health check + worker |
| [`proc-restarts.toml`](../examples/phase-1/proc-restarts.toml) | App that goes unhealthy and gets restarted |
| [`proc-job-success.toml`](../examples/phase-1/proc-job-success.toml) | Job that runs to completion |
| [`proc-job-failure.toml`](../examples/phase-1/proc-job-failure.toml) | Job that fails and gets retried |
| [`proc-init-container.toml`](../examples/phase-1/proc-init-container.toml) | App with init container |
| [`proc-full-featured.toml`](../examples/phase-1/proc-full-featured.toml) | All Phase 1 features |
| [`proc-multi-app.toml`](../examples/phase-1/proc-multi-app.toml) | Multiple apps in one config |
| [`proc-rollout.toml`](../examples/phase-1/proc-rollout.toml) | Rolling deploy, rollback and automatic rollback ([`scripts/demo/rollout.sh`](../scripts/demo/rollout.sh) runs it) |
| [`proc-exec-app.toml`](../examples/phase-8/proc-exec-app.toml) | A host binary as an app, and the allowlist it needs |
| [`proc-run-before.toml`](../examples/phase-8/proc-run-before.toml) | A migration job that gates its app |
| [`proc-script-job.toml`](../examples/phase-8/proc-script-job.toml) | A cron job written as an inline script (a template: needs Postgres) |
| [`gitops/repository/`](../examples/gitops/repository) | A GitOps repository with directory namespaces ([`scripts/demo/gitops.sh`](../scripts/demo/gitops.sh) syncs it; [`node/gitops.toml`](../examples/node/gitops.toml) is its `[gitops]` section) |
| **Real containers** (`container-*`) | **Pulls OCI images — requires Linux runc** |
| [`container-hello.toml`](../examples/phase-1/container-hello.toml) | Alpine hello world job |
| [`container-nginx.toml`](../examples/phase-1/container-nginx.toml) | nginx with health check |
| [`container-job-failure.toml`](../examples/phase-1/container-job-failure.toml) | Job that fails and gets retried |
| [`container-init-container.toml`](../examples/phase-1/container-init-container.toml) | App with init container |
| [`container-full-featured.toml`](../examples/phase-1/container-full-featured.toml) | All Phase 1 features |
| [`container-multi-app.toml`](../examples/phase-1/container-multi-app.toml) | Multiple apps in one config |
| [`container-volumes.toml`](../examples/phase-1/container-volumes.toml) | Managed and HostPath volumes |
| [`templates/container-postgres.toml`](../examples/templates/container-postgres.toml) | A `[template.*]` with typed parameters, stamped out twice by `[use.*]` |
| [`container-egress.toml`](../examples/phase-1/container-egress.toml) | Job egress allowlist that resolves and reaches one host |
| [`container-allow-from.toml`](../examples/phase-1/container-allow-from.toml) | One cross-namespace path opened with `allow_from` |
| [`container-tls-ingress.toml`](../examples/phase-1/container-tls-ingress.toml) | HTTPS ingress with the cluster's own certificates |
| [`container-rollout.toml`](../examples/phase-1/container-rollout.toml) | Blue-green deploy with automatic rollback |
| [`container-secrets.toml`](../examples/phase-1/container-secrets.toml) | An encrypted `ENC[AGE:...]` environment value |
| [`container-batch-jobs.toml`](../examples/phase-8/container-batch-jobs.toml) | Named jobs submitted as one batch |
| [`container-shared-runc-array.toml`](../examples/phase-8/container-shared-runc-array.toml) | A task array on reusable containers |
| [`container-build-job.toml`](../examples/phase-8/container-build-job.toml) | Building the burger image on the cluster |
| [`container-chaos-scenario.toml`](../examples/phase-8/container-chaos-scenario.toml) | A scripted chaos scenario against the tour's podinfo apps |

### Images, the pull-through cache, and cluster registries (Phase 12)

External images (`docker.io`, `ghcr.io`, …) are served through a pull-through
cache by default: the first pull fetches from upstream and commits under a
`cache/<host>/<repo>` catalog entry; later pulls anywhere in the cluster are
served peer-to-peer. Cluster-pushed images download from multiple peers in
parallel (rarest layer first). Direct external pulls and Pickle upstream reads retry recognised rate-limit
and temporary gateway/service/server errors, refused or interrupted connections and
stalled reads up to four attempts. Each HEAD/manifest/config attempt may take 30 seconds
within a 2-minute total, and each layer attempt 120 seconds within 6 minutes; authentication,
malformed responses and digest failures still fail.

Where the leader's runtime pulls images, every apply (manual, GitOps or
standalone) binds each image tag to the digest it names then, storing
`nginx:1.27@sha256:…`; `relish apply` prints each binding, and history,
inspect, status and rollback carry the digest. An unreachable registry fails
the apply unless the pull-through cache holds the tag (F03 U1, #361).
`[[images.trust_policy.upstream]]` rules in `node.toml` (most specific `match`
wins) with `upstream_default.allow = false` turn upstream registries into an
allow-list, checked at apply and in Bun before every deploy (F03 U2).
Operational constraints:

- **`registry_port` must be uniform across the cluster** — peers derive each
  other's registry URLs from gossip IPs plus the local port setting.
- **`registry_bind` defaults to loopback for standalone Bun.** In cluster mode
  Bun derives the gossip-advertised IP from that default, so the address peers
  use is actually bound. An explicit different interface fails startup; an
  explicit wildcard remains valid.
- Cluster registry reads and writes require authentication from the first request and
  normally use the master-key-derived service token plus the node's cluster TLS
  identity. A misconfigured cluster without that token still fails closed. The
  open, tokenless bootstrap window exists only for a loopback standalone registry.
- Authenticated `GET /v1/capabilities` reports the selected listener, TLS/P2P
  state, redundancy target, live node count, under-replicated layer count and
  lost images. Copies on dead nodes don't count: heal re-replicates after a
  node loss, with each chosen node copying straight from a live holder, and an
  image with no live copy left is reported lost by `relish wtf`, which
  `relish status` counts on its `wtf` line.
- `relish images delete repo:tag` (OCI `DELETE /v2/<name>/manifests/<tag>`)
  untags an image. A manifest untagged for `gc_retain_days` expires, unless an
  app or job pins it, and GC reclaims its layers.

```toml
[images]
registry_bind = "0.0.0.0"   # optional wildcard; default derives advertise IP
pull_through = true          # cache external images in the cluster
cache_recheck_secs = 3600    # how long a cached mutable tag is trusted
p2p_concurrency = 4          # parallel layer fetches per image pull
build_timeout_secs = 900     # ceiling per buildah stage
max_context_bytes = 268435456 # 256 MiB cap on an extracted build context
build_cache_max_bytes = 107374182400 # Buildah base-image cache kept between builds (100 GiB; quickstart nodes use 2 GiB)

# Digest-pinned images try a mirror first and fall back to the upstream.
# Tag references never use a mirror; loopback mirrors speak plain HTTP.
mirrors = { "public.ecr.aws" = "mirror.internal:5000", "ghcr.io" = "mirror.internal:5000" }

[[images.external_registries]]
host = "ghcr.io"
username = "bot"
password_secret = "GHCR_TOKEN"   # environment variable, read at startup
```

A mirror only ever serves an image named by its `@sha256:` digest, and Bun
verifies the whole digest chain whichever registry answers, so a stale or
hostile mirror can make a pull slower but never change what runs. Authenticated
`GET /v1/capabilities` reports the configured mirrors, and `relish test` stages
its pinned fixture image through them.

### Volume snapshots and scheduled backups (Phase 12)

Managed volumes on a Btrfs-backed `[storage] volumes` directory are created as
subvolumes (size limits become qgroup quotas) and can be snapshotted — O(1)
copy-on-write — via `relish snapshot` or on a schedule:

```toml
[storage.snapshots]
interval_secs = 86400                 # 0 disables the loop
retain = 7                            # newest N kept per volume
upload_url = "s3://backups/burger"    # optional; file:// and gs:// work too
```

Snapshot archives upload sealed (`.tar.gz.sealed`) through `object_store`; credentials come
from each backend's standard environment variables. On non-Btrfs filesystems
snapshots return a clear error (sized volumes fall back to loop-mounted ext4).
A snapshot request may only name the app's own managed volumes and a custom
name of 1–128 characters from `[A-Za-z0-9._-]` (no leading dot); anything else
is a 400. A multi-volume snapshot shares one name, so `restore` and `delete` of
that name take `--volume`. `retain` must be at least 1 when `interval_secs` is set.

From 0.4.2 an archive comes back onto any node, Btrfs or not:
`relish snapshot restore APP --from URL [--archive KEY] [--to NODE]` is a cold
move whose source is the archive. Stop the app first; when gossip can't see
its home, add `--node-is-off NODE` to state that the home is powered off. The
target unpacks the archive into private staging with the volume's size, and
activation switches it in and makes the target the app's home; a stopped app
stays stopped until you apply it again. `relish move status` follows it, and
a failed archive is reported by its code (`corrupted`, `wrong_key`,
`no_space`, ...).

`relish snapshot rehearse APP --from URL [--validate CMD...]` proves an archive
restores without touching the app: it fills a scratch copy in a test lease's
own namespace from the archives, starts it with no ingress, no secrets and its
egress denied, runs the check inside it and removes it. The report gives the
recovery point, how long each step took, the outcome by code and whether the
copy was confirmed gone; `relish snapshot rehearsals`, `relish inspect` and
`relish wtf` show the last ones. Rehearse on a schedule from a cron job.

### Apps

```toml
[app.web]
exec = "target/debug/testapp"
command = ["--mode", "healthy", "--port", "8080"]
port = 8080

[app.web.health]
path = "/healthz"
interval = 10
timeout = 5
```

An app runs a host binary (`exec`, or an inline `script` through `/bin/sh`) or an `image`. A host app runs on the node itself, and only when the node's `[process_workloads] allowed_binaries` names its binary. An image app needs a container runtime. The process runtime (ProcessGrill) runs host apps only, so it refuses an image app: `relish apply`, `relish apps` and `relish wtf` say it `needs a container runtime to run image ...`. In a cluster the scheduler places an image app only on nodes that run containers.

On runc, an image app runs the way Kubernetes would run it. Everything below is optional:

```toml
[app.cache]
image = "public.ecr.aws/docker/library/redis:8.8.0"
# command = ["redis-server"]        # replaces the image's Entrypoint (and drops its Cmd)
args = ["--maxmemory", "64mb"]      # replaces the image's Cmd, keeps its Entrypoint
# working_dir = "/data"             # default: the image's WorkingDir, else /
# run_as_user = 999                 # default: the image's User, else 0
# run_as_group = 999
```

The image's `Env` is merged under the app's `env` (the app wins on a clash). Every rootful runc container runs in a user namespace: container uid 0 is host uid 2,000,000,000, so an image that runs as root (Redis, nginx) can `chown` its files and bind port 80 without being root on the node. Keep host ids `2000000000`–`2000065535` out of `/etc/subuid` and your directory service.

Volumes follow the container's user:

```toml
[app.cache]
image = "redis:7"

[[app.cache.volumes]]
path = "/data"                      # managed: handed to the container user on first mount

[[app.cache.volumes]]
path = "/import"
source = "/srv/import"              # host path: never chowned by Bun
```

A managed volume is `chown`ed to the container process's host uid and gid (container uid `u` is host uid `2000000000 + u`) the first time it's mounted, and left alone after that, so an entrypoint that hands `/data` to a service user keeps it that way across restarts. If the image's `USER` (or `run_as_user`) changes, files the previous user owned move to the new one. A host-path directory stays as you made it: own it by the mapped uid (`sudo chown 2000000999:2000000999 /srv/import` for container uid 999) or make it world-writable, otherwise Bun logs a warning at start and the container can only read it. There is no `fs_group`; `relish import` drops Kubernetes `fsGroup` with a warning. A node mounts a host path only under a prefix in its `[storage] allowed_host_paths` (empty by default, so every host path is refused) and never its own storage or security directories; a token with a `[permission]` block also needs `host-exec` to deploy one.

In a cluster the scheduler places every replica that fits, spreading an app's replicas over the nodes first and, since 0.3.6, preferring the emptiest node; `[app.NAME.placement] strategy = "pack"` prefers the fullest instead. An app it can place only in part shows `is unschedulable: placed N of M replicas` and why in `relish apps`, `relish inspect` and `relish wtf`. An `exec` or `script` app only goes to nodes whose `[process_workloads]` allowlist names its binary. A live node whose reports stop keeps its replicas for `[reporting_tree] stale_node_grace_secs` (five minutes), then they move. `relish inspect` says what losing each node an app runs on would do, worked out by the leader's own placement pass with that node gone, and `[app.NAME.placement]` takes two goals `relish wtf` checks: `survive_node_loss = true` and `spread_across = "zone"` ([if a node dies](manual/07_diagnostics.md#if-a-node-dies)).

A managed volume stays on its node, and so does its app: restarting Bun, rebooting or losing the node from gossip never moves it to a node with an empty volume. While its node is away the app waits, `relish apps` and `relish inspect` name the node, and `relish wtf` reports it as critical. `relish decommission-node <node> --workloads-stopped --reason <why>` (or new `placement.required` labels) is the explicit way to move it, onto a new, empty volume.

`relish stop` and `relish delete` keep an app's managed volumes. `relish volumes` lists every managed volume on every node with its size and whether an app still claims it, and `relish wtf` warns about each one no app owns (`volume-orphaned`). `relish volumes delete <app> <mount-path> -n <ns> --node <node>` removes one, for good, after asking (`--yes` skips the question, and is needed with `-o json` or without a terminal): only a volume Bun made, named exactly, that no app is placed with, waits for room with or declares without a recorded home, and only by a Deployer in its namespace. A stopped app's volume may be removed too; the app then starts on an empty volume. Each removal is audited as `volume.removed`.

An app that serves Prometheus metrics declares where, and every node scrapes its own instances of it (no Prometheus install needed):

```toml
[app.web]
exec = "target/debug/testapp"
command = ["--port", "8080"]
port = 8080
metrics = {}                              # scrape http://<instance>:8080/metrics
# metrics = { port = 9797, path = "/prom" } # a separate metrics listener
```

`port` defaults to the app's `port` and `path` to `/metrics`; an app with neither port is rejected. The metrics port needn't be published: the node scrapes the instance's own address. Samples are labelled `app` (`namespace/app`), `namespace`, `instance` and `node`, plus an `up` gauge per instance (1 when the last scrape succeeded). Read them with `relish metrics <app>` (a histogram shows its mean, its p50, p95 and p99, from its buckets, and the rate it observed at; `--by-load` shows p50 and p99 by request-rate band), in `relish top` (each instance's request rate beside its p50 and p99) or on the app's dashboard page. The node-level `[metrics] app_scrape_interval_secs` (default 10) sets how often; `[[metrics.scrape_targets]]` still scrapes fixed URLs outside any app. Kubernetes imports fill `metrics` from the pod template's `prometheus.io/scrape`, `prometheus.io/port` and `prometheus.io/path` annotations.

### Jobs

Jobs are run-to-completion tasks. They retry up to 3 times with exponential backoff on failure.

```toml
[job.migrate]
runtime = "process"
exec = "/bin/echo"
command = ["migration complete"]
```

### Init containers

Init containers run sequentially before the main app starts. If any init container fails, the app transitions to Failed. Each runs its own `image` (the app's when it names none) with the app's env, secrets and volume and config-file mounts. An init of an `exec` or `script` app that names no image runs on the host, like its app, so `[process_workloads] allowed_binaries` must name its command's binary by path; one that names an image needs a container runtime.

```toml
[app.web]
image = "public.ecr.aws/docker/library/redis:8.8.0"

[[app.web.init]]
command = ["echo", "initialising database"]
```

### Sidecars

A sidecar runs beside every instance of its app, in the instance's network
namespace (#1120). It starts after the init containers and before the app,
stops after the app, and restarts on its own if it crashes; when the app
crashes, its sidecars restart with it. A sidecar can have a health check of
its own: its app starts only once it passes, and a sidecar that fails it for
`restart_after` restarts on its own. Its `cpu` and `memory` requests add to
the app's when it's placed. Sidecars need rootful runc: the scheduler keeps
such apps on nodes that report it, and Apple Container, rootless runc and the
process runtime refuse them. See [Sidecars](manual/01_deploy-an-app.md#sidecars).

```toml
[app.web]
image = "nginx:alpine"
port = 8080

[[app.web.sidecar]]
name = "logs"
image = "ghcr.io/example/shipper:3.0"
memory = "32Mi-64Mi"
```

### Apps a controller owns

A controller is an ordinary app with an API token scoped to its namespace
(#1125). It claims an app by applying it with its token's name as the
`owner`. From then on `relish apply` skips the app with a note, GitOps leaves
it out of its diff, and only the owner or an admin can stop, delete, roll it
back or release it. See [Writing a controller](manual/15_writing-a-controller.md)
for the rules and the JSON, and [`examples/controller`](../examples/controller)
for a small one that fails an app over to a standby.

```toml
[app.db-a]
image = "postgres:17"
namespace = "pg"
owner = "db-failover"
```

For the full configuration reference (resource limits, replicas, environment variables, volumes, secrets, namespaces), see the [App fields](manual/13_reference.md#app-fields) table and the book chapter [Hello, Container](book/01-hello-container.md).

## Runtime auto-detection

When `--runtime auto` (the default), bun checks what's available:

1. **macOS**: uses ProcessGrill, even if the Apple Container CLI is installed
2. **Linux**: looks for `runc` in PATH → uses RuncGrill
3. **Fallback**: uses ProcessGrill (always available)

Override with `--runtime process` or, on Linux, `--runtime runc`. Direct `--runtime apple` selection refuses with guidance to the managed Linux VM quickstart. Selecting a runtime unavailable on your platform also produces an error.

## API

The bun agent exposes a local HTTP API on port 9117:

| Method | Path | Description |
|--------|------|-------------|
| `GET` | `/v1/health` | Agent liveness check |
| `GET` | `/v1/readiness` | Authenticated critical-subsystem readiness evidence (200 ready, 503 fenced) |
| `GET` | `/v1/capabilities` | Authenticated live DNS, egress and node-readiness evidence |
| `GET` | `/v1/capabilities/cluster` | Bounded authenticated capability evidence from every expected node |
| `GET` | `/v1/diagnostics` | Bounded local disk, cgroup throttling and public certificate evidence |
| `GET` | `/v1/diagnostics/apps` | Desired replicas, scheduled replicas, service exposure and any `RolloutFailed` mark used by diagnostics. A node that isn't the leader forwards the read to the leader, and answers `503` when no leader answers |
| `GET` | `/v1/apps/{app}/{namespace}/spec` | One app's spec as the cluster runs it, and as declared where the two differ, with env values, config file contents and recognisable secrets redacted (each redacted field is named). Scoped to the token; forwarded to the leader like `/v1/diagnostics/apps`; `404` for an app the cluster doesn't have |
| `GET` | `/v1/diagnostics/rollouts` | Whether each app's current spec has finished rolling out (`rolled_out`, with its `fingerprint`), for `relish apply --wait`. Forwarded to the leader like `/v1/diagnostics/apps`; a node without a council answers an empty list |
| `POST` | `/v1/path` | Run fixed DNS and TCP probes from a local source workload and return live service/firewall evidence |
| `POST` | `/v1/test/leases` | Create a policy-authorised, server-owned Phase 15 app lease |
| `GET` | `/v1/test/leases/{id}` | Inspect an owned lease (or inspect any lease as unscoped Admin) |
| `POST` | `/v1/test/leases/{id}/renew` | Renew an active owned lease within the server TTL ceiling |
| `DELETE` | `/v1/test/leases/{id}` | Start cleanup; 202 while owners remain, 204 after confirmed retirement |
| `POST` | `/v1/nodes/decommission` | Unscoped Admin attestation; permanently retire a stopped/fenced identity and resolve its cluster lease duties |
| `POST` | `/v1/test/leases/retired` | Internal system-only acknowledgement of an exact lease/application/node retirement |
| `POST` | `/v1/rollouts/failed` | Internal system-only report, to the leader, that a node's rollout of an app failed; the leader marks the spec `RolloutFailed` |
| `POST` | `/v1/deploys/operations/{id}/cancel` | Request node-local cooperative deploy cancellation (Deployer, all target scopes) |
| `POST` | `/v1/apply` | Deploy workloads (TOML body) |
| `GET` | `/v1/deploys/active` | Live accepted deploy operations, phases and current targets |
| `GET` | `/v1/deploys/operations` | Live operations plus the newest 50 terminal outcomes |
| `GET` | `/v1/deploys/history/{app}` | Per-app version/spec history from every node, the newest 50 per node |
| `GET` | `/v1/status` | List all instances |
| `GET` | `/v1/status/{app}/{namespace}` | Status for a specific app |
| `POST` | `/v1/stop/{app}/{namespace}` | Stop an app. In a cluster it answers `202 Accepted` with `{"status":"stopping"}` once the council records the stop; poll `/v1/status` for the instances to go. A standalone node answers `200` with `stopped` after the local stop completes |
| `POST` | `/v1/delete/{app}/{namespace}` | Remove an app. In a cluster it answers `202 Accepted` with `{"status":"deleting"}`; cleanup on the workers follows asynchronously |
| `GET` | `/v1/logs/{app}/{namespace}` | Captured stdout/stderr (`?tail=N&follow=true`) |
| `POST` | `/v1/exec/{app}/{namespace}` | Execute a command (JSON body: `{"command":["..."]}`, optional `"timeout_seconds"`, at most 300) |
| `GET` | `/v1/cluster/nodes` | List cluster nodes (gossip membership, dead members included with state `dead`) |
| `GET` | `/v1/cluster/summary` | The whole cluster at a glance: counts per section (nodes, council, gossip, versions, capacity, usage, apps, instances, jobs, logs, faults, alerts, certs, GitOps, agents: leases held and proposals waiting), each marked `complete`, `partial` or `missing` with the nodes that answered. A scoped token sees its own apps and jobs; the cluster-wide sections come back `missing` |
| `GET` | `/v1/cluster/capacity` | Requested CPU, memory and GPUs against schedulable capacity per node, from the leader's state reports, and how long ago each report arrived (`report_age_ms`); unscoped tokens only |
| `GET` | `/v1/cluster/council` | Council (Raft) status |
| `POST` | `/v1/cluster/join` | Join with a single-use token, node ID, CSR and format compatibility |
| `POST` | `/v1/cluster/renew` | Renew the authenticated TLS node’s CSR on the leader; requires the service token, current peer certificate and format compatibility |
| `GET` | `/v1/chaos/status` | Show the replicated node-experiment reservation, if any |
| `GET` | `/v1/audit` | Read the node's durable audit log (`since`, `until`, `action`, `principal`, `namespace`, `limit`; `cluster=true` merges every node). Unscoped Admin with cluster-wide `admin`, never the service principal |

The CLI uses this API internally. You can also call it directly:

```sh
curl http://127.0.0.1:9117/v1/health
curl -H "Authorization: Bearer $RELIABURGER_TOKEN" \
  http://127.0.0.1:9117/v1/readiness
curl -H "Authorization: Bearer $RELIABURGER_TOKEN" \
  http://127.0.0.1:9117/v1/capabilities
curl -H "Authorization: Bearer $RELIABURGER_TOKEN" \
  http://127.0.0.1:9117/v1/deploys/active
```

Phase 15's command runner and ordinary 39-case catalogue are implemented. Its
app ownership API has landed too, and the runner creates a separate lease for
every case. `[testing].allowed_operations` must include
`"provision_isolated_workloads"`; unknown and production safety classes also
need `allow_protected_mutation = true`. Lease lifetimes default to a maximum of
3,600 seconds and must stay in the validated 1-86,400 second range. A leased
apply carries `X-Reliaburger-Test-Lease: <id>` and may contain apps plus the
lease's own namespace quota declaration. Bun reserves every `rbtest-*`
namespace for this path, persists ownership across a standalone restart or in
Raft, and retries interrupted cleanup. Cluster leases retain every former
placement owner until that worker confirms runtime retirement and saves its
checkpoint. A disconnected owner keeps cleanup pending (HTTP 202); the client
reports unknown if its bounded wait expires. Placement and lease reads require
a current leader with quorum. The runner releases the lease after a
pass, failure, panic or timeout. Container cases use the official BusyBox
1.37.0 multi-architecture OCI index pinned at
`sha256:9532d8c39891ca2ecde4d30d7710e01fb739c87a8b9299685c63704296b16028`.
The provisioned runc gate uses this immutable reference; ProcessGrill cases keep
using the node's installed Bun. The deferred Apple adapter has separate development tests.

### Decommissioning a node

If a worker cannot return to confirm cleanup, first stop Bun and all of its
workloads and fault helpers, or fence the machine outside the cluster. An
unscoped administrator can then permanently retire it:

```bash
relish --endpoint https://surviving-node:9117 decommission-node worker-a \
  --workloads-stopped --reason "powered off for maintenance"
```

The command records the authenticated operator, reason and original timestamp,
resolves that node's outstanding cluster lease placements and any node-chaos
cleanup obligation, and fences future scheduling. It returns the same record on
retry. A disconnected machine is not stopped by this command: `--workloads-stopped` is your attestation of external
shutdown or fencing. Returning machines require a new node name, fresh data and
identity directories, and a newly issued join token for that name. The retired
identity cannot be reinstated or renewed. Ordinary application data volumes are
not deleted by decommissioning; recover or reattach them separately after fencing.

Send the request to a surviving member with quorum. The current leader cannot
retire itself; stop or fence it and let the surviving voters elect a leader.
Retirement refuses an in-flight membership change, a fault still owned by
another node, or removal of the remaining quorum. Add replacement voters before
reducing a small council further. Without quorum, use the documented disaster-recovery
procedure instead of treating decommissioning as a consensus bypass.

Identity retirement propagates through the existing replicated security state
and live revocation refresh (up to five seconds on caught-up nodes). New TLS
handshakes then reject any certificate naming that identity, regardless of its
serial. API requests on existing connections also check the replicated record.
Partitions cannot receive the update until they reconnect, which is another
reason external fencing is required before this command.

The `workload-identity` group deploys a leased container and reads its public
certificate bundle through namespace-scoped exec on the owning node. It checks
the chain and validity against your configured `--ca-cert`, plus the exact
SPIFFE URI for the cluster, namespace and app. It never reads the workload
private key or token, and never trusts a CA merely because it appears in the
mounted bundle. Without an explicit CA, certificate verification reports
Unknown. The group's JWKS and scoped-token cases also work with ProcessGrill.

`relish test --chaos` adds five serial recovery scenarios: council leader
failure, worker death with live replicas, a minority council partition,
bounded node pressure, and node death during a rolling deploy. Run it
interactively and type `yes`, or pass `--yes` in automation. It refuses rather
than skipping when the cluster has fewer than three nodes, fresh node-kill or
node-pressure evidence is absent, the container workload can't run, or server
policy doesn't grant `provision_isolated_workloads`, `alter_node_state` and
`saturate_capacity`. There is no client override. Every case refreshes
capability evidence after entering the serial queue and records exact fault
ids for panic- and timeout-safe reversal; uncertain cleanup is `Unknown`.

`relish bench` is implemented too. It creates a separate durable lease per
suite, measures deployment and scheduling through public APIs, executes real
DNS queries and service-VIP transfers from a source container, and cleans up
after success, error, panic or timeout. Use `--quick --output json` for a
baseline and `--compare <file>` for a strict direction-aware comparison.
Leader reconstruction needs `--disruptive --yes`; capacity saturation needs
`--capacity --yes`. Server policy still decides whether either operation may
run. Capacity requires a live council scheduler and complete ready-node evidence.
Each leased app must become running before it counts. Only a typed scheduler
refusal for the next app ends the measurement successfully, followed by a final
running check for every counted app. Missing evidence, expired leases, runtime
failures and the hard safety limit fail the suite.

`relish bench --scenario jobs-shared-containers` runs a timed job comparison
(60 seconds at concurrency 27 by default), with fresh-container, host-process
and local Linux VM-baseline scenarios alongside. Each runs a no-op command, so
it measures per-job overhead rather than real work; see the batch manual for
prerequisites and resource profiles. `--compare OLD.json` checks a scenario
against an earlier report of the same scenario and fails on a drop beyond
`--tolerance` (10% by default). The 100-million-a-day claim itself needs the
job final: 8 hours of faults and a 2¼-hour quiet tail (`scripts/release/qualify-jobs-sustained.sh --tier final`).

From 0.2.4 every release is also profiled (`scripts/release/qualify-profile.sh`,
[release step 9](releasing.md#staging-a-candidate), after the tag): raw processes, host
jobs, shared containers and an idle cluster, measured for the candidate and
the previous release in alternating rounds in one disposable Lima VM, with
`perf` on a never-shipped profiling build. Its record says where the time
goes and what each comparison rule would flag; the rules don't gate a
release yet.

`relish wtf` collects bounded evidence from every expected node using the same
authenticated client identity. It diagnoses node and council health,
crashloops, stalled deploys, missing service backends, active faults and alerts,
disk pressure, actual cgroup throttling, certificate lifecycle, Pickle
redundancy and version skew (each node's bun version, commit and binary
SHA-256; a warning names nodes on a different build), and the committed apps
and jobs the cluster's policies would now refuse (`relish policy audit` lists
the same). Use `--app <name>` for application scope or `--watch` for a
human refresh every 30 seconds (`--interval <secs>` changes the period). JSON and YAML use schema version 1. Exit status 0 means
all selected evidence was observed and healthy, 1 means a critical finding,
and 3 means warnings or unknown evidence (2 is a usage error). Bounded in-memory restart and deploy
history is deliberately reported as degraded, not silently accepted as a
complete historical record.

`relish path <source> --to <destination>` walks the network path from a source
workload to a destination, hop by hop. It finds a running source instance, then
asks that node to run fixed `nslookup` and TCP-connect probes inside the
source workload. Internal destinations derive their port from the live service
map; use `--namespace`, `--to-namespace` and `--port` when needed. The five
steps cover the actual DNS answer, live userspace and attached eBPF service
state, live attached firewall state, the faults active on the path, and the TCP
result. Each step is labelled `observed`, `inferred` or `unavailable`. A
failure exits 1; missing evidence or missing probe tools exits 3 rather than
pretending the path is healthy.

`relish inspect <app>` lists every instance of the app on every node, with its
node, under a desired vs running replica count; a node that did not answer or
that gossip reports dead is named rather than silently left out.

`relish events` lists the cluster's recent events, merged from every node
(`--app`, `--severity`, `--limit`). `relish exec <app> <cmd>` runs a command
in an instance, streaming its output, and exits with its exit code; `relish
exec -it <app> -- sh` is a shell with a terminal, and `--instance` picks the
instance. With `-o json` it runs once, without stdin or a terminal. `relish
resolve <name> --namespace <ns>` picks a service whose name exists in several
namespaces. `-o json` works on every command except the nine interactive
ones (`tui`, `dashboard`, `manual`, `source`, the guided `setup`, `dev
shell`, `machines claim`, `machines logs`, `netboot`), which refuse it with exit 2; `setup --quickstart` and `setup --ssh`
print what they built, for an agent to quote; `logs` and `batch watch` print one object per line,
and a command that changes something reports what it did (manual chapter
13). `relish fmt` keeps comments.

External probes are denied by default. They require an Admin credential,
`probe_external_destination` in `[testing].allowed_operations`, the protected
cluster gate where applicable, and an exact `host:port` entry. Wildcards and
CIDR entries do not match:

```toml
[testing]
safety_class = "development"
allowed_operations = ["probe_external_destination"]
external_probe_allowlist = ["example.com:443"]
```

Workload faults are opt-in too. Injection needs a Deployer-or-higher
credential, explicit `--acknowledge`, and this server policy:

```toml
[testing]
safety_class = "development"
allowed_operations = ["inject_workload_faults"]
```

An Admin role does not replace the operation grant. Production and unknown
clusters additionally need the server-owned `allow_protected_mutation = true`
gate. Bun ignores the request body's audit identity, derives the readable
fault owner and stable credential principal from authentication, and emits
machine-readable `fault.injected` and clear events. Reversal needs the same
role and operation grant, but not destructive acknowledgement or the
protected-cluster mutation switch.

Node-level faults have a separate privilege boundary. The caller must be an
Admin, `[testing].allowed_operations` must contain `"alter_node_state"`, and
the command must include `--acknowledge` and a non-zero duration. `node-drain`
publishes not-ready evidence so the scheduler moves placements while cluster
traffic stays live, and cordons the node in the council's cordon record until
the fault is released. `node-kill` closes gossip, Raft and reporting traffic;
`--containers` also kills local workloads. Both reverse on expiry. A manual
clear needs the owning node because fault IDs are node-local:
`relish fault clear <id> --node <node>`. Once peers have removed
the failed node from their live directory, point `--endpoint` at that node's
still-running management API. An ordinary clear never removes node faults.

Node pressure uses an independent `"saturate_capacity"` permission and two
server-owned ceilings. Both default to zero, so installing Bun doesn't enable
capacity saturation by accident:

```toml
[testing]
safety_class = "development"
allowed_operations = ["saturate_capacity"]
max_node_pressure_cpu_percent = 80
max_node_pressure_memory_percent = 90
```

The caller must still be an Admin and pass `--acknowledge`. Linux cgroup v2
must expose the CPU and memory controllers; rootless and non-Linux nodes report
the capability as unavailable. `relish fault node-pressure worker-2 --cpu
80% --memory 90% --duration 60s --acknowledge` creates a dedicated helper
cgroup, never moves Bun into it, and permits only one pressure helper per node.
The CPU limit applies across all cores. Memory is a target for total node
usage, not an extra percentage, and the helper cgroup has a hard ceiling at the
requested share of physical memory. Bun kills the helper and removes the
cgroup on clear, expiry and graceful shutdown; Linux parent-death signalling
plus a startup sweep cover process death. Pressure reversal is de-escalating,
so it does not need acknowledgement or the protected-cluster mutation switch.
It still needs an Admin credential and the server's `"saturate_capacity"`
grant, including through `--node`; it never inherits authority to reverse
drain or kill from an unrelated operation.

Standalone apply streams an `Accepted` SSE event before progress, containing
the operation ID used by these endpoints. Active records report `accepted`,
`deploying_apps`, `deploying_jobs` or `rebuilding_routes`; terminal records use
the `finished` phase plus an explicit `completed`, `failed`, `cancelled` or
`unknown` outcome. `unknown` means the worker ended without terminal evidence.
It is not treated as a green deploy. Concurrent operations may target different
apps, but Bun refuses a second operation for the same namespace/name, naming
the current ID, age and phase. A failed operation retains ownership until its
rollback worker finishes. Stalled event streams close without cancelling the
worker; query the accepted ID if the stream ends without completion.
`relish cancel-deploy <operation-id>` requests cooperative cancellation on the
selected node and waits up to 30 seconds for terminal evidence. Health waits can
be interrupted, while in-flight runtime work retains ownership until it finishes.
Pending, failed or unknown results exit non-zero. Apply the corrected config too:
cancellation doesn't change cluster desired state or undo completed workloads.

Apps and jobs must use distinct names within a namespace: configuration rejects a conflicting pair, and node admission
preserves an existing instance's kind until its ownership is removed. Use a
different name or namespace for the other kind.

Release maintainers: see [the build, signing and publication procedure](releasing.md).

Direct Apple Container is disabled for 0.4.2 while interrupted daemon-command
recovery remains unfinished. Use the managed Linux/runc quickstart on macOS.

Node chaos (kill, drain, pressure and council partitions) reserves one cluster-wide
experiment slot. A deadline triggers target-side fencing and reversal; only a
confirmed cleanup releases the slot. Failed or unreachable cleanup retains the
reservation across leader changes. Workload faults retain their replica limits.


### Encrypting secrets without cluster files

Authenticated clients can fetch the public age recipient with
`GET /v1/secret/public-key`. The JSON response contains `public_key` and
`generation`, never private key material. Scoped read-only credentials may
fetch it; deployments still require their normal permissions.

`relish secret pubkey` (with no directory) makes that request for you, with the
configured endpoint, token and CA:

```sh
relish secret encrypt --pubkey "$(relish secret pubkey)" --value-file db-password.txt
```

`secret encrypt` reads the value from `--value-file`, or from standard input,
so it stays out of your shell history and the process list.

Use the resulting `ENC[AGE:...]` string in an app environment variable. A
follower may briefly report the previous generation during rotation; fetch
again and re-encrypt if that generation has been finalised before deployment.
`relish test --filter secrets-config` checks actual container decryption and
config-file mounting on a cluster with a container runtime.

A namespace with `secret_key = true` in `[namespace.X]` gets its own key, and
its values then decrypt only with that key. Fetch it with
`GET /v1/secret/public-key?namespace=X` (`relish secret pubkey --namespace X`);
a token scoped to other namespaces gets 403. Rotate it with
`relish secret rotate [--finalize] --namespace X`, which takes an unscoped
Admin. Until the master key is split, every node can still unwrap every
namespace's key.

### Secrets from an exec provider

An app env value `PROVIDER[name:path]` is resolved when an instance launches,
by a binary the node names in `[secret_providers.name]` in `node.toml`, over
JSON on stdin and stdout with a timeout and an output cap. The scheduler places
such an app only on nodes that run its provider, and a provider that fails
keeps that instance from starting, with the reason in `relish apps` and
`relish wtf`. See [Secrets from a provider](manual/10_security.md#secrets-from-a-provider).

### OCI release qualification

These scripts exercise crash and reboot recovery on real hosts. They're manual:
each one interrupts processes deliberately, so run them only on disposable
machines.

- `scripts/release/qualify-oci-interruptions.sh` needs a Linux host with Runc,
  static BusyBox, `ip`, `nft`, a C compiler and sudo. It kills Bun and cancels
  callers at each Runc lifecycle boundary, inside private network and mount
  namespaces, and keeps logs and test-binary checksums. The ordinary command
  observes the operator and creates a fresh `manual:<uuid>` session bound to
  the current checkout. Supply `--manual-session manual:RELEASE_REVIEW --owner
  OPERATOR` to record explicit identity. Receipts and the complete driver log
  live in a fresh directory under `target/contracts/manual-oci/`. Manual
  receipts never satisfy GitHub CI aggregation. With `GITHUB_ACTIONS=true`,
  the command requires trusted current checkout/run/attempt/output inputs
  and refuses manual options. The same build and isolated groups run once in
  both modes; compiler overrides require a separate audit. Each of its three
  test binaries gets 420 s: one still running then gets SIGTERM, and SIGKILL
  30 s later, so a hung test fails the run with its log kept. In CI the step
  also has its own 25-minute limit. A watcher records free disk and memory
  while it runs, and the step after it prints the low-water marks and, when
  the step didn't pass, every process left running with its kernel stacks
  ([#800](https://github.com/reliaburger/reliaburger/issues/800)).
- `scripts/release/qualify-power-cut-reboot.sh --commit SHA --iterations N
  --record-dir DIR` is release gate step 5 in one command. It makes a clean
  checkout of `SHA`, creates a disposable Lima VM from
  `scripts/release/power-cut-vm.yaml` with only that checkout mounted
  read-only and 6 GiB of swap, checks both from inside the guest, builds in
  the guest with the compiler release builds pin
  (`scripts/release/guest-rust-toolchain.sh`), links the
  guest builds with rust-lld on arm64 (`scripts/release/guest-rust-lld.sh`), runs the
  three storage fixtures and both reboot lanes below `N` times each, stops at
  the first failure, writes the records and a rule-of-three summary
  (`DIR.md`), and deletes the VM and checkout (`--keep` keeps them). It
  refuses `reliaburger-test`, an existing VM and a dirty checkout.
- `scripts/release/nightly-qualify.sh --once --train release-X-Y-Z`
  arms one night, the evening before a planned freeze: a launchd job that
  builds and stages the train's tip at the cut-off, runs the long tiers
  overnight and disarms itself (`--disarm` cancels; `--dispatch` instead of
  `--once` starts the same night now). A night runs the power-cut and reboot
  runs, then the V02 and jobs fast soaks against a staged build of the tip,
  then the job final when the release needs the full gate, which it works
  out with `release_tier.py` (`--gate full` can raise it, never lower it).
  The staged build is the train's nightly build: `build.yml` on the train
  signs it with the nightly key, which
  no release trusts, and `stage.yml -f channel=nightly` publishes it as a
  `nightly-v…` pre-release that the website installer refuses
  ([nightly signing key](releasing.md#nightly-signing-key)). It writes a dated record naming the
  commit under `~/reliaburger-nightly/`; `--plan` prints the tiers and touches
  nothing. At code freeze `scripts/release/nightly.py freeze-check --commit SHA`
  checks that the latest green night ran the candidate's code, and
  `scripts/release/release_tier.py --previous vA --release vB` says whether a
  release needs the patch gate or the full one
  ([the release gate](releasing.md#the-release-gate)).
- `scripts/release/qualify-oci-reboot.sh --vm DISPOSABLE_LIMA_VM` runs from the
  host. It starts real OCI executions, force-stops the VM and checks recovery
  after the new kernel boot, including address retention until explicit
  release.
- `scripts/release/qualify-discovery-reboot.sh --vm DISPOSABLE_LIMA_VM` does the
  same for the complete standalone path, carrying discovery ownership through
  a power cut and then checking retirement, explicit redeployment and same-boot
  adoption.
- `scripts/release/qualify-storage-power-cut.sh --vm DISPOSABLE_LIMA_VM
  --fixture exporter|leases|backups|volumes --iterations N` cuts the VM's power at a
  random moment while worker processes export Parquet files (three exporters
  sharing one checkpoint and lock), mutate lease stores, upload and prune
  council backups, or snapshot, export and prune a loop-mounted Btrfs volume
  that a writer keeps filling (as root), each logging finished operations to
  a synced ledger. After
  the reboot it checks that every acknowledged export is at the destination
  byte for byte, that nothing was pruned before it was exported, that every
  acknowledged lease operation survived, that the newest acknowledged backups
  are intact and restorable, that every acknowledged volume write and snapshot
  archive survived whole, and that the lock and stores are reusable. It writes a Markdown
  record with a rule-of-three bound. It refuses the shared `reliaburger-test`
  VM.

They're one part of a release's acceptance, not all of it; the
[release runbook](releasing.md) lists the gates a candidate has to pass, and
the [release log](release-log.md) says how each release went through them.

### Running jobs beside apps

[Batch jobs](manual/14_batch-jobs.md)
explains it: one-off jobs, cron, deployment hooks and task arrays, how they share
resources with apps, namespace quotas and caps, retries, watching a run, and
reading its results. The [burger manifest](../examples/demo/burger/jobs.toml)
gives you mixed-size work to run beside a service.

Apps and jobs share each node's execution budget. State reports carry what a
node's task attempts and executors hold, and the leader counts it when it
places app replicas; a node that can't fit a placement reports the refusal and
the replica moves.

Image jobs run in a fresh container per attempt by default. Linux image jobs
can set `runtime = "shared-runc"` to reuse a small pool of containers, with
each command still in its own process under its own limits. Host jobs
(`runtime = "process"`) run an allowlisted command; Linux `bun --runtime
mixed`, or `auto` with runc installed, accepts them alongside containers. On
rootful Linux, host task arrays enforce CPU and memory limits; other host jobs
refuse limits.

The landing page's job recording uses the built-in `relish bench` scenarios.
The [timed job scenarios](qualification/2026-10-09-timed-job-scenarios/README.md)
record what each kind of job costs for 60 seconds on a small VM, with the rig
and its limits. The 12-hour job qualification on three nodes, at 4,600
accepted jobs a second, is [its own record](qualification/2026-10-17-v0.2.0-job-qualification.md) (#668), and resident
model workers (#641) are a separate, later feature.

How a council copes with a big fleet is measured with hollow nodes: real
agents with a runtime that runs nothing, hundreds in one process, in front of
a real three-member council in another (#1401).
`scripts/release/qualify-hollow-nodes.sh --sizes 100,500,1000` runs them one
size at a time; the [first record](qualification/2026-10-28-hollow-nodes.md)
has 100, 500 and 1,000 nodes on one Mac, and the limits it found.
