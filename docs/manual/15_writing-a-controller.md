# Writing a controller

Some jobs need code. Fail a database over when its primary dies, take a
backup before an upgrade, move a replica off a node that keeps flapping. In
Kubernetes you'd write an operator: a custom resource, a controller and an
SDK. In Reliaburger a controller is an ordinary app holding an API token. It
reads the cluster through the API, decides, and applies ordinary apps. There's
no SDK and no new kind of resource, just a contract with three parts:

- an `owner` on each app the controller manages, so `relish apply` and GitOps
  leave it alone;
- a token scoped to the controller's namespace, so it can't touch anything
  else;
- documented JSON for the calls it makes, pinned by tests.

This arrived in 0.2.4. The `owner` field is new desired state, so a cluster
made with an earlier release can't roll to it; start a fresh one
(`operations` explains why).

## A controller is an app with a token

Give the controller a token of its own, scoped to its namespace:

```sh
relish token create --name db-failover --role deployer --namespaces pg
```

A `deployer` scoped to `pg` can apply, stop, delete and roll back apps in
`pg`, and nothing outside it. It can't write namespaces, permissions or
policies, which need an unscoped admin. Its reads are scoped the same way:
status, desired apps and events show `pg` only. Narrow it further with a
`[permission]` block (see `security`).

Run the controller wherever it can reach a node's API: as an app in the
cluster, or on a host. Hand it the token the way you'd hand any app a
secret, encrypted with `relish secret encrypt`. It reads the same variables
`relish` does: `RELIABURGER_ENDPOINT`, `RELIABURGER_TOKEN` and, for
`https://`, `RELIABURGER_CA_CERT`.

## Owners

A controller claims an app by applying it with its token's name as the
`owner`:

```toml
[app.db-a]
image = "postgres:17"
namespace = "pg"
owner = "db-failover"
```

From then on the app is the controller's. The rules:

| Who | Does what | What happens |
|-----|-----------|--------------|
| Anyone | Applies an app declaring `owner = "X"` | Allowed only with token `X` or an admin token; otherwise 403 |
| Anyone | Applies an app owned by `X`, declaring `owner = "X"` | Written |
| Anyone | Applies an app owned by `X`, declaring no owner | Skipped, with a note; the rest of the file applies |
| Anyone | Applies an app owned by `X`, declaring `owner = "Y"` | 409: release it first |
| Token `X` or an admin | Stops, deletes, rolls back or releases it | Allowed |
| Anyone else | Stops, deletes, rolls back or releases it | 409, even with `--force` |
| GitOps | Syncs a repository that declares, changes or drops it | Leaves it alone: no update, adoption or prune |
| GitOps | Syncs a repository that declares an `owner` | Refuses that app, named in the sync's partial result |

The skip is what stops the fight. Re-apply the directory a template came from,
and the apps a controller has since taken over stay as the controller left
them:

```console
$ relish apply -f pg/
app 'db-a' in namespace 'pg' is owned by 'db-failover'; skipped, so this apply doesn't fight it
```

`relish apply --dry-run` says the same before you apply: an owned app the
file doesn't claim shows as `! app.pg/db-a (owned by 'db-failover', skipped)`,
with `"action": "owned_skipped"` in `-o json`, not as an update. `GET /v1/apps`
carries each app's `owner` for this.

To take an app back, release it. The owner's token or an admin can:

```sh
relish release db-a --namespace pg
```

A released app is an ordinary app again: the next `relish apply` or GitOps
sync writes it. Claiming or releasing changes who manages the app, not what
runs, so neither restarts an instance or starts a rollout. A rollback keeps
the app's current owner.

A policy's `default` can't fill in `owner`: claiming an app is for the
controller's token or an admin, and a default would claim it for everyone who
applies. Policies see the owner as `app.owner`, so a platform team can, for example,
insist that only the database controller writes apps in `pg`:

```toml
[policy.pg-belongs-to-the-controller]
match = "app.namespace == 'pg'"
deny = "!has(app.owner) || app.owner != 'db-failover'"
message = "apps in pg are managed by db-failover"
```

A controller's writes go through the same apply path as everyone's, so they
are judged by the cluster's policies and recorded in the audit log under the
controller's token. `relish policy audit` judges an owned app as the
controller's token too, since that's who writes it next. It judges apps and
jobs by the images they were given, not the digests the cluster bound them
to: a controller that pins `postgres:17@sha256:…` is judged by that whole
reference, and one that writes `postgres:latest` by the tag.

