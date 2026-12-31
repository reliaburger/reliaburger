# Plan: the health lifecycle — startup, readiness and restart

[#634](https://github.com/reliaburger/reliaburger/issues/634), part of
[0.4.0 "The front door"](https://github.com/reliaburger/reliaburger/milestone/13).
The roadmap's line for it: "TCP and exec health checks with startup,
readiness and restart told apart". Written on 6 December 2026, before 0.3.6
ships (around 15 December); the work starts after that.

The 0.4.x review of 19 November moved #634 forward from 0.7.0 and widened it
([review](../2026-11-19-review-0.4.x.md), gap 3): health checks are HTTP or
HTTPS only, so Redis and PostgreSQL can't pass one, and a slow model loading
its weights and a PostgreSQL replaying its log are the same problem. The
[LLM research](../2026-10-11-research-llm-workloads.md#070-llms) needs the same
thing for 0.7.0: minutes to start, readiness that means "answers a request",
and no kill while loading. This plan says what we build, what the defaults
are, what it touches, how we test it and in what order. The decisions are at
the end; nothing here is decided until the maintainer says so.

## What we have today

One `[health]` block per app (`HealthSpec` in `src/config/app.rs`):

```toml
[app.api]
image = "ghcr.io/example/api:1.4.2"
port = 8080

[app.api.health]
path = "/healthz"         # required
port = 8081               # default: the app's port
protocol = "http"         # or "https"; nothing else parses
interval = 10             # seconds (default 10)
timeout = 5               # seconds, at most interval (default 5, or the interval)
threshold_unhealthy = 3   # failures before Unhealthy (default 3)
threshold_healthy = 1     # passes before Running (default 1)
initial_delay = 0         # seconds before the first probe (default 0)
```

One probe result drives everything:

- **Startup.** A new instance sits in `HealthWait` until `threshold_healthy`
  passes take it to `Running`. If it fails `STARTUP_FAILURE_LIMIT` (60)
  probes in a row first, `evaluate_result` in `src/bun/health.rs` sends it to
  `Stopping`, cause `NeverHealthy`, and `maybe_restart` marks it `Failed`
  without restarting it (#1999). A crash during `HealthWait` is restarted
  with backoff by the state sweep.
- **Traffic.** `publish_instance_health` in
  `src/bun/agent/health_checks.rs` sets the instance's service-map backend
  `healthy` to `state == Running`. That one flag is what Onion's connect
  hook selects on, what the leader's endpoint catalogue reports as `Healthy`
  (`build_endpoint_catalog`, via `reported_state`), and what Wrapper routes
  by. Wrapper adds its own reachability probe (`GET /`, any answer passes),
  which says nothing about the app's health
  ([ingress design §3.3](../../design/ingress-wrapper.md#33-backend-health-tracking)).
- **Restart.** `threshold_unhealthy` failures take `Running` to `Unhealthy`.
  Once the withdrawal is published, `restart_published_unhealthy` restarts
  the instance through `maybe_restart` (backoff, `max_restarts`) and records
  `restart.health_failed`. So "stop sending traffic" and "kill it" happen in
  the same probe: readiness and liveness are one thing.
- **Deploys.** The deploy worker's `wait_instance_healthy` waits for the
  runtime's `Running`, then runs its own probe loop at up to 500 ms cadence
  until `threshold_healthy` passes, bounded by `[deploy] health_timeout`
  (default 60 s, at most a day). Blue-green waits the same way for the whole
  green set. `relish apply --wait` waits for the same signal.
- **No check.** An app without `[health]` goes `Starting → HealthWait →
  Running` at once and is routable the moment its process is up, before it
  listens.

The probes themselves already run off the agent loop: `run_health_checks`
spawns each one and the result comes back as a `DeployOp::HealthProbeResult`;
the next probe is scheduled when the result is processed. Publication waits
at most until the turn's deadline (#1100, #1255).

### Three things that are wrong with that

1. **Nothing but HTTP.** Redis, PostgreSQL, MySQL, an MQTT broker and most
   TCP services can't be checked. The Kubernetes importer drops
   `tcpSocket` and `exec` probes with a warning, and the Compose importer
   ([#2730](https://github.com/reliaburger/reliaburger/pull/2730)) drops any
   `healthcheck` that isn't `curl` or `wget` against a local URL, which rules
   out `pg_isready`, `redis-cli ping` and `mysqladmin ping`, the three most
   common.
2. **A slow request kills the app.** An app that's overloaded for 30 seconds
   fails its probe three times, is withdrawn and is restarted in the same
   moment. Restarting the overloaded replica moves its load to the others,
   which then fail too. This is the best-known way to turn a slow afternoon
   into an outage on Kubernetes, and we do it by default.
3. **The startup grace counts probes, not time.** The next probe is
   scheduled `interval` after the last one *finishes*, so the grace is
   60 × (interval + how long a probe takes). At the defaults that's about
   10 minutes when the port refuses at once, and 15 when the probe hangs to
   its 5 s timeout. At `interval = 2`, `timeout = 1` it's 3 minutes, which is
   what the laptop's process-runtime lane saw for a hanging startup probe.
   The manual says "about ten minutes". Nobody can tell from the config how
   long an app gets to start, and an app that needs 20 minutes can only get
   them by slowing every probe down.

## Kubernetes, and where we should differ

Kubernetes has three probes, each a full probe definition
([probes](https://kubernetes.io/docs/concepts/configuration/liveness-readiness-startup-probes/),
[configuring them](https://kubernetes.io/docs/tasks/configure-pod-container/configure-liveness-readiness-startup-probes/)):

| | Kubernetes | Proposed for Reliaburger |
|---|---|---|
| Startup | `startupProbe`; liveness and readiness don't run until it passes. Its budget is `failureThreshold × periodSeconds`; failure kills the container, which restarts by `restartPolicy` | `startup_timeout`, a duration. Failing probes during it neither withdraw nor restart; on expiry the instance is given up as today (decision 4) |
| Readiness | `readinessProbe`; removes the pod from Service endpoints. Without one, a pod is ready when its containers start | The check itself: `threshold_unhealthy` failures withdraw the instance from Onion, the catalogue and Wrapper, `threshold_healthy` passes put it back. Without a check, an app with a `port` gets a TCP readiness check on it (decision 6) |
| Liveness | `livenessProbe`; `failureThreshold` failures (default 3 × 10 s) kill the container. Without one, only a crash restarts | Derived from readiness: restart once the instance has been not ready for `restart_after` (decision 3). One check, so the app can't be killed by a probe that differs from what routes to it |
| Probe kinds | `httpGet`, `tcpSocket`, `exec`, `grpc` | `http`, `https` (today), `tcp`, `exec`. No gRPC: `exec` with `grpc_health_probe` covers it, and a built-in client is more code than it's worth now |
| Timeout default | 1 s | 5 s, cut to the interval (today) |
| Exec timeout | Not enforced at all before 1.20 (`ExecProbeTimeout`) | Enforced, and the probe's process is killed (work group 3) |

Where we should differ, and why:

- **One check, three decisions.** Most Kubernetes manifests point liveness
  and readiness at the same endpoint, and the ones that don't often get
  liveness wrong (a liveness probe that checks the database restarts every
  replica when the database blips). One check with three thresholds is what
  most people mean, and there's nothing to keep in step. Nomad does the same
  with [`check_restart`](https://developer.hashicorp.com/nomad/docs/job-specification/check_restart):
  one service check, plus a `limit` and a `grace` that turn it into a
  restart.
- **Restart late, withdraw early.** Withdrawing a backend is cheap and
  reversible; restarting one throws away its caches and its in-flight work,
  and under load it moves the load to the survivors. So the default restart
  waits a minute of continuous failure (decision 3).
- **Startup as a time, not a count.** `startup_timeout = 300` says what it
  means. Docker's `HEALTHCHECK --start-period`
  ([Dockerfile reference](https://docs.docker.com/reference/dockerfile/#healthcheck))
  and Compose's `start_period` are durations too, which makes both importers
  simpler.
- **An implicit readiness check.** Kubernetes routes to a pod with no
  readiness probe as soon as its container starts, and so do we. A TCP
  connect to the declared port costs almost nothing and removes the
  "connection refused for the first two seconds of every deploy" class of
  bug (decision 6).

## The model

Each instance goes through three phases. One probe definition feeds all of
them.

```
            start                 first pass                    restart_after
 Starting ─────────► starting ──────────────────► ready ◄──────► not ready ─────► restart
                        │       (threshold_healthy)      (thresholds)            (backoff, max_restarts)
                        │ startup_timeout runs out
                        ▼
                  given up (Failed, restart.never_healthy)
```

- **Starting.** From the moment the runtime says the process is up
  (`HealthWait` today). Probes run at `interval` after `initial_delay`.
  Failures are recorded but change nothing. `threshold_healthy` passes in a
  row end it: the instance becomes ready. If `startup_timeout` runs out
  first, it's given up as `NeverHealthy` is today. A crash is a crash: the
  state sweep restarts it with backoff, as #1999 made it.
- **Ready.** Routable. `threshold_unhealthy` failures in a row make it not
  ready.
- **Not ready.** Withdrawn from the service map, so Onion, the catalogue and
  Wrapper stop sending it new connections; its existing connections are left
  alone. `threshold_healthy` passes make it ready again, with no restart. If
  it stays not ready for `restart_after`, it's restarted through
  `maybe_restart` and records `restart.health_failed` with the probe's
  evidence, as today.

In the code this stays the `ContainerState` machine: `HealthWait` is
starting, `Running` is ready and `Unhealthy` is not ready. What changes:
`Unhealthy` no longer means "about to restart"; the instance records when it
became not ready, and the restart decision compares that with `now`. The
startup clock is the time the instance entered `HealthWait`, also an
`Instant`. Both are plain fields on `WorkloadInstance`, and
`evaluate_result` takes `now` the way `HealthChecker` already does, so the
tests stay deterministic without mocking time.

### Probe kinds

| Kind | How | Passes when | Cost |
|---|---|---|---|
| `http`, `https` | `GET` on the instance address, as today (`src/bun/probe.rs`) | a 2xx answer within `timeout` | one request on a shared pool |
| `tcp` | `TcpStream::connect` to the instance address and port, then close | the connection is accepted within `timeout` | one connect; a TCP port doesn't need to speak first |
| `exec` | `Grill::exec` with the instance's own user and environment, the way `pre_stop` hooks already run | exit status 0 within `timeout` | a process per probe: see below |

The instance address is `probe_host` today: the container's own IP on runc,
loopback on the process runtime.

### Config shape and defaults

A sketch of the recommended shape (decisions 1 to 6 can change any of it):

```toml
[app.db]
image = "postgres:17"
port = 5432

[app.db.health]
protocol = "exec"                  # "http" (default), "https", "tcp" or "exec"
command = ["pg_isready", "-q"]     # exec only
interval = 10                      # seconds (default 10; at least 5 for exec)
timeout = 5                        # seconds (default 5, or the interval)
startup_timeout = 600              # seconds to the first pass (default 300)
threshold_unhealthy = 3            # failures before traffic stops (default 3)
threshold_healthy = 1              # passes before traffic (re)starts (default 1)
restart_after = 60                 # seconds not ready before a restart (default 60)
restart = true                     # false: withdraw only, never restart on health
initial_delay = 0                  # seconds before the first probe (default 0)
```

```toml
[app.cache]
image = "redis:7"
port = 6379

[app.cache.health]
protocol = "tcp"                   # probes `port`, or the app's port
```

- Fields stay whole seconds, like the rest of `[health]`; `[deploy]`
  keeps its duration strings.
- `path` stays required for `http` and `https` and is refused for `tcp` and
  `exec`; `command` is required for `exec` and refused for the others. The
  error names the field and the protocol, as `deny_unknown_fields` errors do
  now.
- `startup_timeout` is at most a day, like `interval` and `initial_delay`,
  and must cover `initial_delay` plus one probe. `restart_after` is at most a
  day and at least one interval.
- The resolved config (`HealthCheckConfig`) becomes a `ProbeKind` enum with
  the data each kind needs (`Http { path, tls }`, `Tcp`, `Exec { command }`)
  plus the shared timings, so a `tcp` check can't carry a path by accident.

### What an existing app file means afterwards

No migration before 1.0, but the goal is that an app file written for 0.3.x
still does what its author meant.

| Today | After |
|---|---|
| `[health] path = "/healthz"` | The same probe. Traffic stops at the same moment. The restart comes `restart_after` (60 s) later instead of at once, and only if the probe is still failing (decision 3) |
| A startup that never passes | Given up after `startup_timeout` (300 s by default) rather than after 60 probes (10 to 15 minutes at the defaults); an app that needs longer says so (decision 4) |
| `initial_delay` | Unchanged: the delay before the first probe. The Kubernetes importer's advice to set it for a `startupProbe` is replaced by `startup_timeout` |
| `[deploy] health_timeout` | Unchanged when it's set. When it isn't, the deploy waits up to the app's `startup_timeout` instead of 60 s (decision 5) |
| No `[health]`, with a `port` | Routed once the port accepts a connection, not once the process starts (decision 6) |
| No `[health]`, no `port` | Unchanged: running means ready, and nothing routes to it anyway |

The desired state in Raft holds `HealthSpec`, and the reports carry health,
so the change bumps both `protocol` and `state` in `CURRENT`
(`src/compatibility.rs`). Every format change lands in one PR, so it bumps
once.

## Where readiness goes

Readiness is the service-map backend's `healthy` flag, so most consumers
follow without code of their own. The point is to check each one.

- **Onion.** The connect hook selects among backends with `healthy == 1`; a
  service with none refuses with `ECONNREFUSED`, as today. No change in
  eBPF. A not-ready instance's established connections are untouched;
  Onion only rewrites new `connect()` calls.
- **The endpoint catalogue and Wrapper.** The leader's catalogue reports a
  backend `Healthy` only for a `Running` instance, and Wrapper routes by
  the catalogue plus its own reachability probe. A not-ready instance is
  withdrawn on every node within one report. Wrapper's `GET /` probe stays
  what it is: reachability from this node, not app health. When every
  backend of a route is not ready, Wrapper answers 502 as today (decision
  10).
- **Rolling deploys.** `wait_instance_healthy` becomes "wait until ready",
  with the same probe code as steady state (one `probe(config, target)`
  that dispatches on the kind), bounded by `health_timeout` or, when that's
  unset, `startup_timeout`. The 500 ms deploy cadence stays for `http` and
  `tcp`; `exec` keeps its own interval, since a process every 500 ms per
  replacement is a cost the node pays during the busiest minute it has.
  Replacements stay `Starting` until `finalise_rolling_deploy` takes them
  over ([deployments design](../../design/deployments.md)); the startup clock
  for supervision starts then, after the deploy worker has already seen
  them ready, so a replacement isn't judged twice.
- **Blue-green.** The green set must be all ready before the switch, as
  today, with the same probe. A green that never becomes ready inside the
  bound rolls back; the soak's blue-green row (chunk D of the
  [soak-coverage plan](../2026-12-05-plan-soak-coverage.md)) already checks that
  a bad green never takes traffic.
- **`relish apply --wait`.** Waits for ready, and says "starting (2 m 10 s of
  10 m)" while an instance is in its startup window, so a slow database
  doesn't look stuck.
- **The autoscaler.** It averages the app's per-instance rows from the rollup
  store (`apps_metric_utilisation`). A JVM or a model warming up burns CPU
  before it serves anything, so a scale-up adds replicas whose startup makes
  the average worse, and the autoscaler scales again.
  The [HPA](https://kubernetes.io/docs/tasks/run-application/horizontal-pod-autoscale/#algorithm-details)
  handles this by setting aside pods that aren't ready yet. The rows already
  carry an `instance` label, so the autoscaler can leave out instances that
  are still starting, if the leader knows which they are: the catalogue does
  (decision 9).

## Exec probes and the agent loop

`exec` is the expensive kind and the one that can hurt the node, so it gets
its own rules.

**What a probe costs.** On runc, `Grill::exec` goes through the runtime owner
and runs `runc exec`, which starts the runc binary, joins the container's
namespaces and runs the command: a few tens of milliseconds of CPU and a few
MB of short-lived memory, plus whatever the command costs (`pg_isready` is
cheap; a shell script that runs `psql` isn't). On the process runtime it's a
host process with the workload's environment, through the process owner's
exec request. A node with 40 instances probing by `exec` every 10 seconds
starts four processes a second, all the time. On the soak's 2 GiB nodes
that's not free: #2726 is a node that ran so short of memory that Bun's own
code was paged out.

**Rules.**

- **Never on the loop.** Exec probes are spawned like HTTP probes today and
  report back over the deploy-op channel. The turn only processes results.
  Nothing waits on a process, a pipe or a file in a turn. #2565 and #2726
  were both turns held past their deadline by something blocking a runtime
  worker; an exec probe must not add a third way. Reading the command's
  output, reaping it and killing it on timeout all happen in the spawned
  task, through `tokio::process` or the owner's socket, never with
  synchronous calls on a worker.
- **A per-node cap.** A `tokio::sync::Semaphore` bounds how many exec probes
  run at once (decision 7 proposes 4). A probe that can't get a permit
  waits in its own task; it doesn't count as a failure, and the scheduler
  doesn't stack a second probe for the same instance while one is waiting
  (`health_inflight` already prevents that).
- **A minimum interval.** 5 seconds for `exec` (decision 7).
- **Timeouts kill the process, not just the wait.** `tokio::time::timeout`
  around `Grill::exec` drops the future. For the process runtime that already
  kills the command (`pre_stop` relies on it, #1121). For runc it kills
  `runc exec`, but a SIGKILLed `runc exec` can leave its child running inside
  the container. A hung `pg_isready` every 10 seconds is a process leak
  inside the user's container. So the runc path runs `runc exec --pid-file`
  and kills that pid on timeout; a Linux test proves no probe process is
  left behind.
- **Bounded output.** The probe keeps the first 4 KiB of combined output as
  evidence for `restart.health_failed` and `wtf`, and discards the rest
  without buffering it. That output is the app's text: in agent output it
  goes inside the `untrusted` object.
- **Local errors aren't the app's fault.** A probe that couldn't run (the
  owner didn't answer, the instance isn't in the runtime's inventory) is a
  `ProbeError`, which today logs and reschedules without counting. That
  stays. A probe that ran and timed out counts as a failure, as in
  Kubernetes.
- **The process runtime.** An exec probe's binary must pass the node's
  `[process_workloads] allowed_binaries`, the same check the workload's own
  `exec` passes. Until mount isolation lands
  ([#714](https://github.com/reliaburger/reliaburger/issues/714), 0.4.1),
  the probe sees what the workload sees: the host (decision 8).
- **Apple.** The Apple adapter is deferred development code; `exec` probes
  there are refused with a clear message, like `--runtime apple` itself.

The loop harness (`src/bun/agent/tests/loop_harness.rs`) gets a scenario in
which forty exec probes hang to their timeout while a consumer write stalls,
and asserts every turn still ends near its deadline and journals at most two
writes, the #939 shape.

## Status in `relish apps`, `wtf` and the dashboard

- **`relish apps`.** The app row's READY column already counts running
  replicas; it counts ready ones. The instance view shows `starting`,
  `ready` and `not-ready` instead of `health-wait`, `running` and
  `unhealthy` (decision 11), with how long and why: `starting 2m10s/10m`,
  `not-ready 40s (restart in 20s): exec pg_isready exited 2`.
  `--unhealthy` keeps its meaning: anything not ready.
- **`relish wtf`.** Three findings, each with a `next` step: an instance
  starting for more than half its `startup_timeout` (info), one given up as
  never ready (warning, today's `restart.never_healthy` evidence), and an
  instance that flaps between ready and not ready more than N times an hour
  without restarting (warning; that's the case the new model hides that the
  old one made loud). The existing "no healthy backend" finding stays.
- **`relish agent explain` and `relish timeline`.** `restart.health_failed`
  gains the probe kind, how long the instance was not ready and
  `restart_after`. Withdrawals and returns become events (`health.not_ready`,
  `health.ready`), rate-limited per instance so a flapping app doesn't flood
  the event log.
- **The dashboard.** The app page's instance list shows the same three
  states and the same "why", and the app header shows ready of wanted.
- **The JSON envelope.** The state strings are part of the agent contract.
  Before 1.0 they can change; `relish agent guide` says what they are.

## The importers

- **Kubernetes** (`src/relish/k8s_import.rs`). `readinessProbe` maps to
  `[health]` with all three kinds (`httpGet`, `tcpSocket`, `exec`).
  `startupProbe` maps to `startup_timeout = initialDelaySeconds +
  failureThreshold × periodSeconds`, replacing today's warning that suggests
  `initial_delay`. `livenessProbe` maps to `restart_after = failureThreshold
  × periodSeconds` when it probes the same handler as readiness; when it
  probes another, the importer warns that Reliaburger restarts on the
  readiness check and drops the liveness one. A manifest with only a
  `livenessProbe` gets `[health]` from it, with a warning that it now also
  decides traffic. `grpc` stays dropped with a warning that names
  `grpc_health_probe`.
- **Compose** ([#2730](https://github.com/reliaburger/reliaburger/pull/2730),
  once merged). `healthcheck.test` as `CMD` or `CMD-SHELL` maps to an `exec`
  check (a `curl` or `wget` of a local URL keeps mapping to `http`, which is
  cheaper); `start_period` maps to `startup_timeout` instead of
  `initial_delay`, since Compose ignores failures during it, which is what
  `startup_timeout` does; `retries` to `threshold_unhealthy`.
  `start_interval` stays dropped. `depends_on: condition: service_healthy`
  stays dropped with today's explanation: we route only to ready instances,
  so the dependent app must retry.

## Tests

Tests come first in every work group, as usual.

**Unit** (in each file's `mod tests`):

- `evaluate_result` as a table: every (phase, result, counters, elapsed)
  combination that changes state and the ones that mustn't. In particular:
  failures during startup never withdraw or restart; `startup_timeout` gives
  up on time, whatever the interval and the probe's duration; a not-ready
  instance returns to ready without a restart; `restart_after` restarts
  only after that long not ready, and its clock resets only on a return to
  ready (`threshold_healthy` passes in a row), not on a single pass (the
  maintainer's decision of 13 December 2026, so a hung app whose probe passes now and then is still restarted, as it was before #2944);
  `restart = false` never restarts.
- A proptest over random sequences of probe results and timestamps: an
  instance is routable only after a pass; no restart happens before
  `restart_after` of not-ready since the last return to ready; the startup phase ends within
  `startup_timeout` plus one probe.
- Config: each kind parses; each wrong combination (`path` with `tcp`, no
  `command` with `exec`, `exec` below 5 s, `startup_timeout` shorter than
  `initial_delay`, over a day) is refused with a message that names the
  field; an existing `[health]` block resolves to the same probe as before.
- Probes: TCP against a local listener, a refusing port and one that never
  accepts (a full backlog); exec through `MockGrill` for exit 0, non-zero,
  a hang killed at the timeout, a runtime error that doesn't count, and
  output over 4 KiB cut.
- Agent tests (`src/bun/agent/tests/`): a not-ready instance is withdrawn
  from the service map and not restarted until `restart_after`; it records
  `restart.health_failed` with the new evidence; the exec cap holds with
  forty instances; the loop-harness scenario above.
- Importers: snapshot tests (`insta`) for each probe shape in both
  importers, extending `every_shape_of_health_check` and the Kubernetes
  probe fixtures.
- `relish apps` and `wtf` rendering: snapshots of the three states and the
  three findings.

**Cluster** (`make test-cluster`):

- A not-ready instance on node 1 stops receiving ingress requests and
  Onion connections from nodes 2 and 3 within one report, comes back when
  its probe passes, and its restart count doesn't move.
- A TCP-checked app whose port opens after 20 s rolls out with
  `max_unavailable = 0` with no failed request and no rollback.
- A blue-green deploy whose green fails readiness never takes traffic.

**Linux** (`make test-linux`, real runc and the process runtime):

- An `exec` probe (`redis-cli ping` in `redis:7`) passes and fails with the
  server; a hanging exec probe leaves no process in the container after its
  timeout; an exec probe on the process runtime runs with the workload's
  environment and is refused when its binary isn't allowed.

**The release gate.** A soak feature lane on the
[soak-coverage plan's](../2026-12-05-plan-soak-coverage.md) feature layer:
`scripts/release/sustained/features/health.{toml,sh}` and
`scripts/release/soak_features/health.py`.

- Workloads: a Redis with a `tcp` check, a PostgreSQL-shaped app with an
  `exec` check and `startup_timeout` longer than its slow start (a sleep in
  its entrypoint), and a busybox app whose readiness the harness flips by
  writing a file, once a cycle outside fault windows.
- Findings: the flipped app is withdrawn and restored without a restart
  (restart count flat across the flip); a host prober through the ingress
  sees no request answered by a not-ready instance; the slow starter is never
  restarted during startup; every exec probe's process is gone at each
  settle snapshot (no leaked `pg_isready`).
- Gated row: `| Health lifecycle | withdrawn and restored without a restart,
  no request to a not-ready instance | … |`, on probation in its first gate
  as the soak-coverage plan's decision 2 allows.
- Budget: three extra small apps per node and one exec probe a second at
  most. The guest memory line the soak-coverage plan adds shows whether
  2 GiB nodes notice. The process-runtime CI lane
  ([#2646](https://github.com/reliaburger/reliaburger/issues/2646)) adds one
  `exec` check to its profile.

## The book and the manual

Each work group updates its chapter in the same PR.

- **Book.** [Chapter 1](../../book/01-hello-container.md): "Health checking:
  priority queues and state transitions", "Dying before the first healthy
  probe" (the grace becomes a time) and "Probing for health" (the kinds, the
  `ProbeKind` enum and why it carries its data, `tokio::net::TcpStream`,
  exec through `Grill`). A new section, "Withdraw early, restart late",
  for the model and the Kubernetes comparison. [Chapter 7](../../book/07-ship-it.md):
  "'Healthy' has to mean the app answered" becomes ready, with the deploy
  bound. [Chapter 3](../../book/03-talking-to-each-other.md): one paragraph on
  what `healthy` in the service map now means. [Chapter 9](../../book/09-the-full-package.md):
  the importers' probe mapping. [Chapter 15](../../book/15-ready-for-production.md):
  the soak lane. `Semaphore` is already explained in chapter 3; the
  first use of `tokio::process` with a kill on timeout gets its explanation
  where it appears.
- **Manual.** [Deploy an app](../../manual/01_deploy-an-app.md#health-checks):
  the section is rewritten around the three phases with a TCP and an exec
  example. [Diagnostics](../../manual/07_diagnostics.md): the new findings and
  states. [Kubernetes](../../manual/09_kubernetes.md): the probe mapping and the
  Compose one. [Reference](../../manual/13_reference.md): every field.
- **Design docs.** [deployments.md](../../design/deployments.md),
  [ingress-wrapper.md](../../design/ingress-wrapper.md) §3.3,
  [discovery-onion.md](../../design/discovery-onion.md) and
  [agent-bun.md](../../design/agent-bun.md).
- **`docs/features.toml`.** "Apps, replicas and health checks" says HTTP,
  HTTPS, TCP and exec with startup, readiness and restart; its evidence names
  the soak lane.

## Work groups

| # | Group | Size | Depends on | Notes |
|---|---|---|---|---|
| 1 | **Model and config.** `HealthSpec` and `HealthCheckConfig` with `ProbeKind`, `startup_timeout`, `restart_after`, `restart`; validation; the phase rules in `evaluate_result` with `now`; `WorkloadInstance` timestamps; the `protocol` and `state` bump; manual reference and chapter 1 | M | decisions 1–5 | The only PR that changes formats |
| 2 | **TCP probes**, in steady state and the deploy gate, through one `probe()` dispatcher | S | 1 | Unblocks Redis and the importers |
| 3 | **Exec probes.** `Grill::exec` with timeout and kill on runc (`--pid-file`) and the process runtime, the semaphore, the minimum interval, bounded output, the `allowed_binaries` check, the loop-harness scenario, Linux tests | L | 1 | The risky one; review it on its own |
| 4 | **Readiness split from restart.** `Unhealthy` no longer restarts at once; `restart_after`; events and decisions; the cluster tests | M | 1 | The behaviour change existing users notice |
| 5 | **Consumers.** Deploy wait bounded by `startup_timeout`, blue-green, `apply --wait`, the autoscaler's starting instances, the implicit TCP readiness check | M | 2, 4 | |
| 6 | **Surfaces.** `relish apps`, `wtf` findings, `agent explain`, timeline events, the dashboard | M | 4 | |
| 7 | **Importers.** Kubernetes `tcpSocket`, `exec`, `startupProbe`, `livenessProbe`; Compose `CMD` and `start_period` | S–M | 2, 3; #2730 merged | |
| 8 | **Soak lane** and the process-runtime profile addition | M | 3, 4, the soak feature layer | |

### Sequence

1. Decisions first. Group 1 can't start without decisions 1 to 5.
2. **Week of 14 December**, around 0.3.6's gate: nothing on the Studio.
   Group 1 on the laptop, tests first, so it's ready to merge into the
   0.4.0 train once 0.3.6 is out.
3. **After 0.3.6 ships (about 15 December):** group 1 merges. Groups 2, 3
   and 4 run in parallel, each in its own worktree and target directory;
   they touch different files apart from `src/bun/health.rs`, which group 1
   leaves in its final shape.
4. Groups 5, 6 and 7 in parallel once 2 and 4 are in; 7 waits for #2730.
5. Group 8 last, with a Studio fast pass to see the lane pass before the
   0.4.0 freeze, and the gate's 8 h final as the real proof.

Two to three weeks of agent time in total, most of it in group 3 and the
tests. The calendar depends on the rest of 0.4.0 (ACME, the failover
address, exec, port-forward) and on Studio time; this plan doesn't set a date.

## Risks

- **Restarts come later.** An app that hangs for good (a deadlock) now
  serves nothing for `restart_after` before it's restarted, where today it's
  restarted after three probes. Its traffic is withdrawn at the same moment
  as today, so other replicas carry it; a one-replica app is down a minute
  longer. Decision 3 is where to weigh it.
- **Exec probes on small nodes.** On 1 and 2 GiB nodes, under the memory
  pressure #2726 describes, exec probes are the first thing to time out, and
  a timeout counts as a failure. With withdraw-early-restart-late, a probe
  that's slow because the node is struggling withdraws instances but doesn't
  restart them, which is the right way round. The cap and the minimum
  interval bound the cost; the soak lane measures it.
- **Leaked processes in containers.** If the `--pid-file` kill misses a case
  (a command that forks and exits, leaving a grandchild), probes leak inside
  the user's container. The Linux test and the soak finding are there to
  catch it; the probe's documentation tells authors to use commands that
  don't daemonise.
- **Flapping readiness and the journal.** Every withdrawal and return is a
  discovery journal write. An app flapping every probe writes every
  10 seconds per instance. Publication is already deferred off the turn
  (#1255); the `wtf` flapping finding makes it visible, and
  `threshold_healthy` is the user's damper.
- **All replicas not ready.** A shared dependency failing makes every
  replica not ready at once, and the service goes dark: 502 at the ingress,
  `ECONNREFUSED` through Onion. That's true today. Some load balancers
  route to everything when too few backends are healthy
  ([Envoy's panic threshold](https://www.envoyproxy.io/docs/envoy/latest/intro/arch_overview/upstream/load_balancing/panic_threshold));
  decision 10.
- **Process-runtime exec before mount isolation.** An exec probe on the
  process runtime sees the host until #714 lands in 0.4.1. It's the same
  exposure as the workload itself, and `allowed_binaries` still decides what
  can run.
- **The 0.4.0 calendar.** The soak-coverage plan takes the Studio's
  weekend of 12 and 13 December and much of the gate's attention. If group 3
  slips, groups 1, 2 and 4 are a complete release on their own (TCP checks
  and the split), and exec moves to 0.4.1.

## What the maintainer must decide

1. **One check or three.**
   (a) One `[health]` check drives startup, readiness and restart, with its
   own thresholds for each.
   (b) Kubernetes' shape: `[health.startup]`, `[health.ready]` and
   `[health.live]`, each a full probe.
   (c) One check, with an optional `[health.live]` probe for restarts only.
   **Recommendation: (a)** for 0.4.0. It's what most manifests mean, it
   can't drift, and the importers can map onto it. (c) can come later if
   anyone asks for it, without breaking (a).

2. **How a probe's kind is written.**
   (a) `protocol = "http" | "https" | "tcp" | "exec"`, with `path` for HTTP
   and `command` for exec.
   (b) The kind follows from the key: `path`, `tcp = true` or
   `command = [...]`.
   **Recommendation: (a).** It extends today's field, a reader sees the kind
   on one line, and validation can name the field that doesn't fit.

3. **When a failing check restarts the instance.**
   (a) As today: when it's withdrawn.
   (b) After it has been not ready for `restart_after` seconds (default 60),
   with `restart = false` to never restart on health.
   (c) Never by default, as Kubernetes without a liveness probe.
   **Recommendation: (b)** with 60 s. It ends the overload restart cascade,
   keeps "a hung app gets restarted" as the default, and a one-replica app
   pays at most a minute.

4. **The startup window.**
   Default: (a) 120 s, (b) 300 s, (c) 600 s, close to today's 10 minutes.
   On expiry: (i) give up and mark `Failed`, as today; (ii) restart with
   backoff up to `max_restarts`.
   **Recommendation: (b) and (i).** Five minutes covers most databases
   replaying a modest log and any web app; anything slower should say so.
   Giving up stays right: a wrong path fails the same way after every
   restart, and `restart.never_healthy` says why.

5. **`[deploy] health_timeout`.**
   (a) Keep it as it is (60 s default), separate from `startup_timeout`.
   (b) Remove it; the deploy waits for ready within `startup_timeout`.
   (c) Keep it as an override; when unset, the deploy waits up to
   `startup_timeout`.
   **Recommendation: (c).** With (a), a database with a 10-minute
   `startup_timeout` fails every deploy at 60 s unless its author finds a
   second knob. The cost: a web app with a wrong path rolls back after
   5 minutes instead of 1 unless it sets `health_timeout`.

6. **An implicit readiness check for apps with a `port` and no `[health]`.**
   (a) Yes: a TCP connect on the port decides readiness, never restarts,
   gives up after the default `startup_timeout`.
   (b) No: running means ready, as today.
   **Recommendation: (a).** It removes refused connections at the start of
   every deploy for apps that never wrote a check. It changes nothing for
   an app that listens on its declared port, which is all of them that work.

7. **Exec probe limits.**
   Per-node concurrency cap: (a) 4, (b) 8, (c) none. Minimum interval:
   (i) 5 s, (ii) the general 1 s.
   **Recommendation: (a) and (i)**, revisited with the soak lane's numbers.
   A timed-out exec probe counts as a failure; one that couldn't start
   doesn't.

8. **Exec probes on the process runtime in 0.4.0.**
   (a) Allowed, with the probe's binary held to `allowed_binaries`.
   (b) Refused until mount isolation (#714) lands in 0.4.1.
   **Recommendation: (a).** The probe has the same exposure as the workload
   it checks, and the process runtime's users are the ones most likely to
   run a database straight on the host.

9. **The autoscaler and starting instances.**
   (a) Leave out instances still starting when averaging the app's metric.
   (b) Leave it as it is.
   **Recommendation: (a)**, in group 5; it's a filter on rows that already
   carry their instance.

10. **Every replica not ready.**
    (a) Fail closed, as today: 502 and `ECONNREFUSED`.
    (b) Panic mode: route to all of them when none is ready.
    **Recommendation: (a)** for 0.4.0, with a `wtf` finding that names the
    app. (b) changes Onion's eBPF selection and Wrapper together, and the
    gate would need to prove both; worth its own issue if users hit it.

11. **State names.**
    (a) `starting`, `ready`, `not-ready` in `relish apps`, the dashboard and
    the JSON envelope (the enum's variants can keep their names).
    (b) Keep `health-wait`, `running`, `unhealthy`.
    **Recommendation: (a).** `unhealthy` read as "about to be restarted"
    until now, and it won't mean that any more.

## Decided

The maintainer decided on 9 December 2026, about 07:15 GMT: "All recommended."

1. One check or three: **(a)** for 0.4.0.
2. How a probe's kind is written: **(a)**.
3. When a failing check restarts the instance: **(b)**, after `restart_after = 60` seconds not ready, with `restart = false` to opt out.
4. The startup window: **(b) and (i)**: 300 s, then give up and mark the instance `Failed`.
5. `[deploy] health_timeout`: **(c)**, kept as an override; when unset, the deploy waits up to `startup_timeout`.
6. An implicit readiness check for apps with a `port` and no `[health]`: **(a)**, a TCP connect on the port.
7. Exec probe limits: **(a) and (i)**: at most 4 concurrent exec probes per node, and a 5 s minimum interval, revisited with the soak lane's numbers.
8. Exec probes on the process runtime in 0.4.0: **(a)**, allowed, with the probe's binary held to `allowed_binaries`.
9. The autoscaler and starting instances: **(a)**, in group 5.
10. Every replica not ready: **(a)** for 0.4.0, with a `wtf` finding.
11. State names: **(a)**.

## Decided after review

On 13 December 2026, reviewing #2944, the maintainer decided that the
`restart_after` clock resets only when the instance returns to ready
(`threshold_healthy` passes in a row), not on any single pass. A hung app
whose probe passes now and then is then still restarted after
`restart_after`, as it was before #2944. With `threshold_healthy = 1` a
single pass is a return to ready, so it does reset the clock.

## Sources

- Issue [#634](https://github.com/reliaburger/reliaburger/issues/634) and its
  comments; the [0.4.0 roadmap entry](../../roadmap.md).
- [Review: the 0.4.x releases](../2026-11-19-review-0.4.x.md), gap 3.
- [Research: LLM inference and training, 0.7.0](../2026-10-11-research-llm-workloads.md#070-llms).
- [A release gate that exercises every feature it can](../2026-12-05-plan-soak-coverage.md):
  the feature layer, chunk D, decisions 2 and 11.
- The code on `main` at e2cd49f50:
  [`src/config/app.rs`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/src/config/app.rs),
  [`src/bun/health.rs`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/src/bun/health.rs),
  [`src/bun/probe.rs`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/src/bun/probe.rs),
  [`src/bun/agent/health_checks.rs`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/src/bun/agent/health_checks.rs),
  [`src/bun/supervisor.rs`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/src/bun/supervisor.rs),
  [`src/bun/agent/status.rs`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/src/bun/agent/status.rs),
  [`src/grill/runc/owned.rs`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/src/grill/runc/owned.rs),
  [`src/cluster/orchestrate.rs`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/src/cluster/orchestrate.rs),
  [`src/relish/k8s_import.rs`](https://github.com/reliaburger/reliaburger/blob/e2cd49f50/src/relish/k8s_import.rs).
- The Compose importer: PR [#2730](https://github.com/reliaburger/reliaburger/pull/2730).
- Issues [#1999](https://github.com/reliaburger/reliaburger/issues/1999)
  (the never-healthy grace), [#2565](https://github.com/reliaburger/reliaburger/issues/2565)
  and [#2726](https://github.com/reliaburger/reliaburger/issues/2726)
  (turns held by blocked workers), [#1100](https://github.com/reliaburger/reliaburger/issues/1100)
  and [#1255](https://github.com/reliaburger/reliaburger/issues/1255)
  (publication within the turn budget), [#714](https://github.com/reliaburger/reliaburger/issues/714)
  (mount isolation), [#2646](https://github.com/reliaburger/reliaburger/issues/2646)
  (the process-runtime lane).
- Kubernetes:
  [liveness, readiness and startup probes](https://kubernetes.io/docs/concepts/configuration/liveness-readiness-startup-probes/),
  [configuring probes](https://kubernetes.io/docs/tasks/configure-pod-container/configure-liveness-readiness-startup-probes/),
  [HPA algorithm details](https://kubernetes.io/docs/tasks/run-application/horizontal-pod-autoscale/#algorithm-details).
- Nomad: [`check_restart`](https://developer.hashicorp.com/nomad/docs/job-specification/check_restart).
- Docker: [`HEALTHCHECK`](https://docs.docker.com/reference/dockerfile/#healthcheck);
  Compose: [`healthcheck`](https://docs.docker.com/reference/compose-file/services/#healthcheck).
- Envoy: [panic threshold](https://www.envoyproxy.io/docs/envoy/latest/intro/arch_overview/upstream/load_balancing/panic_threshold).
