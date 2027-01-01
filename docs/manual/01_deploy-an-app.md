# Deploy an app

Workloads are TOML. An app is a long-running service; a job runs to
completion (retried up to 3 times with backoff).

```toml
[app.web]
exec = "target/debug/testapp"
command = ["--mode", "healthy", "--port", "8080"]
port = 8080

[app.web.health]
path = "/healthz"
interval = 10             # seconds between probes (default 10)
timeout = 5               # seconds per probe (default 5)
```

An app runs either a host binary (`exec`, or an inline `script`) or an
`image`. A host app runs on the node itself, and only if the node allows the
binary in `[process_workloads] allowed_binaries`. An image app needs a
container runtime: runc pulls `image` from a registry and runs it the way
Kubernetes would (`command` replaces the image's entrypoint, `args` its default
arguments). The process runtime (`bun --runtime process`) runs host apps only
and refuses an image app with `needs a container runtime`.

A host app listens on its `port` on the node itself, and that's where its
service name, `relish resolve` and the ingress send traffic: `127.0.0.1` on
its own node, the node's address from others. So a host app must listen on
all addresses (`0.0.0.0`) to be reachable from other nodes; one that listens
only on `127.0.0.1` is reachable only from its own. A container on the same node
can't reach a host app through its service name yet, because `127.0.0.1` in
a container is the container's own (#2617). Namespace isolation doesn't
really cover a host app: other namespaces can still reach it at the node's
addresses, such as `127.0.0.1` or the containers' gateway, as they always
could. Only one
process on a node can listen there, so placement puts at most one instance of
a host app with a `port` on each node, and never two host apps with the same
`port` on one node. That holds after a change too: give a host app a port
another host app on its node uses, or a port to an app with two replicas on
one node, and the replica that can't bind it moves or waits. A replica that
has nowhere left to go waits, and `relish
status` says why: `placed 2 of 3 replicas: every node that could run it
already has its port taken`. Give such an app no more replicas than
you have nodes it can run on, or give each app its own port. An image app
isn't limited this way: its `port` is inside its container. A node refuses a
host app whose `port` another host app already uses there (`host app
default/web already listens on port 8080 on this node`), one Bun serves on
itself (its API, ingress, DNS, registry or cluster ports), or one already
published for a container. If Bun restarts and finds a surviving host app
on such a port, it stops that instance and records an event saying why. An
image app gets a host port of its own from the
node's range, mapped onto the container's `port`. Before 0.3.5 a host app's
service pointed at a port from that range, where nothing listened (#2601).

A host app runs under a small owner process that outlives Bun, so restarting
Bun leaves the app running. If the owner dies too (an OOM kill, or `systemctl
kill -s KILL reliaburger`, which signals every process in Bun's unit), nothing
is left to stop the app, so the next Bun stops it through its cgroup, logs
`process owner died while its workload still runs; stopping the workload
through ...`, records an `orphaned-workload` event (in `relish events`, at
`warning`, with the instance, node and cgroup in its details), and starts that
instance again. The app gets its stop signal
first and up to its `stop_grace`, at most 3 s, before the kill; its
`pre_stop` command doesn't run, since the owner that would run it is gone.
Startup adopts instances one at a time, so each such instance can add up to
about 5 s to Bun's start.
That needs the app's own cgroup, which a node running as root on cgroup v2
gives it. Elsewhere (macOS, a rootless node) Bun can't tell the app's
processes from others that reused their IDs, so it doesn't start, and its
error names the process group to stop by hand (`kill -TERM -PGID`). The same
happens on a cgroup v2 node in rare cases: the app moved processes out of its
cgroup, or the dead owner ran a runtime command rather than an app. When Bun
is already running and a state read meets such a workload, it records a
`critical` `orphaned-workload` event saying why it can't stop it, once per
workload, and `relish wtf` shows it as `orphaned-workload-refused`, naming the
node and the process group to stop by hand, until the instance starts again.

Try it from a source checkout, with Bun started from the repository root:

```sh
bun --runtime process --config examples/node/process-runtime.toml
relish apply examples/phase-1/proc-minimal-app.toml
relish apps
```

Outside a checkout, `relish manual examples` writes every example config into
`./examples/`. The `container-*` ones run real images on runc.

## The rest of an app

Everything else is optional:

```toml
[app.api]
image = "ghcr.io/example/api:1.4.2"
port = 8080
replicas = 3              # or "*" for one per node
cpu = "250m-1000m"        # request-limit
memory = "256Mi-512Mi"
namespace = "shop"        # default: "default"
env = { LOG_LEVEL = "info" }

[app.api.placement]
required = ["zone=eu-west-1a"]  # node labels that must match
preferred = ["ssd=true"]
strategy = "spread"       # or "pack"; default "spread"

[[app.api.volumes]]
path = "/data"            # a managed volume; see `images-and-volumes`
```

A new replica goes to a node that passes `required` and runs the fewest of the
app's replicas. Among those, `preferred` labels count, and then by default the
node that's emptiest once the replica lands, by CPU and memory requests, as
Kubernetes does. An app with no `cpu` or `memory` request is ranked as if it
asked for 100m and 200 MiB, so a fleet of such apps spreads too; that's for
ranking only, and it never stops an app fitting a node. `strategy = "pack"`
prefers the fullest node instead, which keeps other nodes free for big
workloads. Neither strategy puts two replicas of one app on a node while
another eligible node runs fewer, and changing it doesn't move replicas that
are already running. Until 0.3.6 every app packed.

The leader places an app as soon as you apply it, and only on nodes that have
reported to it. Apply one in the first seconds after a cluster forms and all
its replicas can land on the first node, where they stay after the others join.
So wait until `relish nodes` shows every node before the first apply.
`relish inspect web` shows which node each replica is on. If they're all on one,
scale the app down to one and up again (for an app without a volume):

```sh
relish scale web --replicas 1
relish inspect web                # wait until one replica is left
relish scale web --replicas 3     # the new ones go to the other nodes
```

CPU follows Kubernetes: a bare number is cores (`cpu = "2"`, `cpu = "0.5-2"`)
and the `m` suffix is millicores (`"250m"` is a quarter of a core). Memory takes
`Ki`/`Mi`/`Gi`/`Ti`, and a bare number is bytes. A single value sets the request
and the limit to the same thing. A CPU limit can't be more than 65,536 cores.

The request only reserves memory on a node; the limit is the container's
ceiling. An app with an `image`, and each of its sidecars, needs a memory limit
of at least 16 MiB. runc starts every container with its own `runc init`
process inside the container's cgroup, and runc 1.4 needs up to 13 MB for it,
so `relish apply` refuses `memory = "8Mi"` instead of letting the start fail.
The request can still be smaller (`memory = "4Mi-16Mi"`). Host apps (`exec` or
`script`) have no floor.

An image app's container can hold at most 4,096 processes and threads at once
(its cgroup's `pids.max`), and so can each sidecar. One fork bomb or leaking
thread pool then fills its own container, not the node's process table, and
Bun can still start `runc` to stop it. Threads count, so an app that runs more
(a big JVM, a database with thousands of connections) sets its own, up to
32,768:

```toml
[app.search]
image = "ghcr.io/example/search:8.1"
memory = "2Gi-4Gi"
pids = 16384
```

Before 0.3.4 a container had no limit, so an app that already runs more than
4,096 threads needs `pids` before it moves to 0.3.4. `pids` doesn't apply to
`exec` and `script` apps, which run on the node itself.

Names (apps, jobs, namespaces) are lowercase DNS labels. Secrets go in `env`
encrypted; see `security`. Ingress, firewall and egress rules are in
`networking`, metrics scraping in `observability`. Every `[app.*]` field is
listed in `reference`.

## Health checks

One check answers three questions: has a new instance finished starting,
should it get traffic, and should it be restarted?

```toml
[app.api]
image = "ghcr.io/example/api:1.4.2"

[app.api.health]
path = "/healthz"
port = 8081               # default: the app's `port`
interval = 10             # seconds between probes (default 10)
timeout = 5               # seconds per probe, at most interval (default 5, or interval if shorter)
startup_timeout = 300     # seconds a new instance has to pass its first probe (default 300)
threshold_unhealthy = 3   # failed probes before traffic stops (default 3)
threshold_healthy = 1     # passing probes before traffic (re)starts (default 1)
restart_after = 60        # seconds failing while not ready before a restart (default 60)
restart = true            # false: stop its traffic, never restart it on health
initial_delay = 0         # seconds before the first probe (default 0)
```

Each instance goes through three phases:

- **Starting.** From the moment its process is up. Probes run every
  `interval` after `initial_delay`, and failures change nothing: the instance
  gets no traffic and isn't restarted. `threshold_healthy` passes in a row
  make it ready. If `startup_timeout` runs out first, the instance is given
  up (see below). A database replaying its log or a model loading its
  weights says how long it needs here, and isn't killed while it loads.
- **Ready.** It gets traffic: Onion, the ingress and the service catalogue
  route to it. `threshold_unhealthy` failed probes in a row make it not
  ready.
- **Not ready.** It's withdrawn from traffic at once, everywhere, but its
  process keeps running and its open connections are left alone.
  `threshold_healthy` passes put it back, with no restart. Only if it stays not ready
  for `restart_after` seconds is it restarted, with the usual backoff, and
  the node records `restart.health_failed` with the probe, how long it had
  been not ready and the `restart_after` it hit. Only a return to ready
  (`threshold_healthy` passes in a row) starts that clock again, so a hung
  app whose probe passes now and then is still restarted (the maintainer's
  decision of 13 December 2026).

Withdrawing is cheap and undoes itself; restarting throws away the
instance's caches and moves its load to the others. So an app that's
overloaded for half a minute, or whose database blips, leaves traffic and
comes back, instead of every replica being restarted in turn. A deadlocked
app still gets restarted, a minute later. Set `restart = false` for an app
whose check only says whether it can serve (a dependency's health, say), and
whose process you never want killed for it.

`relish lint` and `relish apply` warn about a check that looks like it probes
a dependency and still restarts the instance: an HTTP `path` with `deps`,
`dependencies` or `upstream` in it, or an `exec` command that reaches another
host (`pg_isready -h db.internal`, `curl http://payments.internal/health`).
When that dependency is down, every replica is restarted in turn and none of
them recovers. Set `restart = false`, or check the app itself. It's a guess,
so it warns and doesn't refuse; a client talking to its own instance
(`pg_isready -q`, `redis-cli ping`, anything on `localhost`) isn't warned.

`protocol` says how to probe. `http` (the default) and `https` send a `GET`
for `path` and pass on a 2xx answer (`https` doesn't check the
certificate). `tcp` connects to the port and passes when the connection is
accepted, which is what Redis, PostgreSQL, MySQL and most TCP services need:

```toml
[app.cache]
image = "redis:7"
port = 6379

[app.cache.health]
protocol = "tcp"          # probes health.port, or the app's port
```

`exec` runs a `command` inside the instance, where the app runs, with the
app's own environment, and passes when it exits 0 within `timeout`. It's for
the services whose own client says whether they're up:

```toml
[app.db]
image = "postgres:17"
port = 5432

[app.db.health]
protocol = "exec"
command = ["pg_isready", "-q"]
interval = 10             # at least 5 for exec
startup_timeout = 600     # a database replaying its log may need longer than 300
```

`redis-cli ping` and `mysqladmin ping` work the same way, and so does
`grpc_health_probe` for a gRPC service. An exec probe is a process, and on
runc a `runc exec` too, so it costs more than a TCP connect: `relish apply`
refuses an `interval` under 5 seconds or a `timeout` over 60 for one, and a
node runs at most four exec probes at once, no more than two of them for any
one app. A probe waiting for its turn isn't failing; its `timeout` starts
once it runs. One that waits a whole `interval` for its turn gives up as the
node's problem, not the app's. A command that doesn't exit within its
`timeout` fails the probe and is killed, along with anything it started.
Use commands that don't leave a daemon behind. A program the image doesn't
have fails the probe too, and the decision says `couldn't start`. The first
4 KiB of what the command printed, and its exit status, go into the
`restart.health_failed` and `restart.never_healthy` decisions as
`probe_output`, which `relish ... -o json` shows inside `untrusted`: the app
wrote it.

On an `exec` or `script` app the check runs on the host, beside the app, so
the node's `[process_workloads] allowed_binaries` must name its program, as it
must the app's own (placement and the node both check). Until mount isolation
lands (#714), it sees the host as the app does.

An app with a `port` and no `[health]` still gets a check: a TCP connect to
its port, at the defaults above (every 10 seconds, a 5 second timeout and a
300 second `startup_timeout`). It decides traffic only. The instance is
routed once its port accepts a connection, withdrawn after three refused
connects in a row and routed again when the port accepts, but it's never
restarted for it, as if `restart = false`. An instance whose port never opens
is given up when its `startup_timeout` runs out, like any check that never
passes, and records `restart.never_healthy`. A crash is still restarted. An
app with no `port` has nothing to connect to, so it's ready once its process
runs. Write a `[health]` to change any of this: an explicit check replaces
the implicit one. An app that takes longer than five minutes to open its
port, such as a model server loading its weights, needs one, with
`protocol = "tcp"` and a longer `startup_timeout`.
`relish lint -o json` lists each app that gets the implicit check under
`advice`, since it never restarts a hung instance.

> **Changed in 0.4.0.** Before 0.4.0 an app without `[health]` got traffic
> as soon as its process started, so its first clients could get refused
> connections while it opened its port. Now it waits for the port to accept,
> up to five minutes, before it takes traffic, and a deploy waits for it as
> long. An app that declares a `port` it never listens on (an `nginx`
> left on `port = 8080` when it listens on 80, say) never becomes ready and
> is given up after five minutes: set `port` to the port the app listens on,
> or drop it if nothing connects to the app.

`health.port` works without an app `port`, so an app can probe a separate
admin listener. `relish apply` refuses an `http` or `https` check without a
`path`, a `path` on a `tcp` or `exec` check, a `command` on anything but
`exec`, an `exec` check without one or with an `interval` under 5 seconds, a
check with no port to probe, a zero interval, timeout, threshold,
`startup_timeout` or `restart_after`, an `interval`, `initial_delay`,
`startup_timeout` or `restart_after` over a day (86400 seconds), a
`timeout` longer than the `interval`, a `startup_timeout` shorter than
`initial_delay` plus one `timeout`, a `restart_after` shorter than one
`interval`, a `restart_after` with `restart = false`, and a `path` that
doesn't start with a single `/` or that holds whitespace or a control
character. A query string is fine: `path = "/healthz?full=1"`. Defaults bend
to fit what you did write: leave `timeout` out and it's 5 seconds or the
interval, whichever is shorter, so `interval = 2` on its own is fine; leave
`startup_timeout` out and it's 300 seconds or `initial_delay` plus one
`timeout`, whichever is longer; leave `restart_after` out and it's 60
seconds or one `interval`, whichever is longer.

An instance that exits isn't a slow starter, whatever its exit code. One of
an app's own instances that exits before its first passing probe is restarted
at once, with the usual backoff, and records a `restart` event that says what
it exited with, so `relish wtf` sees a crash loop. So is one that exits while
it's not ready. While it starts again, `relish apps` says `default__web-0
exited with code 1 on node-1 and is starting again`, and `relish apply --wait`
gives the exit code too. A rollout's new instance isn't restarted: [the
deploy fails at once](#a-new-version-that-exits) and rolls back. An instance whose
process stays up but never passes (a wrong `path` or `port`, say) is given
up when its `startup_timeout` runs out, however many probes that took. The
node stops its process and marks it `failed` instead of restarting it, and
records why under `restart.never_healthy`. Restarting wouldn't help: the
same probe fails the same way. Fix the check, or give a slow starter a
longer `startup_timeout`, and apply again. A probe the node couldn't run at all
(a local error, never counted against the app) doesn't hold the window open
either: the decision then names the error under `probe_error`.

`relish apps NAME` names the three phases, with how long and why under any
instance that isn't ready:

```text
$ relish apps db
NODE                     INSTANCE             APP             NAMESPACE    STATE      PID        RESTARTS AGE
node-1                   default__db-0        db              default      starting   4121       0        2m
                                              starting 2m10s/10m (exec pg_isready -q)
node-2                   default__db-1        db              default      not-ready  3990       0        3h
                                              not-ready 40s (restart in 20s): exited 2 (exec pg_isready -q)
```

`-o json` says the phase in each instance's `state`, with the details under
`health`, and the runtime's own word (`health-wait`, `running`,
`unhealthy`) in `runtime_state`. `relish apply --wait`
names the check an instance is failing, why, and how far into its window it is
(`1 starting on node-1, failing exec pg_isready -q: exited 2 (2m10s of
10m)`), so a database replaying its log doesn't look stuck and a wrong path
shows at once ([a check that fails while you
wait](#a-check-that-fails-while-you-wait)). The node records
`health.not_ready` and `health.ready` decisions as an instance leaves and
rejoins traffic. An instance that does that four times in an hour without a
restart is flapping: the node stops recording each flip, and `relish wtf`
raises `health-flapping`. It also raises `never-ready` for an instance given up
at its `startup_timeout`, and notes one that's past half its window.

On a cluster there's one exception. An instance that still has no workload
identity when its startup window runs out, because the leader couldn't sign
its certificate yet, is restarted under its restart policy instead, and
records `restart.identity_missing`. An app that waits for its certificate
before it answers its health check isn't given up while the leader restarts.
The certificate landing starts its startup window again.

An app instance that crashes is restarted after a backoff that doubles with
each restart: 1 s, 2 s, 4 s, up to five minutes. A run of ten minutes
forgives the earlier restarts, so the next crash waits a second again, as a
sidecar's does. The RESTARTS column in `relish apps` still counts every
restart over the instance's life.

## Init containers

```toml
[app.api]
image = "ghcr.io/example/api:1.4.2"

[[app.api.init]]
image = "ghcr.io/example/migrate:2.1"   # default: the app's image
command = ["migrate", "up"]
```

Init containers run one after another before the app starts, each to
completion; a failure (or 300 seconds without finishing) fails the instance.
A runtime that's slow to say how an init container is doing doesn't: Bun asks
again, and fails the instance only when the runtime hasn't answered for 60
seconds in a row, with "no state read answered for ..." in the reason.
`relish cancel-deploy` stops a deploy that is waiting on an init container
at once, and kills the init.
Each runs its own `image` (pulled, trust-checked and pinned to a digest like
the app's), or the app's when it has none. It gets the app's environment,
with secrets decrypted, and the app's volume and config-file mounts, so a
migration can read `DATABASE_URL` and a config generator can write a volume.
The volume stays the app's: an init container doesn't take it over, so run it
as root (most images do) or as the app's user.

Give an init container variables of its own with `env`. They go on top of the
app's, and only that init container sees them:

```toml
[app.api]
image = "ghcr.io/example/api:1.4.2"
env = { LOG_LEVEL = "info" }

[[app.api.init]]
image = "ghcr.io/example/migrate:2.1"
command = ["migrate", "up"]
env = { LOG_LEVEL = "debug", LOCK_TIMEOUT = "30s" }
```

A value is plain text or a provider reference (`PROVIDER[name:path]`, see
`security`), resolved when the init container launches. If the provider fails,
the instance fails. An encrypted value (`ENC[AGE:...]`) is refused here: put it
in the app's `env`, which every init container inherits.

An `exec` or `script` app's init container that names no image runs its
command on the host, like the app. The node's `[process_workloads]
allowed_binaries` must name the command's first word by its full path, or the
deploy is refused, and the scheduler only places the app where it does:

```toml
[app.worker]
exec = "/usr/bin/python3"
command = ["worker.py"]

[[app.worker.init]]
command = ["/bin/sh", "-c", "mkdir -p /tmp/worker"]   # /bin/sh must be allowed
```

`relish lint` and `relish apply` warn about a host init whose command starts
with a bare name such as `echo`, and suggest the full path. It's a warning,
not a refusal: a node that allowlists the bare name word for word runs it,
looking it up on its `PATH`.

```text
warning: app default/worker: init container command "echo" is a bare name, but it runs on the host, where allowed_binaries names binaries by full path; use the full path (`command -v echo` on the node prints it)
```

## Sidecars

A sidecar is a container that runs beside every instance of an app for the
instance's whole life: a proxy in front of it, a log shipper reading its
files, an adapter for a protocol it doesn't speak.

> **Known issue in 0.3.5
> ([#2693](https://github.com/reliaburger/reliaburger/issues/2693)), fixed in
> 0.4.0.** On a Linux node with eBPF, a node running an app with a sidecar
> can't restart Bun: after a crash, a `systemctl restart` or `relish upgrade`,
> every start fails with `cannot restore workload ownership: kernel source
> entries have no original ownership`. Until 0.4.0, don't run sidecars on
> eBPF nodes you need to keep. A node already stuck comes back only when it's
> wiped and enrolled again, or with a fresh cluster; 0.4.0 starts a fresh
> cluster anyway.

```toml
[app.api]
image = "ghcr.io/example/api:1.4.2"
port = 8080
cpu = "250m-1"
memory = "256Mi-512Mi"

[[app.api.sidecar]]
name = "proxy"                         # a DNS label, unique in the app
image = "envoyproxy/envoy:v1.31.0"     # default: the app's image
args = ["-c", "/etc/envoy/envoy.yaml"]
cpu = "50m-200m"
memory = "64Mi-128Mi"
env = { ENVOY_LOG_LEVEL = "warn" }

[[app.api.sidecar]]
name = "logs"
image = "ghcr.io/example/shipper:3.0"
```

A sidecar joins its instance's network namespace, so the app reaches the
proxy on `localhost:10000` and the proxy reaches the app on `localhost:8080`.
It gets its own cgroup with its own `cpu` and `memory` limits. Like an init
container, it runs its own `image` (pulled, trust-checked and pinned), or the
app's, and it gets the app's environment and volume and config-file mounts.
Its own `env` goes on top: plain values and `PROVIDER[...]` references,
which are resolved when it starts. An encrypted value belongs in the app's
`env`, which every sidecar inherits. That includes its secrets: see
[Secrets](10_security.md#secrets).

The order is fixed:

1. The app's instance is created, with its network namespace.
2. Its init containers run, each to completion.
3. Its sidecars start, in the order you list them.
4. The app starts.

A stop goes the other way. The app gets its `pre_stop`, signal and grace
first. Only once it has exited does each sidecar stop, in the order you list
them, each its own way: its own `pre_stop` command, run inside it, then its
`stop_signal` (its image's `STOPSIGNAL`, else SIGTERM) and its `stop_grace`,
then SIGKILL if it's still running. A sidecar takes none of these from its
app; one that sets no `stop_grace` gets the grace the stop itself gives (a
deploy's `drain_timeout`, or the node's stop grace):

```toml
[app.api]
image = "ghcr.io/example/api:1.4.2"

[[app.api.sidecar]]
name = "logs"
image = "ghcr.io/example/shipper:3.0"
stop_signal = "SIGINT"
stop_grace = "20s"
pre_stop = ["/bin/ship", "--flush"]
pre_stop_timeout = "10s"                # default 30s
```

The four fields mean what they mean on an app (see
[Stopping gracefully](#stopping-gracefully)). Before 0.4.1 every sidecar got
SIGTERM and its app's caller's grace. A proxy keeps answering until
the app is gone, and a log shipper sees the app's last lines. The network
stays too: on rootful runc the namespace and its interface belong to the
app's instance, and Bun keeps them, address and all, until every sidecar has
exited, so a shipper's final flush to a remote store still goes out. A
sidecar stays held to its app's namespace rules and `egress` allowlist
throughout, until it has exited. Sidecars stop in turn, and Bun holds the
network for each for at most two hours and ten minutes from when the one
before it exited, longer than any sidecar's own stop can take. A Bun restart
starts that clock again. (Rootless runc can't run sidecars at all.) Only
then are they torn down. Before 0.4.1 the interface went with the app, and
a sidecar spent its grace with `localhost` alone.

When a sidecar exits, Bun starts it again on its own, while the app keeps
running and keeps its address. The first restart is immediate, then they
back off: 1 s, 2 s, 4 s, up to a minute. A sidecar that then runs for ten
minutes is forgiven, and its next crash restarts it at once again. It
always comes back as its instance launched it, so mid-rollout an old
instance keeps its old sidecars. When the app exits, its sidecars
restart with it: they stop after it and start again before it, because on
runc the network namespace goes with the app's instance.

A sidecar can have a health check of its own, written as an app's
`[health]` is (see [Health checks](#health-checks)):

```toml
[app.api]
image = "ghcr.io/example/api:1.4.2"

[[app.api.sidecar]]
name = "proxy"
image = "envoyproxy/envoy:v1.31.0"

[app.api.sidecar.health]
path = "/ready"
port = 9901                             # required for http, https and tcp
threshold_healthy = 2
restart_after = 30
```

A sidecar has no port of its own, so an `http`, `https` or `tcp` check
names the `port` it probes. The probe goes to the instance's address, which
the sidecar shares. An `exec` check runs its command inside the sidecar.

A checked sidecar holds its app's start. After each checked sidecar starts,
the next one, and in the end the app, waits until it has passed
`threshold_healthy` probes in a row. A sidecar that doesn't pass within its
`startup_timeout` (300 s unless you set it) is killed, and fails its
instance's launch just as one that can't start does: the app never starts
behind a proxy that isn't answering yet. During a deploy, the wait also ends
at the deploy's own health wait, `[deploy] health_timeout`, which all of an
instance's sidecars share: a `health_timeout = "30s"` meant for a fast
rollback isn't stretched by each sidecar's 300 s window. The deploy's wait
for the app itself starts again once the app has started. A stop, a drain
or a cancelled deploy ends any startup wait at once, even in its
`initial_delay`.

Once its app runs, the check keeps probing at its `interval`. After
`threshold_unhealthy` failures in a row the sidecar is `not ready`. If it
stays that way for `restart_after` seconds, Bun stops it and restarts it on
its own, as if it had crashed: the app keeps running and keeps its address,
and the restart counts towards the sidecar's backoff. The stop sends the
sidecar's own `stop_signal` and waits its `stop_grace`, at most 30 s, before
SIGKILL, so a log shipper can flush. Its `pre_stop` command isn't run: a
sidecar failing its check may hang in it. `restart = false`
only reports it. A sidecar's check decides nothing about the app's traffic:
the app's own check does that.

The scheduler adds each sidecar's `cpu` and `memory` requests to the app's
when it places a replica, and a namespace quota counts them too. Above, one
replica of `api` requests 300m of CPU and 320 MiB of memory.

Sidecars need a runtime that can share a network namespace, which today means
rootful runc. The scheduler only places an app with sidecars on such nodes.
A node on Apple Container (each container is its own VM), rootless runc or
`--runtime process` refuses one at apply, saying why. `relish lint` and
`apply` also refuse sidecars on an `exec` or `script` app, which runs in the
node's own network.

Namespace isolation and egress allowlists cover sidecars. A sidecar belongs
to its app's namespace, and its app's `allow_from` grants are its grants
too: it reaches what its app may reach in other namespaces, and nothing
else. An app's `egress` allowlist binds each of its sidecars as well, from
before the sidecar starts, so a proxy or a log shipper reaches only what
the app may (see [Who may connect](03_networking.md#who-may-connect)). Before 0.4.1 `apply`
refused sidecars on an app with an allowlist.

A Bun restart or self-upgrade adopts running sidecars along with their
app: each sidecar has an adoption record of its own, and the new Bun checks
that the process it names is still the one the runtime runs before it takes
it over. A sidecar that can't be adopted this way, because it crashed while
Bun was down, say, starts again after its next backoff, which is at once
(on Bun's next tick) if it had never restarted. Its record also keeps how
often it has restarted and when its backoff ends, so a Bun restart changes
neither: a sidecar in a crash loop keeps its count and waits out the rest of
its backoff.

`relish apps NAME` lists each instance's sidecars under it, with their
state and how often each has restarted on its own:

```text
NODE                     INSTANCE             APP             NAMESPACE    STATE      PID        RESTARTS AGE
node-1                   default__api-0       api             default      ready      4211       0        2h
                         + proxy              sidecar                      running    -          0        -
                         + logs               sidecar                      backoff    -          3        -
```

A sidecar is `starting` while its app is still being prepared or started
(sidecars start first), then `running`, `not-ready` while its health check
fails, in `backoff` after it exited,
`restarting`, or `stopped` while its app isn't running. One the node refused
to start again is listed as `refused`, with the reason, whatever its app is
doing (see [Runtime knobs](10_security.md#runtime-knobs)). A new instance's
sidecars start at 0, and a crash after ten quiet minutes counts as the first
again. `-o json` puts the same on each instance as `sidecars`, a list of
`name`, `id`, `state`, `restart_count` and, for a refused one, `refused`.

`relish status` counts them on its `instances` line, and a sidecar that's
down beside its running instance (`not-ready`, in backoff, restarting or
refused) makes that line a warning and the cluster `DEGRADED`. `relish wtf`
names each one: a sidecar the node refused to start again
(`sidecar-refused`), one that keeps crashing, in backoff or restarting after
three or more restarts (`sidecar-crash-loop`), and any other that's down
(`sidecar-down`), with the sidecar and its node. That includes a single
crash: a sidecar waiting out even its first backoff, or being restarted,
reads `DEGRADED` until it's running again. That's intended (maintainer, 19
Dec 2026); `sidecar-crash-loop` is what says it keeps happening.

## Config files

```toml
[app.api]
image = "ghcr.io/example/api:1.4.2"

[[app.api.config_file]]
path = "/etc/api/config.yaml"
content = """
log_level: info
"""
```

Each instance gets its own read-only copy, so two files with the same name in
different directories don't clash, and a rollout never changes the file under
an instance that's already running. The copy goes when the instance does.
`source` instead of `content` mounts a file from the node itself; see
`images-and-volumes`.

## What a field can't do

`relish apply` refuses a field it can't honour, rather than run something
different from the config:

- `gpu` above 0: GPU workloads aren't supported yet
  ([#359](https://github.com/reliaburger/reliaburger/issues/359)).
- `egress.allow_franchise`: cross-cluster egress doesn't exist yet.
- `volumes`, `config_file`, `run_as_user` and `run_as_group` on an `exec` or
  `script` app: a process workload runs on the host, with no mounts and no
  user switch.
- A volume `size` the node can't enforce (see `images-and-volumes`), or a
  changed `size` on a volume that already exists. Those fail the deploy on
  that node.

## Autoscaling

An `autoscale` block lets the leader move `replicas` between `min` and `max`:

```toml
[app.api]
image = "ghcr.io/example/api:1.4.2"

[app.api.autoscale]
metric = "cpu"            # or "memory" (needs a memory request)
target = "70%"            # of each replica's request
min = 2
max = 10
```

`min` must be at least 1. There's no scale-to-zero: CPU and memory come from
running replicas, so an app at zero would have nothing to scale back up on, and
`relish apply` refuses `min = 0`. To park an app at zero by hand, use
`relish stop`.

Once the autoscaler has scaled an app, its count is the app's desired
replicas everywhere: `relish status`, `relish apps`, `relish inspect` and
`relish wtf` judge `api` at 4 replicas against the 4 the autoscaler wants, not
the `replicas` in your file. Applying a spec that changes `replicas`, or drops
`[autoscale]`, hands the count back to the file. A stopped app shows the
file's `replicas` as its desired count.

Every 30 seconds the leader averages each replica's use over
`evaluation_window` (default `5m`) and compares it with `target`. Each node
sends the leader one summary per minute, after the minute is over. So the
leader counts the window back from the newest complete minute, plus the
minute before that one in case the newest hasn't arrived yet. Expect the first
scale 1–3 minutes after load changes, depending on the window. Replicas still
in their startup window are left out of the average: a JVM or a model warming
up burns CPU before it serves anything, and counting it would make a scale-up
look like more load and scale again. A replica that's not ready (withdrawn
after failing its check) still counts: that's load the app has.

If the leader has no usage for an app for longer than its window plus two
minutes, it can't scale it. It says so once, with a warning event, and again
with an info event when the usage comes back:

```text
$ relish events --app api --severity warning
TIME (UTC)            SEVERITY  KIND            NODE          TARGET                    MESSAGE
2026-12-10 07:31:30   warning   autoscale       node-2        api@default               autoscaler: no process_cpu_percent for default/api in the last 180 s; it can't scale until its metrics reach the leader
```

Check that the app's replicas are running and that `relish metrics api` shows
`process_cpu_percent` (or `process_memory_bytes`) for them.

## Namespace quotas

A `[namespace]` block gives a namespace a budget:

```toml
[namespace.shop]
cpu = "4"                 # summed requests of every replica
memory = "8Gi"
max_apps = 10
max_replicas = 30
```

The scheduler checks the budget when it places an app, not when you apply it.
`relish apply` accepts an app that doesn't fit; it just isn't placed, and
running apps are never evicted to make room. The app says why everywhere you'd
look:

```text
$ relish apps --namespace shop
NAMESPACE      APP                  STATE      READY   RESTARTS NODES                    AGE
shop           big                  down       0/2     0        -                        -

big (namespace shop) not placed, blocked: namespace "shop" would exceed CPU quota: 3000+2000 > 4000m

$ relish inspect big
App: big (namespace shop)
  Replicas:  2 desired, 0 running
  Blocked:   namespace "shop" would exceed CPU quota: 3000+2000 > 4000m
```

The dashboard lists the app as `down` and says `Not placed, blocked:` with
the same reason on its page, and `relish wtf` raises a `quota-blocked`
warning. The reason lives in the council, so any node gives the same answer.
Raise the budget, or shrink or delete other apps in the namespace, and the
next scheduling pass (a few seconds later) places the app and clears the
reason.

The same budget covers jobs. The leader charges each job attempt it lets start
against the namespace's `cpu`, `memory` and GPU budget, after the namespace's
apps, so a job never displaces an app that fits. A job with no room waits
instead of failing, and `relish batch-status ID` says why (`waiting for quota:
namespace "shop" would exceed CPU quota: …`). Running attempts are never
stopped; new ones start as old ones finish. `max_apps` and `max_replicas`
count apps only. See "Execution and capacity limits" in the batch jobs chapter.

A `[namespace]` block can also give the namespace its own secret key with
`secret_key = true`, so its encrypted values don't decrypt anywhere else. See
"A key per namespace" in the security chapter.

## When some replicas don't fit

The scheduler places every replica it can find a node for. Ask for three when
the cluster only has room for two, and you get two, plus a reason that stays
until the third finds a home:

```text
$ relish apps --unhealthy
NAMESPACE      APP                  STATE      READY   RESTARTS NODES                    AGE
default        web                  degraded   2/3     0        node-1,node-2            5m

web (namespace default) unschedulable: placed 2 of 3 replicas: no node that can run it has room

$ relish inspect web
App: web (namespace default)
  Replicas:  3 desired, 2 running
  Placed:    node-1 1, node-2 1
  Unplaced:  placed 2 of 3 replicas: no node that can run it has room
```

The reason is the first rule no node passes, in the order the scheduler checks
them: no node is ready, no ready node has the app's `required` labels, none
runs containers for an image app, none can enforce its egress or DNS needs or
run its host binary, every one already has the port a host app listens on
taken (`every node that could run it already has its port taken`), or none
has room. When no node can take new work because every one is cordoned, the
reason says that instead (`every node is cordoned; relish nodes says why`).
`relish wtf` raises an `unschedulable` warning with the same reason, and the
leader logs it and records a `placement` event once when it starts and once
when it clears. Add a node, free some room, or relax the constraint, and the
next scheduling pass places the rest.

A drain can make an app short without taking anything down. Its replicas keep
running on the draining node until their replacements start somewhere else,
and when no other node can take them, `relish apps` says it's the
replacements that wait, not the app:

```text
pin-web (namespace default) waits on a drain: its replacements can't be placed (0 of 2): no ready node has its required labels (pin=yes)
```

`relish drain status` lists the same replicas as `waiting`
([Operations](12_operations.md)). If no replica of the app is running, it's
`unschedulable`, as above.

An `exec` or `script` app only goes to nodes that would run it: the node's
`[process_workloads] allowed_binaries` must name the `exec` path (`/bin/sh` for
a script), and `mount_isolation` must be off. A node whose allowlist stops
covering the binary loses the replica to one that still does.

## When the binary isn't there

The allowlist says a node may run a binary. It doesn't say the binary is
installed. Bun checks just before it launches a process app: if the `exec`
path, or the first word of `command`, doesn't exist or isn't executable, the
deploy fails at once with the reason, and the instance goes to `failed`:

```text
$ relish apply ghost.toml
  deploying app ghost (replicas: 1)
  creating instance default__ghost-0
error: API error (status 500): instance default__ghost-0 cannot launch: binary not found: /usr/local/bin/ghost-server

$ relish apps ghost
NODE                     INSTANCE             APP             NAMESPACE    STATE      PID        RESTARTS AGE
node-1                   default__ghost-0     ghost           default      failed     -          0        1m

default__ghost-0 (ghost, namespace default) failed on node-1: binary not found: /usr/local/bin/ghost-server
```

A bare name like `bun` is looked up on the app's `PATH`, the way a shell would.
A directory, or a file without an execute bit, fails with `binary not
executable` instead. `relish wtf` raises a critical `launch-failed` finding
with the same reason. The same goes for a binary deleted while the deploy is
starting it, and for a running app whose binary is deleted: the app keeps
running, but when it exits, its restart fails at once with the reason instead
of using up its restart attempts. Waiting won't fix this one, so nothing
waits: install the binary, or fix the spec and apply it again. In a cluster,
the node's placement reconciler tries the deploy again on its usual backoff
(five seconds, doubling to five minutes), so installing the binary is enough
on its own.

## When a node stops reporting

A node can stay alive in gossip while its reports stop, say because its
report worker wedged. Its replicas may still be serving, so the leader leaves
them for `[reporting_tree] stale_node_grace_secs` (five minutes by default)
after the reports go stale, then places them elsewhere. Daemon sets get the
same grace. An app with a managed volume never moves off its node this way;
see `images-and-volumes`.

## The everyday loop

```sh
relish apply app.toml            # deploy (or converge) everything in the file
relish apply app.toml --wait     # ...and return once its apps run and pass their health checks
relish apply app.toml --build --wait # try a code change: build its images, apply, wait
relish apply app.toml --dry-run  # preview; no-agent output states its offline assumption
cat app.toml | relish apply -f - # the manifest from standard input, for a pipe or an agent with no files
relish lint app.toml             # validate only
relish logs web -f               # stream logs from every node (--tail 20 for the last 20)
relish exec web env              # run a command inside an instance; exits with its exit code
relish exec -it web -- sh        # a shell inside an instance
relish events --app web          # the cluster's recent events for one app
relish top                       # every workload on every node, with CPU and memory
relish inspect web               # every instance on every node, desired vs running
relish scale web --replicas 3    # set the count; the next apply of the file puts back its count
relish set env web POOL_SIZE=12  # change one env value as a deploy; the next apply puts back the file's
relish stop web                  # scale to zero; `relish apply` starts it again
relish delete web                # remove the app from the cluster
```

### A shell in an instance

`relish exec` runs a command inside a running instance, where the app runs:
in its container for an image app, as the app's own user and environment for
a host app. A `not-ready` instance counts: it's withdrawn from traffic but
kept up so you can get in and fix it. Without `--instance`, `relish exec`
picks a `ready` instance when there is one. Its output streams back as the command writes it, stdout to your
stdout and stderr to your stderr, and `relish` exits with the command's own
exit code, so `relish exec web ls /ready` works in a shell `if`.

```sh
relish exec -it web -- sh                     # a shell, with a terminal
relish exec web -- tail -f /var/log/app.log   # follow a file until Ctrl-C
relish exec -i web -- psql < migrate.sql      # pipe a file into a command
relish exec --instance default__web-1 web -- env   # one instance in particular
```

The flags are `docker exec`'s and `kubectl exec`'s:

- `-i` sends your stdin to the command. When your stdin ends (end of the
  file, or Ctrl-D at a terminal), so does the command's.
- `-t` gives the command a terminal of your terminal's size from its first
  moment, and follows when you resize your window. With `-i` as well, your terminal goes into raw
  mode for the session: every key, Ctrl-C and Ctrl-D included, goes to the
  remote terminal, which does the echoing and line editing. Ctrl-C then
  interrupts what runs in the shell, not `relish`, and `exit` or Ctrl-D at an
  empty prompt ends the session. `relish` puts your terminal back however
  the session ends. `-t` needs your stdin to be a terminal.
- `--instance` picks one instance by name (see [instance names](#instance-names)):
  the whole id (`default__web-1`), the id without its namespace (`web-1`), or
  just the ordinal (`1`), as `port-forward` takes them. Without it, `relish
  exec` runs in an instance on the node you're connected to when that node
  runs one, and otherwise on the lowest-named node that does, so you don't
  need to know where the app runs. Either way it says where, on stderr, before
  the command starts: `exec: default__web-1 on node-2`. Your stdout gets only
  the command's output. If you meant the node you're connected to, check that
  line: when that node has no running instance, it names another node. To be
  sure, name the instance with `--instance`.

`relish`'s own flags go before the app name. After it, `--` starts the
command, and everything from there on is the command's. You can leave `--`
out, and the command then starts at its first word, but a flag between the
app name and that word is still `relish`'s: `relish exec web -i cat` sends
your stdin to `cat`. With `--` you never have to think about it.

`relish exec` takes a Deployer token (an Admin one works too). A read-only
token gets `403 … requires deployer role`. If the token has a permission
block, the block needs `exec` for the app (see `security`).

Without `-t`, Ctrl-C ends the session: the command is killed, and `relish`
exits `130`. Closing the session any other way kills it too: losing the
connection, killing `relish`, or the node's own limits. A session that sees no
input and no output for 30 minutes is closed, a node runs at most 16 sessions
at once, and a session ends when the token that opened it is revoked or
expires. A command killed by a signal makes `relish` exit `1`, with a line
saying so.

Output arrives while the command runs, so a session has no time limit of its
own. Ask for `-o json` and you get the one-shot answer
instead: the command runs once with no stdin and no terminal, for at most five
minutes, and `relish` prints the agent envelope (`"command": "exec"`) once
it has exited. A command that ran is an answer, whatever its exit code: `ok`
is `true` and `data` is `{app, namespace, command, instance, node, exit_code,
output}`, `instance` and `node` saying where it ran. When
`relish` can't run it, `ok` is `false` and `error.code` says why:
`not_found` (no running instance), `command_not_found` (the instance is
there, the command isn't), `forbidden` (the token), `unreachable`,
`usage` or `api` (the node couldn't start it). The output is at most 1 MiB,
stdout first and then stderr; past that it's cut, and its last line reads
`[output cut at 1 MiB]`. That's what an agent wants, so `-o json` with `-i`
or `-t` is refused as a `usage` error, with the command to run instead in
`hint`.

When `relish exec` can't find a running instance on any node it reached, it
says no running instance was found on any reachable node and points at
`relish apps web --namespace default`, whatever the reason: a typo, the wrong `--namespace`, a stopped app or a crashed one.
`relish apps` (or `relish inspect web`) tells them apart. A
command that doesn't exist in the instance (`relish exec web nosuch`) says
`relish: command not found in the instance: nosuch` and exits `127`, as a
shell would; a file that's there but not executable exits `126`. On a node
older than 0.4.0 it printed `Error: No such file or directory (os error 2)`
and exited `1` instead. A runc instance reports a missing command through
runc, as runc's own exit code.

`apply` and `deploy` check the file's syntax and field values locally. In a cluster, the leader checks permission/build namespace references against both the file and namespaces already created. You don't need to repeat a namespace declaration, which could replace its existing budget. `relish lint` works offline, so it requires those references to be declared in the file. Applying a build declaration validates its namespace; use `relish build` to execute the build.

In a cluster, `relish stop` and `relish delete` return as soon as the council
has recorded the change. Each node then retires its instances on its own, and
a node that's unreachable does so when it comes back. Run `relish apps web` (or
`relish inspect web`) to watch the instances go.

### Waiting until it runs

`relish apply` on a cluster returns as soon as the council has recorded the
change. The scheduler places the apps afterwards, and each node pulls the
image and starts its share, so a script or a checklist that goes straight on
to `curl` finds nothing there yet. `--wait` holds on
until every app in the file is ready:

```text
$ relish apply --wait web.toml
applied 2 app(s); waiting up to 5m for them to run
[   1s] web: 0/3 running; placed on node-1, node-2, node-3
[   2s] web: 0/3 running; 3 pulling nginx:1.27 on node-1, node-2, node-3
[   2s] worker: 0/1 running; 1 starting on node-2
[   3s] worker: ready, 1/1 running on node-2
[  14s] web: 1/3 running; 2 waiting for the health check on node-2, node-3
[  17s] web: ready, 3/3 running on node-1, node-2, node-3
2 app(s) ready in 17s
```

An app is ready when it runs as many replicas as it wants, each of them has
passed its health check (an app with a `port` and no `[health]` once its
port accepts a connection, and an app with neither once its process starts), and, on a cluster, its spec has finished rolling out. That
last part matters for an update: the old version's instances are still
running when `apply` returns, so `--wait` waits for the leader to record
that the new spec runs healthy on every node it's placed on, after the
rolling deploy. Each line goes to stderr when something changes, with the
seconds since the apply.

An app with a `port` is a service, and it's ready only once every node
routes to it as well: each node's own view of the service lists every
running replica as a healthy backend, so a client's first connection works
on any node. A replica runs on its node a few seconds before the other nodes
learn about it, and until 0.3.5 `--wait` returned in between, so clients
elsewhere got "Operation not permitted" for those seconds. In between, the
line says which nodes don't route to it yet:

```text
[  12s] queue: 1/1 running; not routed yet from node-1, node-3
[  14s] queue: ready, 1/1 running on node-2
```

A node that doesn't answer at all doesn't hold the wait. A node that lists
its instances but doesn't show its routing in time does, because nothing
says it routes yet; the line names it, `no routing answer from node-2`, and
`routable` stays `null` until it answers. An instance on a node the app no
longer runs on is on its way out, so the wait doesn't wait for a route to
it. Through an entry node running 0.3.4 or older, which doesn't relay each node's routing, `--wait`
goes by the running replicas alone and says so once:

```text
note: the cluster can't show each node's routing (it may run an older release); --wait doesn't wait for every node to route to the apps
```

A cluster whose leader runs 0.3.2 or older, such as one halfway through
`relish upgrade` (which upgrades the leader last), can't say whether a
rollout finished. `--wait` then counts only the instances that run the image
the file names, so the old version's instances don't make an update look
ready, and prints a note once:

```text
note: the cluster can't report rollouts (it may run an older release); --wait counts only instances running the applied image
```

Where it can't tell the versions apart by image, for a process workload or
an image a node pinned to its digest, it counts every running replica and
warns once that it does:

```text
warning: the cluster can't report rollouts (it may run an older release), so --wait counts running replicas only
```

#### A check that fails while you wait

An instance whose health check fails is named on the next look, about a
second later, while `--wait` goes on waiting:

```text
$ relish apply --wait web.toml
applied 1 app(s); waiting up to 5m for them to run
[   0s] web: 1/1 running; finishing the rollout
[   4s] web: 1/1 running; 1 starting on node-1, failing http port 8080 path /healthz: 404 (0s of 1m)
    default__web-g2-0's last log lines:
      | Serving HTTP on 0.0.0.0 port 8080
      | "GET /healthz HTTP/1.1" 404
[   5s] web: 1/1 running; 1 starting on node-1, failing http port 8080 path /healthz: 404 (1s of 1m)
```

That's the node, the check, how the last probe failed (`404`, `refused`,
`timed out`, `exited 2`), and how long the instance has been starting out of
how long it gets. A new instance in a rolling deploy gets the deploy's
`health_timeout`; an app's first instances get their `startup_timeout`. Here
the old version still serves (`1/1 running`), so there's time to look.

An app that exits refuses its probes too. When that's why, the line says
`exited with code 1` in place of `refused`, and so does `failing` with `-o
json`.

The lines after a `|` are the app's own, its last five, shown once for each
way an instance fails. They come a second or so after the line that names the
check, because nothing waits for them. Reliaburger takes out control
characters and anything that looks like a secret. It finds secrets by their
pattern, so it can miss one. In CI these lines land in the job's log, where
more people may read them than can run `relish logs`, so keep secrets out of
what your app logs.

"Failing" isn't "failed". A slow starter fails its first probes too, so
`--wait` doesn't stop early and the exit code doesn't change: if the check
passes in time, the app is ready and the exit code is 0. If the deploy gives
up instead, the closing lines name the check and show the last log lines
again, though the instance is gone by then. To give up sooner, set
[`max_failed_probes`](#giving-up-on-a-new-version-early).

"As many replicas as it wants" is the file's `replicas`, with two
exceptions. A daemon set (`replicas = "*"`) wants one on each node it can
run on, so a node its `placement` rules out doesn't hold the wait up. An
autoscaled app wants whatever count the autoscaler holds it at, which can
be below or above the file's `replicas`. For both, `--wait` goes by what the
scheduler placed, once it has placed them all.

`--timeout` bounds the wait (`90s`, `5m`, `1h`; 5 minutes by default). When
it runs out, `apply` names each app that isn't ready, what it was doing, and
why when the cluster knows: a namespace quota, no node with room or the
labels it asks for, an image that won't pull, a crash loop or a failing
health check:

```text
not ready after 5m: 1 of 2 app(s)
  big (namespace shop): 0/2 running; not placed yet
    unschedulable: placed 0 of 2 replicas: no ready node has its required labels
The change is applied. `relish apps big --namespace shop` shows where it stands.
```

A rollout that fails ends the wait at once, because the cluster doesn't
retry a spec that failed (see [rolling deploys](#rolling-deploys)). The
exit code tells a script which case it's in:

| Exit | Meaning |
|------|---------|
| 0 | Applied, and every app is ready |
| 1 | Applied, but an app wasn't ready in time, or its rollout failed. The change stays applied and the cluster keeps working on it |
| 2 | The command line was wrong |
| 3 | `relish` couldn't reach the cluster or authenticate to it |
| 4 | The cluster refused the apply: a permission, a policy or someone else's lease |
| 5 | Anything else, such as a manifest that doesn't parse |

Jobs, namespaces, policies and builds have nothing to wait for: the apply is
done once it returns. A job's runs are followed with `relish jobs`, a task
array's with `relish batch watch`. `--wait` can't be combined with
`--dry-run`, which applies nothing, or `--rerun-jobs`. Preview the change
with `--dry-run` first, then apply it with `--wait`.

With `-o json`, `apply --wait` answers in the same envelope as `relish
agent` (see [working with an AI agent](16_working-with-an-ai-agent.md)):
`ok` is `true` whenever the apply went through, `data.ready` says whether
every app is ready, `data.apps` has each one's counts, phase and reason (and
`routable`, whether every node routes to a service: `null` when it can't
be told), and
`next` points at `relish apps` for the ones that aren't, and at the logs of an
instance that's failing its check. Each app's `failing` lists up to three such
instances: the `check`, the `reason`, `failing_seconds`, `failed_probes`, the
`phase_seconds` and `limit_seconds` the line shows, and `logs`, the app's
lines in an `untrusted` object. `failing_count` counts them all. After a
rollback `failing` keeps the last ones seen, with `current: false`. A failed apply is
`ok: false` with an `error.code`. Without `--wait`, `apply -o json` prints
the node's answer as before.

### Trying a code change: `--build`

When the file has `[build.*]` sections, `--build` builds them first, as
[`relish build`](11_images-and-volumes.md#building-images) does, then applies
the file. With `--wait`, one command takes you from an edit to a verdict:

```text
$ relish apply app.toml --build --wait
building image "api" → pickle://api:dev
  building linux/arm64 (all 3 nodes)
...
api: api:dev has a new digest, so the app rolls out: sha256:44d0c286573e... (was sha256:46fed023fe1a...)
applied 1 app(s); waiting up to 5m for them to run
[   9s] api: ready, 1/1 running on node-2
1 app(s) ready in 9s
took build 21s, apply 0s, wait 9s
```

You don't need a new tag for each try. The apply binds the tag to the digest
the build just pushed, so a changed image rolls out under the same name.

Every `--build` that succeeds makes a new image and rolls the app out, even if
nothing changed: Buildah writes the time of the build into the image, so each
build has a digest of its own. The output says when an app's digest changed.
If you haven't changed the code, apply without `--build`.

- **A build that fails stops there.** Nothing is applied, the cluster runs
  what it ran before, and the end of the build's output says why: its last 40
  lines, stdout and stderr together, 4 KiB at most. The cluster stores them with
  the build, and whoever may read builds in that namespace can read them, so
  don't print secrets in a `RUN` step.
- **A token whose role can't apply is refused first**, before anything is
  uploaded or built, with the refusal `relish apply` gives. That covers the
  role only. A token scoped to other namespaces is refused when its build
  reaches the cluster: its context is uploaded by then, but nothing is applied.
- **The file must be a local one** with at least one `[build.*]` section,
  because the contexts are directories beside it. A URL or standard input is a
  usage error, and so is a file with nothing to build.
- **`--build --dry-run`** lists what it would build, then what the apply would
  change, and builds nothing. It compares the file as written, so it can't
  know the digest a build would give.

The exit codes are the ones [above](#waiting-until-it-runs), with or without
`--wait`: a failed build exits 5, and 1 still means applied but not ready.
`--timeout` bounds only the wait. A build has the time `relish build` gives
it. `--build` can't be combined with `--rerun-jobs`.

With `-o json` the answer is one envelope. `stages` says how far it got:
`reached` (`build`, `apply` or `wait`), how long each stage `took`, the
`images` it built with their platforms and why, the apps `rolling_out` onto a
new digest (`was` and `now`), and the `first_failure`. It's under `data` once
the cluster answered that the file was applied, and under `error` when the
build or the apply failed. After an apply that failed with a `5xx` or a lost
connection, `relish` can't tell whether the cluster took the change: look with
`relish apps`. `rolling_out` comes from a look before the apply and one after,
so an empty list doesn't prove that nothing rolls out. What a failed build
printed is in `first_failure.output`, an `untrusted` object.

### Scaling without editing the file

`relish scale web --replicas 3` sets the app's count in the cluster. It
changes the spec the council holds, the same one `relish apply` writes, and
leaves the rest of the spec alone: the image stays the digest it was bound
to. It isn't an override. Apply the file again and the file's count comes
back, and until you do, `relish apply app.toml --dry-run` shows the app as
changed. If the new count should stay, put it in the file. A scale and a
`relish set env` at the same moment both land; a scale that an apply beats
to the write changes nothing and fails with status 409, as
[`set env`](#changing-env-without-editing-the-file) does, so run it again.

```sh
relish scale web --replicas 3
relish scale web --replicas 2 --current-replicas 3   # only if nobody changed it since you looked
```

A few things have no count to set, and `relish scale` refuses them:

- **Zero.** An app runs at least 1 replica; `relish stop web` takes it to
  zero and keeps its count for the next start. Scaling a stopped app starts
  it again with the new count.
- **An autoscaled app.** The autoscaler owns the count; change `min` and
  `max` under `[app.web.autoscale]` instead.
- **A daemon set** (`replicas = "*"`), which runs one replica on every node.
- **An app GitOps manages**, unless you pass `--force`. The next sync puts
  back the repository's count, so change the repository instead.

A scale needs a `deployer` token with the `scale` permission on the app, the
same as `relish stop`, and an agent's lease on the app refuses it, naming the
holder, unless you pass `--break-lease`. It's audited as `app.scaled`, with
the old and new counts. In the terminal UI (`relish tui`), the app's
Instances tab does the same with `+` and `-`, after asking
`Scale web from 2 to 3? Applying its file again puts back the file's count. [y/N]`.
A standalone node has no cluster state to change, so there you edit
`replicas` and apply. An app in a `relish test` namespace (`rbtest-*`)
changes only through an apply that carries the test's lease, so a scale or
`relish set env` there is refused at once with 409.

### Changing env without editing the file

Say `web`'s connection pool is too small, and the fix is `POOL_SIZE=12`
instead of `5`. You could edit the file and apply it again. `relish set env`
does it in one command:

```sh
relish set env web POOL_SIZE=12
relish set env web POOL_SIZE=12 REGION=eu --unset DEBUG
relish set env web --unset DEBUG --namespace shop
```

```text
$ relish set env web POOL_SIZE=12 --unset DEBUG
set POOL_SIZE; unset DEBUG on web in default; a rolling deploy starts its instances with the new env (`relish history web` shows it)
applying the app's file again puts back the file's env
```

It's a deploy like any other, not a side door. The leader takes the spec it
holds for `web`, makes the change to its `env`, and applies the result
through the same path as `relish apply`: validation, policies, owners,
agent leases, the audit record and a [rolling deploy](#rolling-deploys).
Because the leader reads and writes the spec in one request, the change
lands on the spec the cluster has now, not on a copy someone fetched a
minute ago. Two changes at once, two `relish set env` calls or a
`set env` and a `relish scale`, take turns on the leader, so both land.
If an apply or a GitOps sync changes the app in the moment between the
leader's read and its write, nothing is written, and the command fails
with `app web changed while this change was being made: another write
committed first, and nothing was written; run it again` (status 409).
Running it again makes the change on the app as it is now. The rest of
the spec stays as it was, and the image stays the digest it was bound to. As with a scale, the file wins in the end: apply it
again and its env comes back, and until you do, `relish apply app.toml
--dry-run` shows the app as changed. If the new value should stay, put it
in the file.

`KEY=VALUE` splits at the first `=`, so `URL=postgres://db?sslmode=require`
works as you'd expect. A later pair for the same key wins. Unsetting a key
the app doesn't have succeeds and changes nothing, so running the command
again after a lost answer is safe. `relish set env` refuses a key you both
set and unset, a key that's empty, longer than 256 bytes or holds `=`, a
value longer than 128 KiB or holding a NUL byte, more than 100 keys at once,
the placeholder `[redacted]` as a value (a spec read shows it in place of a
secret; sending it back would overwrite the secret), and an app GitOps
manages unless you pass `--force`.

Secrets need a little care. A value typed on the command line shows in the
process list and your shell history, so encrypt it first and pass the
ciphertext, which stays encrypted in the cluster until an instance starts:

```sh
relish secret encrypt --pubkey "$(relish secret pubkey)" --value-file pw.txt
relish set env web DB_PASSWORD='ENC[AGE:...]'
```

Whatever you pass, `relish set env` never prints a value: its output, its
`-o json` answer (`app`, `namespace`, `set` and `unset` as lists of keys,
and `forced`) and its audit record name the keys only. It needs a `deployer`
token with the `deploy` permission on the app, since new env means new
instances. An app that runs on the host (`exec`, `script`, a host path or a
runtime knob) needs `host-exec` too, as applying it does: its env reaches a
host process, where `LD_PRELOAD` alone runs code. An agent token is refused,
as it is for `apply`, and the refusal names the command it can run instead,
`relish agent propose set-env web KEY=VALUE --namespace shop --reason WHY`,
which you then approve with `relish proposal approve`. An agent's lease on the app
refuses the change unless you pass `--break-lease`, and policies judge the
changed spec as they judge an apply. It's audited as `app.env_changed`, with `env_set` and
`env_unset` listing the keys, so `relish audit` and `relish timeline --app
web` show who changed what. A standalone node has no cluster state to
change, so there you edit `env` and apply.

A delete followed straight away by an apply of the same file may not restart
anything. A node that hasn't acted on the delete yet sees the app come back
with the spec it's already running, and keeps the instances it has, with
the same process IDs. That's deliberate: the app ends up as the file says,
without a pointless restart. Images bind to a digest at apply ([Tags bind to
digests at apply](11_images-and-volumes.md#tags-bind-to-digests-at-apply)),
so a tag that has moved gives a new spec and new instances. What a kept
instance won't pick up is anything outside the spec:

- **A mutable image the apply didn't re-resolve.** If the registry doesn't
  answer, the apply binds the pull-through cache's copy of the tag, which may
  be the one already running. Push under a new tag, or pin `name@sha256:…`,
  when you need new bytes.
- **A host binary or script** that an `exec` or `script` app runs, replaced on
  disk. The kept process still runs the old one.
- **State the process holds in memory**, such as a cache or a connection pool.

When you need fresh processes, wait until `relish apps web` shows none of the
app's instances before you apply again.

Commands that take an app name also take `--namespace` (default `default`).

## Instance names

Every replica gets a name you'll see in `apps NAME`, `inspect`, logs and metrics:
`default__web-0`, `default__web-1`, and so on, namespace first. The number is
the replica's ordinal, and the leader hands them out across the whole cluster,
so three replicas on three nodes are `-0`, `-1` and `-2` and no two share a
name. A replica keeps its ordinal for as long as it lives. If its node dies,
the replacement on another node takes the same name. Scaling up adds the
lowest free ordinals. Scaling down keeps the replicas that are healthy and
retires the rest, highest ordinal first: with every replica healthy that's
simply the highest ordinals, but an unhealthy `-0` goes before a healthy
`-2`. A daemon set's replica keeps its number while its node stays eligible.

A rolling or blue-green deploy names the new instances after their generation
and keeps the ordinal: `default__web-1` becomes `default__web-g1-1`. A
standalone node with no cluster numbers its replicas from 0.

## Many files

`relish apply` takes one file (or, with `-f`, a Kubernetes manifest or an
`https://` URL). For a tree of configs, compile it first:

```sh
relish compile config/ > all.toml   # merge, apply _defaults.toml, derive namespaces
relish diff old.toml all.toml       # structural diff between two configs
relish fmt all.toml --check         # canonical ordering, comments kept; drop --check to rewrite
relish apply all.toml
```

`compile` walks the directory recursively. Each subdirectory's name becomes
the namespace of the apps inside it, and a `_defaults.toml` fills in fields its
apps leave unset. `diff` compares files, not the live cluster; `apply --dry-run`
compares complete desired specifications, including replicas, environment,
resources, namespace quotas and permissions. Namespace-qualified workloads have
separate identities. Incomplete live evidence is shown as `?` (`unknown` in JSON),
never as unchanged. With no reachable agent, the output states that creates are
an offline assumption; JSON includes `comparison_available: false`. If a live
agent answers but cannot supply the comparison, the command fails.

A compiled manifest currently keys apps, jobs and builds by bare name. If two
resources of the same kind have the same name in different namespaces,
compilation fails rather than dropping one. Apply those manifests separately
or give their resources distinct names. Duplicate definitions in one namespace
use the later file in sorted order and produce a warning.

GitOps resolves its watched tree with these same defaults and directory rules.
The configured watch directory is the root; only directories below it contribute
namespaces, and defaults outside that root are not inherited. GitOps refuses
duplicate resource definitions, while `relish compile` warns about overrides
within one namespace. Parse, read and namespace-identity errors refuse the whole
tree in both paths.

## Templates

Five teams each want a Postgres, and each copy of the app drifts a little
from the others. A template is one shape with typed parameters, and a
`[use.*]` table stamps it out:

```toml
[template.postgres]
params = { name = "string", size = "string", replicas = { type = "int", default = 1 } }
body = """
[app.${name}]
image = "postgres:17"
replicas = ${replicas}
[[app.${name}.volumes]]
path = "/var/lib/postgresql/data"
size = "${size}"
"""

[use.orders-db]
template = "postgres"
name = "orders-db"
size = "50Gi"
```

The body is ordinary `[app.*]` and `[job.*]` TOML. `${name}` is replaced by
the parameter's value, and that's all a template can do: there are no
conditionals, loops or functions. A parameter is a `string`, an `int` or a
`bool`; one with a `default` is optional, and one without is required. A
`use` may expand to at most 4 MiB of TOML, and all the uses in one file to
16 MiB together; past that the apply is refused, naming the use.

Templates expand when the config is read, before anything else sees it.
`relish apply`, `apply --dry-run`, `lint`, `diff` and `compile` all work on
the expanded apps, and so does GitOps. The cluster never stores a template.
It stores the apps, each with a `provenance` naming the template and the
`use` that made it, and `apply --dry-run` shows it:

```text
  + app.orders-db
      image     postgres:17
      replicas  1
      from      use.orders-db (template postgres)
```

Policies judge the expanded apps like any others, and can match on where
they came from with `app.provenance.template` or `app.provenance.use`
(`job.provenance` for a job). Treat it as a label, not a credential: anyone
who can apply can declare a template of any name, or write `provenance` on
an app by hand, so a policy should never exempt an app because of it. Use it
to aim a rule at template-made apps (`a database needs a standby`), not to
let them off one. A body may declare an `owner`, and the same
owner rules apply as to an app you wrote by hand. A
directory's `_defaults.toml` and namespace apply to the apps a `use` in it
makes, wherever the template lives. In a tree, a template in one file serves
a `use` in any other.

Where a placeholder sits matters. Inside a quoted string, the value is
escaped, so it can hold quotes, backslashes or newlines and still be one
string. Outside quotes, as in `[app.${name}]`, a string must be a plain key
of letters, digits, `-` and `_`, and integers and booleans go in as they
are. Inside a single-quoted string a value can't hold a `'` or a newline.
Placeholders in comments are left alone. Write `$${` for a literal `${`,
such as a shell variable in a command.

These are refused, with the `use` and template named:

- a `use` of a template nobody declared, a parameter the template doesn't
  have, a required one left out, or a value of the wrong type;
- a placeholder that names no parameter, even in a template nobody uses;
- an expanded app or job whose name a declared one, or another `use`,
  already has (also across files, where `compile` would otherwise let the
  later file win);
- a body with anything but apps and jobs in it, including another template
  or `use`: templates don't nest;
- a template declared in two files.

Templates come from your files or your GitOps repository; there's no
registry. `examples/templates/container-postgres.toml` is a complete one.

## Rolling deploys

Apply a changed app and Bun replaces its instances one at a time, waiting for
each new one to pass its health check. `relish deploy app.toml` makes the
same request and reports it as a deploy.

In a cluster the leader coordinates the rollout, and `max_surge` and
`max_unavailable` count the whole app's instances, across every node
([#1776](https://github.com/reliaburger/reliaburger/issues/1776)). The leader
grants nodes a step each, in node-id order, while the budget lasts: a node
with its step rolls its share of the replicas, and the others keep the
previous version until their turn. With the defaults (`max_surge = 1`,
`max_unavailable = 0`) that's one extra instance at a time across the
cluster; `max_surge = 3` lets three nodes with one replica each roll at once.
Each node still rolls its own share with the app's `[deploy]` table, so a
node gets its step only when that table's numbers for its share fit in
what's left of the budget. Replicas already down count against
`max_unavailable`, so a rollout never takes the app further below its
budget than failures already have; a blue-green node, which stands its whole
share up at once, rolls alone if that's more than `max_surge`. A brand-new
app, a node getting its first replica and a change to `replicas` alone don't
wait.

The leader keeps the rollout (its steps and the budget they spend) in the
council, so a new leader carries on with the same rollout rather than
starting it again or spending the budget twice. Apply a newer spec while a
rollout is still going and it supersedes it: a node in the middle of its
step finishes what it's doing and rolls on to the newest spec in the same
step (a node whose deploy halted gets the newest spec too), and the
rollout's history says it was superseded. Applying the previous spec again
(or `relish rollback`) mid-rollout is a rollout too, with the same budget,
not a jump of every node at once.

```toml
[app.web]
image = "nginx:alpine"

[app.web.deploy]
strategy = "rolling"      # or "blue-green"
max_surge = 1             # default 1
max_unavailable = 0       # default 0
health_timeout = "60s"    # default: a written startup_timeout; 300s with a port and no [health]; else 60s
drain_timeout = "30s"     # default 30s
auto_rollback = true      # default true
# max_failed_probes = 10  # default: not set, wait out health_timeout
```

A changed `cpu` or `memory` request rolls in place too, on every node that
still has room for it once the old instance's share is counted as freed. A
replica whose node no longer has room moves to one that does. A changed
`placement.required` moves the replicas on nodes that no longer match and
leaves the rest where they are. An app with a managed volume stays with its
data instead: `relish wtf` says which node no longer matches, and `relish move`
takes the app and its volume to one that does ([volumes stay on their
node](11_images-and-volumes.md#volumes)).

An app with a managed volume always rolls stop-first: Bun stops the old
instance before it starts the new one, whatever `strategy` and `max_surge`
say, because both would write the same volume directory. Expect a moment
of unavailability on every redeploy of such an app. Host-path volumes don't
change the rollout.

A host app (`exec` or `script`) with a `port` rolls stop-first too. It runs
on the node itself and listens on that port there, so a new instance started
beside the old one couldn't bind it. An image app has its own address, and
keeps the `[deploy]` table it asks for.

```sh
relish history web               # what shipped when, on every node
relish rollback web              # back to the previous version
relish cancel-deploy <OPERATION_ID>
```

`relish history` asks every node, because each records its own rollout: you
get one row per node per deploy, with a NODE column. A node that doesn't answer
prints `warning: history incomplete: …` on stderr.

In a cluster it then lists the app's rollouts from the council: the last ten
that ended and the one in flight, each with its kind (`deploy` or
`rollback`), version, outcome (`completed`, `superseded`, `failed` or `in
flight`) and budget. An ended rollout says how many steps it took on how many
nodes; the one in flight lists its steps: the node, the version it rolls to,
what it spends of the budget, and when the leader granted it and saw it
finish. `-o json` prints them as `history`, `rollouts` (the ended ones) and
`in_flight`. The leader also
records every rollout's start, each step and the end as `deploy` events, so
`relish events --app web` shows a rollout as it happens.

A node that has left the cluster in the middle of its step keeps it, and
with it its part of the budget: it may have been half-way through, and
the rest of the rollout waits. If the app's replicas can move, they move once
the node has been gone for the lapse grace, and the step ends. If they
can't (a managed volume on that node, or no room elsewhere), `relish
history`, `relish wtf` and `relish agent context` name the node: bring it
back, or retire it with `relish decommission-node NODE --workloads-stopped
--reason WHY` so its replicas move
([#3082](https://github.com/reliaburger/reliaburger/issues/3082)). And a
rollout of an app that has no node placed (scaled to zero, or nowhere to go)
stays in flight until the app has nodes again, which then start the version
as a first placement.

Each node keeps its last 50 deploys per app.

In a cluster, `relish rollback` takes its target from the council, which keeps
the last ten versions of each app that rolled out healthy on every node, so it
works from whichever node you ask and after every node has restarted. A
follower sends the rollback on to the leader, which picks the target from its
own state, so a deploy that has just committed counts even on a node that
hasn't caught up with it yet. The
previous version is the newest one there that differs from what the app runs
now. Without one (a single node, or an app that never finished a rollout) it
falls back to the cluster-wide history. A rollback changes the version and
keeps the scale: an app running three replicas still runs three, and a deploy
that only changed `replicas` isn't a version to roll back to.

A new instance that doesn't become ready within `health_timeout` fails the
deploy. Leave `health_timeout` out and the deploy waits 60 seconds, or as long
as the check needs to pass once (`initial_delay`, `threshold_healthy`
intervals and a `timeout`) if that's longer. An app that writes
`[health] startup_timeout` gets that instead, so a database with
`startup_timeout = 600` isn't rolled back at one minute. An app with a `port`
and no `[health]` waits up to the implicit check's 300 seconds for its port to
accept, so a JVM or a model server that opens its port after a couple of
minutes deploys as it did before 0.4.0. `relish apply` refuses
a `health_timeout` too short for the check to pass `threshold_healthy` times
from `initial_delay` (the deploy probes every half second, or every interval
for exec): every deploy would roll back before its check could pass. A
blue-green deploy waits the same way for every green instance before it
switches. `relish apply --wait` without `--timeout` waits at least as long as
the slowest app's rollout may take (each replica's wait and drain, one at a
time, and a minute), so it doesn't give up while a rollout is still going. With `auto_rollback` (the default) the node puts the previous version
back without ever running fewer replicas than it started with: if old
instances had already retired, it restarts them on the previous spec first and
only then stops the new ones. If even the previous spec won't start, it keeps
the healthy new instances serving and reports the rollout halted. With
`auto_rollback = false` the deploy stops where it failed, both versions
running. Each instance keeps the version it was started with: an old one that
crashes or fails its health check restarts on the old version, and the next
deploy rolls it, even when the two versions differ only in their environment,
resources or command.

#### A new version that exits

A slow starter is alive with its port still closed, and it gets the whole
`health_timeout`. A new version whose process exits can't become ready, so the
deploy doesn't wait: it fails within a second of the exit, clean or not, and
`auto_rollback` decides what happens next. The reason says so wherever a
failed rollout shows, in `relish apply --wait`, `relish apps` and `relish
wtf`:

```text
RolloutFailed on node-1: default__web-g2-0 exited with code 1 before it was ready, rolling back; rolled back — old instances preserved
```

That covers every kind of check, the implicit TCP one included. One exit is
enough, so a new version that exits while it waits for a dependency rolls
back: have it retry inside the process, or [wait in an init
container](#init-containers).

Passing its check isn't the end of it. Until the rollout finishes, nothing
restarts a new instance, so one that exits seconds after it was ready stays
down. The deploy fails then too, and no further old instance is stopped:

```text
RolloutFailed on node-1: default__web-g2-0 exited with code 1 after it was ready, before its rollout finished, rolling back; rolled back — 1 instance(s) restarted on the previous spec beside 1 old instance(s)
```

Old instances that had already stopped start again on the old version. So an
app that exits once on purpose just after starting, to reload its
configuration say, fails its deploy. Only the app's own process counts: init
containers end before it starts, and a sidecar has its own restarts. Once the
rollout has finished, an exit restarts the instance like any other.

An old instance that's already draining when the new one exits finishes
stopping first, and isn't put back into routing. What that costs depends on
what else serves:

- **Rolling, several replicas**: one old instance fewer until it's back, or
  more if `max_unavailable` is above 1. The others keep serving.
- **Rolling, one replica**: nothing serves until the old instance has drained
  and stopped and the old version has started and passed its health check.
  The drain lasts until its last request ends, `drain_timeout` at most (30 s
  by default). A process that ignores its stop signal then adds its stop
  grace, which is `drain_timeout` again unless the app sets its own.
- **Blue-green**: the same gap, whatever the number of replicas, if every new
  instance exits just after the switch, because all the old ones on that node
  drain together. They then come back one at a time (`max_surge`), each after
  its health check. Above 16 replicas on a node they drain 16 at a time, so
  count the drain and the stop once for each 16.

With the defaults that's up to 30 s, or 60 s if the old process ignores its
signal, plus the time the old version takes to start.

> **Changed in 0.4.3.** In 0.4.0 to 0.4.2 a deploy waited out its
> `health_timeout` (five minutes for an app with a `port` and no `[health]`)
> for a new instance that had already exited, and then blamed its health
> check.

#### Giving up on a new version early

A new version with a wrong health path fails every probe, and the deploy
still waits its whole `health_timeout` before it rolls back. It has to: a
slow starter's first probes fail in the same way, and only you know which of
the two your app is. If it starts fast, say how many failed probes in a row
are enough:

```toml
[app.web]
image = "nginx:alpine"
port = 80

[app.web.health]
path = "/"

[app.web.deploy]
max_failed_probes = 10
```

The deploy probes a new HTTP, HTTPS or TCP instance twice a second, so 10 is
about five seconds. An `exec` check runs once an `interval`. Counting starts
with the first probe, after `initial_delay`, and a probe that passes starts
it again. The deploy then fails as it would at `health_timeout`, and `auto_rollback` decides what
happens next. Pick a number well above what your slowest start needs: too
low, and a busy node rolls back a good version.

It's off unless you set it, and it covers the new instances of a rolling or
blue-green deploy. An app's first instances have no version to go back to,
so they keep their `startup_timeout`. Instances a rollback brings back get
the whole `health_timeout`. An app with nothing to probe ignores it. Like every `[deploy]` field, it
can go in [`_defaults.toml`](#many-files).

Neither importer sets it. Kubernetes' nearest setting is
`progressDeadlineSeconds`, a time, not a count of probes, and `relish import`
points you at `health_timeout` for it. Compose's `update_config` watches for
failed tasks for a while after each update (`monitor`,
`max_failure_ratio`), and a Compose `healthcheck`'s `retries` becomes the
running app's `threshold_unhealthy`.

Replicas that never became healthy (a first start that failed, or a version
whose check never passed) have nothing to keep serving, so a deploy over them
doesn't roll. Each node stops them first and starts the new ones in the room
they leave, so it never needs room for both. Nothing is rolled back if the new
ones fail too. When the deploy was a retry of the version those replicas ran,
which is how the cluster retries a first deploy, the app isn't marked
`RolloutFailed` either. A new version that fails there is marked, as any
failed rollout is.

Two kinds of replica never count as never healthy, so a deploy rolls over
them as usual. An app with no health check is healthy as soon as it runs,
even one that then crash-loops. And a replica on its first attempt, still
inside its `startup_timeout`, may yet pass its check. Once it has restarted
or been given up, it counts. A replica that was healthy once is rolled over
too, even if it has failed since. After a `bun` restart a replica with a
health check has to pass it again before it counts as having been healthy.

In a cluster a failed rollout also marks the app `RolloutFailed`. The leader
keeps the desired spec as you applied it but stops handing it to nodes: the
nodes that already run it keep it, the rest stay on the previous version, and
nothing retries it. A node that loses its replicas while the app is marked,
to a restart or a power cut, starts them again on the previous version.
`relish apps web` prints the node and the reason under
its instances (`relish apps` gives the same reason, shorter, under the app's
row):

```text
web (namespace default) RolloutFailed on node-2: default__web-g3-0 failed its health check; apply a different spec or roll back
```

`relish wtf` reports it as a warning. Applying the same spec again (a GitOps
re-sync, say) doesn't clear it, since it would only fail the same way, and
`relish apply` says so:

```text
warning: app 'web' in namespace 'default' is RolloutFailed on node-2 (default__web-g3-0 failed its health check); the same spec again isn't retried. Change the spec, or run relish rollback
```

Any change to the spec clears the mark and starts a new rollout: a fixed image,
`relish rollback web`, or even just a different `replicas`. A scale change
rolls the same version out again, so if it's still broken it fails again and
is marked again.

The node reports the failure to the leader with the cluster's service token.
A plaintext development cluster with no master key has no service token, and
until its first API token exists nobody holds a credential at all, so there
the leader takes the report without one. It takes it only for a node the app
is placed on. A first API token would end that, and the nodes' placement polls
and failure reports would get 401 from then on, so on such a cluster
`relish token create` refuses:

```text
error: API error (status 409): refusing to create the first API token: this plaintext cluster has no master key, so its nodes have no service token, and once a token exists the API answers their calls (placement polls, rollout reports) with 401. Set [security] master_key_path to the same key on every node, restart them, then create the token
```

Set `[security] master_key_path` on every node, restart them, and create the
token again. If `bun` logs `the leader refused the rollout failure of
default/web` with a 401 or 403 anyway (a node started without the key the
others have, say), give that node the same `master_key_path`.

`cancel-deploy` takes the operation id that `apply` prints and waits for the
in-flight step to finish. It works on a single node only: a cluster `apply`
returns once the council has recorded the spec, and prints no operation id,
because each node runs its own deploy later. `examples/phase-1/proc-restarts.toml`
shows the health checker restarting an app that goes unhealthy.

To watch all of this happen, run the rollout demo from a checkout. It starts a
one-node cluster on the process runtime, applies
`examples/phase-1/proc-rollout.toml` as v1, rolls it to v2, rolls it back, then
applies a v3 that fails its health check and shows it rolled back and marked
`RolloutFailed`. Every step checks what the app really serves:

```sh
scripts/demo/rollout.sh
```

With `DEMO_PLAINTEXT=1` in its environment the demo runs the same steps on a
plaintext cluster with no master key and no token, and checks the node stops
retrying v3 once it's marked.

The demo measures what it costs as it goes. Before each step it prints Bun's
latest memory and CPU, and its workloads', on one line, and it ends with each
measure's average and peak:

```text
    resources: bun 109.5 MiB, 66.7 % CPU · 2 workloads 23.8 MiB, 1.0 % CPU

==> Resource use: 25 samples over 24 s on demo-node
                     average           peak
  bun CPU               70.4 %         94.6 %
  bun memory           109.7 MiB      117.3 MiB
  ...
```

CPU is a percentage of one core. The numbers come from the operating system
(`/proc` on Linux, `ps` on macOS), sampled once a second, and anything it
can't measure is left out rather than guessed: network traffic isn't
measured, because a one-node demo talks to itself over loopback. Workloads
are everything Bun started: each app, the owner process that keeps it
running, and a GitOps sync's `git`. Those numbers are from a debug build on a
busy laptop, which is what the demo builds by default. For numbers you'd
quote, point `BUN` at a release build (`cargo build --release --bin bun`). Set
`DEMO_RESOURCES_OUT` to a directory to keep the samples as `resources.csv`,
with `cpu.svg` and `memory.svg` charts that mark each step on the time axis,
or `DEMO_RESOURCES=0` to turn the measuring off. Every demo in
`scripts/demo/` does the same, and so does the [five-minute
tour](08_five-minute-tour.md)'s script.

`examples/phase-1/container-rollout.toml` is the same story with real
containers and `strategy = "blue-green"`, for a cluster with runc.

`relish lint` and `apply` refuse a `[deploy]` table they can't honour: a
`strategy` other than `rolling` or `blue-green`, and a `drain_timeout` or
`health_timeout` that isn't a whole number of seconds, minutes or hours
(`"90s"`, `"5m"`, `"1h"`; not `"1m30s"` or `"500ms"`). `health_timeout` is
at most a day (`"24h"`) and `drain_timeout` at most an hour (`"1h"`).
`max_failed_probes` is at least 1.

## Stopping gracefully

Every stop goes the same way: Bun takes the instance out of routing, lets
in-flight requests drain, sends SIGTERM, waits, and kills it if it's still
running. Plenty of programs want something else. A dev server may only stop
cleanly on Ctrl-C, nginx finishes its requests on SIGQUIT, and a queue worker
may need a minute to hand back its jobs. An app says so with four fields:

```toml
[app.worker]
image = "registry.example.com/worker:2.1"
stop_signal = "SIGQUIT"     # default SIGTERM
stop_grace = "2m"           # time to exit after the signal, 1s to 1h
pre_stop = ["/app/bin/worker", "hand-back-jobs"]
pre_stop_timeout = "20s"    # default 30s
```

A stop then runs four steps, each with its own limit:

1. `pre_stop`, inside the instance, the way `relish exec` runs a command.
   It gets `pre_stop_timeout`. If it fails, can't start or runs over, Bun
   logs why and carries on: a broken hook never keeps an instance alive.
   An instance that has already stopped doesn't run it again: a stop the
   leader retries, or the node's shutdown before a reboot, finds the
   instance stopped and only confirms it with the runtime.
2. `stop_signal`, sent to the workload's main process, its PID 1. A host
   (`exec` or `script`) workload gets it on its whole process group, and
   starts with every signal a stop can send at its default action, even
   when Bun itself was started ignoring one (with `nohup`, or with `&` from
   a script). In a container, PID 1 has to pass it on to any children it
   wants stopped cleanly, as under Docker or Kubernetes.
3. `stop_grace`, while Bun waits for the instance to exit.
4. SIGKILL, if it's still running.

An image can ask for its own signal too, with `STOPSIGNAL` in its
Dockerfile; the official nginx image asks for SIGQUIT. When the app sets no
`stop_signal`, a container gets its image's, as under Docker and Kubernetes,
and SIGTERM only when the image doesn't say. The image's signal may be a name
or a Linux number (`3` is SIGQUIT). One Reliaburger can't send, such as
systemd's `SIGRTMIN+3`, doesn't stop the app from starting: Bun logs it and
the stop sends SIGTERM, so set `stop_signal` if that's wrong for your app.
Host (`exec` or `script`) workloads have no image, so theirs is always
`stop_signal` or SIGTERM.

A bash script that traps SIGINT can miss it. bash, which is `/bin/sh` on
macOS, forgets a SIGINT that arrives just as a foreground command ends, and
the stop then waits out the whole `stop_grace` before it kills the script.
It's rare, but if your script decides how it stops, trap SIGTERM (the
default `stop_signal`) instead: bash gives only SIGINT this treatment.

The grace counts from when Bun first asks for the signal. On the process
runtime, a process owner stalled by a long disk flush can miss its 2 s
request timeout; Bun then asks again until the grace runs out. The owner may
have sent the signal before it stalled, so a workload can get its
`stop_signal` twice. If a second one means "exit now" to your app, give it a
`stop_grace` long enough to finish on the first.

Without `stop_grace`, a deploy gives each old instance its `drain_timeout`,
and any other stop (`relish stop`, or the leader moving a replica off a node)
gives it 10 s, as before. When Bun itself shuts down (`systemctl stop`, or
the OS rollout rebooting the node) it stops every instance on the node the
same way, all at once, but within 20 s in total: the systemd units give Bun
30 s before they kill it. Whatever hasn't exited by then gets SIGKILL. A
database with a managed volume meets this on every rolling OS update, which
can't move it off its node first, so make sure it can stop cleanly in well
under 20 s.

The longest a stop can now take is `pre_stop_timeout` plus `stop_grace` plus
a few seconds for the runtime, and then each sidecar's own stop, with its
own `pre_stop_timeout` and `stop_grace` (see [Sidecars](#sidecars)). When the
leader moves a replica off a node, the placement loop waits that long for the
retirement: its deadline grows by the whole `pre_stop_timeout`, by however
much `stop_grace` exceeds the node's 10 s, and by a stop for each sidecar.
Two limits still cap the hooks: Bun's own shutdown, which shares 20 s across
the node as above, and an hour for any one step.

`relish lint` and `apply` refuse a signal outside that list (`SIGKILL`
included, since that's what the grace ends in, and numbers, which differ
between Linux and macOS), a grace or bound of zero or over an hour, a
`pre_stop_timeout` without a `pre_stop`, and a `pre_stop` whose first word is
empty, on an app or a sidecar. On an `exec` or `script` app `pre_stop` runs on the host, so it must
start with an absolute path that the node's `[process_workloads]
allowed_binaries` names, like the app's own binary.

## Jobs and cron

```toml
[job.migrate]
image = "ghcr.io/example/api:1.4.2"
command = ["./migrate", "up"]
run_before = ["app.api"]  # finish before the api starts

[app.api]
image = "ghcr.io/example/api:1.4.2"

[job.report]
image = "ghcr.io/example/report:2"
schedule = "0 3 * * *"    # cron, UTC
```

A `run_before` migration must name an app in the same manifest and effective
namespace. The example's migration needs an `[app.api]` declaration too. Apply
migrations and their dependent apps together. Cluster apply waits for a
positively observed, durably recorded zero exit before publishing the new app
revision. A failed migration leaves the old revision in place and does not
retry automatically. A corrected apply can start a new generation after a
known failure is settled.

The apply is a durable deployment operation. If the client disconnects or the
leader changes, the new leader resumes it from the same runs. Cancellation is
checked after the migration settles and immediately before the new revision is
published; a publication already submitted to Raft may still commit. A write
timeout returns uncertainty rather than a refusal, and never authorises an
automatic rerun.

Applying a job file again, with no other version of its jobs applied in
between, is a retry: it names the same operation and runs nothing new, so a
client that timed out can safely send it again. Applying an earlier file after
a later one (A, then B, then A again) is a new deployment: A's jobs run again
and their definitions come back.

The cron example works on a cluster as well as a standalone node. Once the
apply publishes its apps, the leader registers each schedule as a durable
definition and claims every matching UTC minute itself, so a leader change
neither loses nor repeats an occurrence. An app or job whose name an unsettled
deployment still owns is refused until that deployment settles, and apply
refuses an overlapping app or job while an earlier run of it still has an
uncertain outcome. Leadership changes or recovery preserve that fence, and
nothing replays an uncertain migration on its own: after checking its side
effects, acknowledge it with `relish batch replay` (see [batch
jobs](14_batch-jobs.md)).

A failed ordinary job gets four attempts in all, unless it sets `max_attempts`.
A job whose exit Bun couldn't observe (say, the node crashed) is `unknown`, and
nothing reruns it automatically, because it may already have done its work.
Cron skips that job's occurrences until the outcome is settled. Check what the
job did, then acknowledge the exact grant the status shows:

```sh
relish --output json batch-status 42
relish batch replay 42 --node worker-2 --grant-digest DIGEST --acknowledge-side-effects
```

`relish apply jobs.toml --rerun-jobs` is a different thing: it starts a fresh
apply operation, so jobs that already succeeded run again. It doesn't clear an
unknown outcome; while one remains, the cluster refuses the new run with
"acknowledge replay before another admission".

Cron doesn't catch up: firings missed while the cluster had no leader are
skipped. The policy fields (`max_attempts`, `task_timeout_secs`, `overlap` and
`replay_unknown`) and the cron dialect are in [Batch jobs](14_batch-jobs.md).

## Task arrays

When the same program needs to run thousands or millions of times, submit one
template and a count, with `{index}` wherever the task's number goes.

```sh
relish run --batch render --count 100000 --image renderer:v1 --cpu 250m-500m --memory 256Mi-512Mi -- /renderer --frame {index}
relish batch watch 12
relish batch results 12 --failed --limit 20
relish batch logs 12 --index 4071
relish batch cancel 12
```

Use the ID returned by submission. Each task has its own retry, timeout and
stable identity. Applications and actual batch attempts share CPU and memory
requests; a queued chunk does not consume its full task count's resources.
Image tasks use rootful Linux isolation and runtime limits. Host tasks require
an allowlisted binary, disabled mount isolation and the owned process runtime;
that backend refuses explicit resource limits it cannot enforce.

Mixed-profile manifests, rates, duration distributions, indexed pages,
retention and at-least-once effects are covered in `relish manual batch`.
Only failed tasks retain bounded output. Detail stays on workers and can be
lost with a worker's disk; accepted aggregate counts remain replicated.

## More shapes

- Jobs: `examples/phase-1/proc-job-success.toml`,
  `proc-job-failure.toml` (watch the retries)
- Init containers: `examples/phase-1/proc-init-container.toml`
- Volumes (managed + host path): `examples/phase-1/container-volumes.toml`
  (volumes need a container runtime)
- Several apps per file: `examples/phase-1/proc-multi-app.toml`
- Rolling deploys and rollback: `examples/phase-1/proc-rollout.toml`
  (`scripts/demo/rollout.sh` runs it), `container-rollout.toml` (blue-green)
- An encrypted secret: `examples/phase-1/container-secrets.toml`
- A migration that gates its app: `examples/phase-8/proc-run-before.toml`
- A host binary as an app: `examples/phase-8/proc-exec-app.toml`
- Batch scheduling: `relish batch examples/phase-8/container-batch-jobs.toml`,
  then `relish batch-status <ID> --wait`
  Batch jobs must be non-scheduled and have no `run_before` declarations. Use
  ordinary apply for cron schedules and jobs that gate apps in the same manifest.

Every job, whether it comes from `relish apply`, `relish batch` or a cron
schedule, runs through the same lifecycle: the leader records it as a run and
grants its tasks to nodes with room. Repeated batches may reuse a job name;
each submission gets its own run ID. Select `--instance run-ID` to read or
follow one run's logs; a follow goes to the node that holds the run's task.

Apps and jobs share each node's capacity. A node keeps one execution budget for
its CPU and memory requests: app replicas, running task attempts and reusable
executors all lease from it, and a queued task holds nothing until it starts.
Each node's state report carries what its task attempts and executors hold,
apart from its app requests, and the leader adds both together before it places
a replica. So a node that jobs have filled looks full, and the leader puts the
replica somewhere else. When every node is full of job work, the replica goes
where apps hold least, and that node's job work gives the room back as its
tasks finish, within about a minute. When job work can't free enough, the
node's agent reports the refusal, and the leader moves the replica to another
node instead of waiting there. A rolling or blue-green update waits the same
way for job work to give back the room for each new instance, for up to a
minute, before it rolls back. Running attempts are never stopped to make room
for an app.

Directory defaults support `image`, `memory`, `cpu`, `[env]` and `[deploy]`. Child directories override individual fields; environment and deployment tables merge by key, and explicit workload values win. Common fields apply to jobs too, while deployment strategies apply to apps. Unknown defaults keys fail compilation.