## The calls a controller makes

| Call | What it's for |
|------|---------------|
| `POST /v1/apply` | Write apps: a TOML body, the same files `relish apply` takes |
| `POST /v1/stop/{app}/{namespace}` | Scale an app to zero until the next apply |
| `POST /v1/delete/{app}/{namespace}` | Remove an app |
| `POST /v1/release/{app}/{namespace}` | Clear an app's owner |
| `GET /v1/diagnostics/apps` | Every app the token can see: owner, replicas, placements |
| `GET /v1/apps/{app}/{namespace}/spec` | One app's spec, its secrets left out |
| `GET /v1/status?cluster=true` | Every instance the token can see, and its state |
| `GET /v1/events` | Recent events; with `?follow=true`, a live stream |

Every call takes `Authorization: Bearer <token>`. A refusal is a 4xx status
with a reason, usually as `{"error": "..."}` JSON and sometimes as plain text,
so decide on the status code and log the body. The ones a controller should
expect:

| Status | Means |
|--------|-------|
| 400 | The body didn't parse or validate |
| 401 | No token, or one the cluster doesn't know |
| 403 | The token's role, scope or permission doesn't allow it, or it declared an owner it can't speak for |
| 404 | The app named in the path doesn't exist, or (with an empty body, or an `error` saying so) the node or leader runs a release without that call |
| 409 | Someone else owns the app, or (for a release) nobody does |
| 422 | A policy denied the apply: `{"error", "policy_denials", "policy_warnings"}` |
| 503 | No council leader right now; try again |

### Applying

`POST /v1/apply` takes a TOML manifest and answers `200` with a stream of
server-sent events, one JSON object per `data:` line. Read it to the end:
the outcome is the last event.

```json
{"type": "Progress", "message": "app db-a: committed to the cluster"}
{"type": "Complete", "created": 1, "instances": []}
```

| `type` | Fields | Means |
|--------|--------|-------|
| `Progress` | `message` | A step: a write committed, a skipped app, a policy warning, a bound image |
| `Complete` | `created`, `instances` | Done; `created` counts the writes committed |
| `Error` | `message`, `status` | Stopped here; earlier writes stay committed |

The stream has already answered `200` by the time it fails, so an `Error`
carries the status the same failure answers before a stream starts: `404`
for an image nobody built or that its registry doesn't have, `403` for one
the node's trust rules refuse, `502` for a registry that didn't answer.
`status` is absent when the failure has no status of its own; treat that as
`500`.

```json
{"type": "Error", "message": "burger:v1 isn't in this cluster's registry (Pickle); build it with `relish build <file>` or push it, or name the registry that has it", "status": 404}
```

Applying the same spec again changes nothing and starts no rollout, so a
controller can apply what it wants on every check.

### Stop, delete and release

Each answers `202` with `{"status": "stopping"}`, `{"status": "deleting"}` or
`{"status": "released"}`. Deleting and stopping are asynchronous: the nodes
retire the instances afterwards.

### Desired apps

`GET /v1/diagnostics/apps` answers a JSON array, one object per app the
token can see, sorted by namespace and name:

```json
[{"app": "db-a", "namespace": "pg", "desired_replicas": 1, "scheduled_replicas": 1,
  "placements": {"node-2": 1}, "service_port": 5432, "owner": "db-failover"}]
```

| Field | Means |
|-------|-------|
| `app`, `namespace` | The app |
| `desired_replicas` | Replicas the spec asks for (one per node for `"*"`), or the autoscaler's current target for a running app with `[app.NAME.autoscale]` |
| `scheduled_replicas` | Replicas the scheduler has placed |
| `placements` | Placed replicas per node name |
| `service_port` | The app's `port`, or `null` |
| `owner` | The token that owns it; absent when nobody does |
| `blocked` | Present when the namespace quota has no room |
| `unschedulable` | Present when only some replicas found a node |
| `volume_home_problem` | What's wrong with a node holding its volume; see [below](#when-an-apps-volume-is-on-a-node-that-cant-take-it) |
| `volume_homes` | The nodes holding its managed volumes; absent when it has none |
| `force_stopped_on` | The draining nodes where `relish drain --force` holds a replica stopped on its managed volumes; absent when there are none |
| `rollout_failed` | Present when the current spec failed to roll out |

#### When an app's volume is on a node that can't take it

An app with a managed volume runs on the node that holds it, or waits for that
node. `volume_home_problem` says why it waits:

```json
{
  "status": "problem",
  "replica": 0,
  "node": "node-2",
  "code": "cordoned",
  "message": "it is cordoned",
  "for_secs": 42,
  "more": 0
}
```

`status` is always there:

| `status` | Means |
|----------|-------|
| `none` | The leader looked and found nothing wrong, or the app has no managed volume, or is stopped |
| `problem` | Something is wrong; the other fields say what |
| `unknown` | The leader can't say. It has just been elected and hasn't looked yet, its last look is more than 30 seconds old, or that look didn't get as far as this app |

Treat `unknown`, and any word you don't know, as "can't tell", never as
`none`. Ask again in a few seconds: the leader looks every two.

The same goes for the rest of this answer. A later release may add a field, or a
new word for `reason`, `state` or `status`. Ignore fields you don't know, and
don't let one app's new word stop you from reading the other apps.

`code` is the reason, for a program to branch on:

| `code` | The node |
|--------|----------|
| `away` | is out of the cluster: down, restarting or unreachable |
| `labels_unheard` | is back, but hasn't said yet which labels it has, and the app requires one |
| `labels_differ` | doesn't have a label the app requires |
| `unreported` | hasn't sent this leader a fresh report |
| `not_ready` | says it isn't ready, or can't run the app |
| `cordoned` | is cordoned, so it takes no new work |
| `no_room` | doesn't have room for the app |

A later release may add a code. Print `message` for one you don't know: it's
always Reliaburger's own words, never an app's, and it follows "waits for
NODE, which holds its volume:".

`replica` is the number of the replica whose volume it is. When several of an
app's homes have a problem, you get the one with the lowest number, and `more`
counts the others.

`for_secs` is how many seconds this leader has seen the problem for: the same
`code`, on the same node, for the same replica. Read it as "at least". A new
leader starts again at 0, because it can't know what the last one saw. With
`labels_unheard`, `unreported` and `not_ready` it tells you whether to worry:
those normally end within seconds, and after a minute something is wrong.

A problem doesn't mean that no replica runs: compare `scheduled_replicas` with
`desired_replicas`. With `away`, they can even be equal, because the app stays
placed on the node that left.

### An app's spec

`GET /v1/apps/{app}/{namespace}/spec` answers one app's spec as the cluster
holds it: the image, replicas, resources, health check and the rest of what a
manifest declares. Desired apps carry counts and placements; this is the read
for "what is this app, exactly". A token reads only apps its scope allows;
any other answers 403, and an app the cluster doesn't have answers 404.

```json
{"app": "db-a", "namespace": "pg", "owner": "db-failover", "gitops_owned": false,
 "spec": {"image": "postgres:17@sha256:…", "replicas": 1, "port": 5432,
          "memory": "536870912", "env": {"PGPASSWORD": "[redacted]", "POOL_SIZE": "5",
          "VAULT": "PROVIDER[vault:kv/pg]"}, "namespace": "pg", "owner": "db-failover"},
 "declared": {"image": "postgres:17", "…": "…"},
 "redacted": ["spec.env.PGPASSWORD", "declared.env.PGPASSWORD"],
 "reasons": {"declared.env.PGPASSWORD": "secret_name", "spec.env.PGPASSWORD": "secret_name"},
 "mode": "secrets"}
```

| Field | Means |
|-------|-------|
| `app`, `namespace` | The app |
| `owner` | The token that owns it; absent when nobody does |
| `gitops_owned` | Whether a GitOps repository manages it |
| `spec` | The spec the cluster runs: policy defaults filled in, each image tag bound to its digest. Its fields are the manifest's `[app.*]` keys |
| `declared` | The spec as it was applied, when it differs from `spec`; absent otherwise |
| `redacted` | Each field whose value the answer leaves out, as a dotted path |
| `reasons` | Why each `redacted` path went, keyed by the path: `encrypted`, `secret_name`, `credential`, `config_file` or `strict` |
| `mode` | The `[security] spec_redaction` the answer applied, the strictest of the nodes it passed through: `secrets` or `all` |

The spec is where an app's secrets live, so the answer leaves them out, for
every token, admins included:

- in the app, its init containers and its sidecars, an env value reads
  `"[redacted]"` when it's encrypted (`encrypted`), when its name names a
  secret, such as `DB_PASS`, `APP_KEY` or `BASIC_AUTH` (`secret_name`), or
  when it holds a vendor token, a JWT, a private key, a URL's password or
  a long random string (`credential`); `security` lists the rule in full.
  Plain config such as `WORKERS = "4"` is shown. With `[security]
  spec_redaction = "all"` on any node the answer passes through, every env
  value reads `"[redacted]"` (`strict`), and `mode` says which setting the
  answer applied. A `PROVIDER[...]` reference always stays, as it names
  where a secret lives, not the secret;
- every config file's inline `content` reads `"[redacted]"`;
- commands, arguments, scripts and `pre_stop` keep their words, with any
  token, key or URL password the redaction rules recognise taken out. A
  word after a flag or key that names a secret goes whole: the value in
  `--password hunter2`, `--db-token abc` or `DB_PASSWORD hunter2` reads
  `"[redacted]"`. A short flag with its value joined on, such as MySQL's
  `-phunter2`, isn't recognised, so pass such secrets through env instead;
- a health check's or ingress route's `path` loses any secret in its query
  string, such as `?token=…`.

So the answer is for reading, not for applying back as it stands, and the
cluster refuses it if you try. `relish apply`, `POST /v1/apply` and a GitOps
sync each refuse a spec in which an env value, an inline config file's
content, or a word of a command, argument list, script or `pre_stop` is
exactly `[redacted]`, and name the field:

```
app web: env DB_PASSWORD is the redaction placeholder "[redacted]"; supply the real value
```

The check is for a whole value or word only: `x[redacted]y`, or a
`--password=[redacted]` that the redaction rules left inside a word, goes
through as written, so a controller still mustn't apply what it read. One
that rewrites an app supplies the env values itself, from its own manifest. Memory reads as a byte count, as the cluster stores it.

A node that isn't the leader asks the leader, which redacts before it
answers. During a rolling upgrade from 0.3.2 a leader still on 0.3.2 doesn't
serve this read, and the call answers 404 with the error "the leader doesn't
serve spec reads; it may run an older release" until it's upgraded; a 0.3.2
node asked directly answers 404 with an empty body. `relish tui`'s
Config tab shows the same answer.

### Instances

`GET /v1/status?cluster=true` answers a JSON array, one object per instance
on every node:

```json
[{"node": "node-2", "id": "db-a-0", "app_name": "db-a", "namespace": "pg",
  "state": "ready", "runtime_state": "running", "restart_count": 0,
  "host_port": 31002, "pid": 4242}]
```

| Field | Means |
|-------|-------|
| `node` | The node it runs on |
| `id` | The instance |
| `app_name`, `namespace` | Its app |
| `state` | `pending`, `preparing`, `initialising`, `starting`, `ready`, `not-ready`, `stopping`, `stopped` or `failed`. `ready` means it runs and passes its health check, so it takes traffic; `not-ready` means it runs but fails it, withdrawn from traffic |
| `runtime_state` | The runtime's own word, for debugging: `health-wait`, `running` and `unhealthy` where `state` says `starting`, `ready` and `not-ready` |
| `health` | For an instance with a health check in one of the three health phases: `phase` (the same word as `state`), `for_seconds` and `limit_seconds` (how long it's been starting or not ready, against its `startup_timeout` or `restart_after`), `probe`, `last_failure` (`refused`, `timed out`, `exited 2`) and `withdrawals_last_hour` |
| `restart_count` | How often it restarted |
| `host_port`, `pid` | Its published port and process, or `null` |
| `exit_code`, `reason` | Present for a stopped or failed instance, when known |
| `runtime_unknown` | Present and `true` when the runtime's evidence was late, so a `null` is unknown |

A node that doesn't answer fails the whole call with a 503 rather than
leaving its instances out, so a controller never mistakes a quiet node for
dead instances.

### Events

`GET /v1/events` answers the newest events across the cluster, oldest first.
`?limit=N` (default 100), `?app=NAME` and `?severity=warning` narrow it.

```json
{"events": [{"sequence": 41, "timestamp": 1792000000, "kind": "health",
  "severity": "warning", "app": "db-a", "namespace": "pg", "node": "node-2",
  "message": "db-a-0 failed its health check"}],
 "warnings": []}
```

| Field | Means |
|-------|-------|
| `sequence` | Increases per node; a restarted node starts again |
| `timestamp` | Unix seconds |
| `kind` | `deploy`, `restart`, `health`, `stop`, `job-completed`, `job-failed`, `job-skipped`, `job-cancelled`, `job-unknown`, `alert`, `fault`, `token`, `secret`, `identity`, `operation`, `refusal`, `placement`, `autoscale`, `cordon` or `orphaned-workload` |
| `severity` | `info`, `warning` or `critical` |
| `app`, `namespace`, `node` | What it's about, or `null` |
| `action`, `principal`, `details` | Present on audited actions: what was done, by which credential, and its facts |
| `message` | For people, not for parsing |
| `warnings` | One line per node whose events are missing |

`?follow=true` streams new events as they happen, from every node, each as a
`data:` line holding one event object. A scoped token sees only events about
apps and namespaces in its scope, in both forms; events that name no
namespace, such as a token being created, are for unscoped tokens. Its
`limit` counts its own events: each node's events are trimmed to the
token's scope before the newest `limit` are taken, so a busy namespace
elsewhere can't push them out. Each node keeps its newest 1,024 events, and
older ones are gone for every caller.

The node you ask serves the stream, so a leader change doesn't end it: the
stream drops only when that node's Bun stops or restarts, and then nothing
answers on its port until Bun is back. Open it again after a second or two,
backing off to a few seconds, and keep trying.

When there's no event to send, the stream carries a keep-alive comment (a
line starting with `:`) every 15 seconds. If nothing at all, keep-alives
included, arrives for 45 seconds, the connection is dead, not quiet: a node
that loses power can't close it, and your reads would wait forever. Close it
and open a new one. A read timeout on the socket is the simplest way.

Treat events as a hint to look again, not as the truth. A stream can drop
while a node restarts, and an event can arrive twice. Re-read desired apps and
instances on a timer too, and decide from those.

## How stable is this?

Every shape on this page is pinned by a snapshot test
(`src/bun/api/contract_tests.rs`), so a change to one is deliberate and lands
with a change to this page. Before 1.0, any release may still change them, as
it may any other format. Ignore fields you don't recognise: new ones appear
without notice.

## An example

`examples/controller/main.rs` is a small controller that uses nothing but this
page. It keeps one of two apps running, a cold-standby pair pinned to
different racks (`examples/controller/pair.toml`). Only the active app exists.
When it has had no ready instance (`state` is `ready`) for a few checks in
a row, the controller applies the standby and deletes the app that failed. Which app is
active lives in the cluster, so the controller can restart at any time; its
only memory is the count of missed checks.

It checks every five seconds, and `CONTROLLER_THRESHOLD` (3 by default) sets
how many misses in a row make a failover. Keep the product longer than it
takes your cluster to place and start the app. Otherwise a member that's
still starting counts as failed, and the controller swaps the pair back and
forth without either one ever running.

```sh
relish token create --name db-failover --role deployer --namespaces pg
```

Then, with the printed token:

```sh
RELIABURGER_TOKEN=rbrg_... CONTROLLER_NAME=db-failover CONTROLLER_NAMESPACE=pg \
  CONTROLLER_MANIFEST=examples/controller/pair.toml cargo run --example controller
```

The pair can also come from a template. `examples/controller/postgres-pair.toml`
declares a `[template.postgres-member]` and a `[use.*]` for each member. Given
a manifest with `[use.*]` tables, the controller applies only the active
member's `use` and lets the cluster expand it, passing its token's name as the
`owner` parameter and its namespace as `namespace`. So a template it drives
takes those two parameters, and each `use` names its app with `name`:

```sh
RELIABURGER_TOKEN=rbrg_... CONTROLLER_NAME=db-failover CONTROLLER_NAMESPACE=pg \
  CONTROLLER_MANIFEST=examples/controller/postgres-pair.toml cargo run --example controller
```

The app it writes is an ordinary app with the template's name in its
provenance, judged by the cluster's policies like any other.

The 0.2.4 exit test ([#1126](https://github.com/reliaburger/reliaburger/issues/1126))
runs this controller and this template on a three-node cluster with the
platform policies in force, kills the node the active member runs on, and
checks that the controller brings up the standby on another rack. It's
deliberately simple, though. The standby starts with no data. A real database
failover also streams the data to the standby, promotes it and fences the old
primary, and that work belongs to the database and the controller you write,
not to the contract.
