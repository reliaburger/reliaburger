# Plan: `relish import` for Compose files

6 December 2026. Issue [#2110](https://github.com/reliaburger/reliaburger/issues/2110),
milestone 0.3.6. Background: item 6 of the
[0.4.x review](../2026-11-19-review-0.4.x.md) and recommendation 4 of the
[competitor review](../../research/2026-10-15-competitor-review.md), which asks
that a conversion "report every unsupported semantic, especially networks,
dependencies, mounts and restart policy".

## What we'll build

`relish import -f compose.yaml` reads a Compose file and prints Reliaburger
TOML on stdout and the same three-part report as the Kubernetes importer on
stderr: converted, approximated (review recommended) and dropped. `-o json`
and `--strict` behave as they do for Kubernetes.

- **Detection by content**, as `relish apply` detects Kubernetes: a file with
  a top-level `services:` line and no top-level `apiVersion:` line is
  Compose. No new flag. One Compose file per import: Compose's override
  merging (`compose.override.yaml`) isn't reproduced, and mixing a Compose
  file with Kubernetes files is refused with a message.
- **Strict.** The importer walks every key of every service and of the top
  level. A key it doesn't map lands in the report by name, with a reason
  when we have one. Nothing is dropped without a line.
- **The module**, `src/relish/compose_import.rs`, sits beside
  `k8s_import.rs` and reuses its `ImportResult` and `MigrationReport`, so
  the report prints the same way. `relish import` stays behind the default
  `kubernetes` feature, and so does the Compose importer, so a slim build's
  command list doesn't change.
- **Untyped walk.** The file is read as a `yaml_serde::Value` (with `<<`
  merge keys applied), not into typed structs, so an unknown key reaches
  the importer instead of vanishing in serde.

## The mapping

| Compose | Reliaburger | Notes |
|---|---|---|
| service | `[app.NAME]` | A name that isn't a DNS label is lowercased, with `_` and `.` as `-`, and reported as approximated |
| `image` | `image` | A service with `build:` and no `image` is dropped whole: build it with `relish build` and set `image` |
| `entrypoint` | `command` | String forms are split as a shell would |
| `command` | `args` | Replaces the image's `Cmd` and keeps its `Entrypoint`, as in Compose |
| `environment` | `env` | Map or `KEY=VALUE` list; a bare `KEY` (taken from the shell) is dropped by name |
| `env_file` | `env` | The file is read, relative to the Compose file, and its values written in; `environment` wins. Approximated: the values are now plain text in the TOML |
| `ports` | `port` | The first container port. Approximated when it published a host port: reach the app as `NAME:PORT` inside the cluster and through `[app.NAME.ingress]` from outside. Further ports, UDP and ranges are dropped |
| `expose` | `port` | Only when `ports` gives none |
| named volume `data:/path` | `[[app.NAME.volumes]] path` | A managed, node-local directory. A volume two services share is approximated: each app gets its own directory |
| anonymous volume `/path` | `[[app.NAME.volumes]] path` | |
| bind mount `/srv/x:/x`, `./x:/x` | `[[app.NAME.volumes]] path` and `source` | Relative paths resolve against the Compose file's directory. Approximated: the directory must exist on every node that may run the app, and the node must allow it (`[storage] allowed_host_paths`) |
| `:ro`, `read_only` | none | Approximated: Reliaburger volumes are always mounted read-write |
| `tmpfs`, `~/` and other volume types | none | Dropped |
| `healthcheck` | `[app.NAME.health]` | Only a `curl` or `wget` of `http(s)://localhost[:PORT]/PATH` becomes an HTTP probe (approximated: the node probes, not a command in the container). `interval`, `timeout`, `retries` and `start_period` map to `interval`, `timeout`, `threshold_unhealthy` and `initial_delay`. Any other test is dropped: Reliaburger health checks are HTTP |
| `depends_on` with `condition: service_completed_successfully` | the dependency becomes `[job.DEP]` with `run_before = ["app.NAME"]` | See below |
| any other `depends_on` | none | Dropped with the reason. See below |
| `deploy.replicas`, `scale` | `replicas` | |
| `deploy.mode: global` | `replicas = "*"` | |
| other `deploy.*` (resources, update and restart policy, placement, labels) | none | Dropped by key |
| `restart: always`, `unless-stopped` | (the default) | Reliaburger restarts an app's instances whenever they exit |
| `restart: "no"`, `on-failure` | none | Approximated: Reliaburger will restart it. A one-shot belongs in a `[job]` |
| `working_dir` | `working_dir` | |
| `user: "1000"`, `"1000:1000"` | `run_as_user`, `run_as_group` | A user or group name is dropped: use the number |
| `stop_signal` | `stop_signal` | One Reliaburger doesn't accept is dropped |
| `stop_grace_period` | `stop_grace` | |
| `container_name` | none | Approximated: the app is named after the service, so other services must call it by that name |
| `networks` | none | Only `default` is accepted silently. Any other network is dropped: apps in one namespace all reach each other, and namespaces with `allow_from` separate them |
| `build` (with `image`) | none | Dropped: build with `relish build` |
| `profiles` | none | Dropped: the service is imported and will run |
| `labels` | none | Dropped; routing labels (Traefik and friends) become `[app.NAME.ingress]` by hand |
| anything else (`cap_add`, `privileged`, `devices`, `logging`, `mem_limit`, `secrets`, `configs`, …) | none | Dropped by name |
| `x-*` extension fields | none | Ignored, as Compose itself ignores them; they only hold YAML anchors |
| top-level `version` | none | Ignored, as Compose ignores it |
| top-level `name` | none | Dropped: apps go into the `default` namespace |
| top-level `volumes` | none | Declarations only; a `driver`, `driver_opts`, `external` or `name` is approximated |
| top-level `networks`, `secrets`, `configs`, `include` and anything else | none | Dropped by name |

Interpolation (`${VAR}`, `$VAR`, `${VAR:-default}`) isn't performed: the
importer would have to guess the shell and `.env` that `docker compose up`
would see. Every string that uses it is reported, naming the variables, and
the TOML keeps the text as written. `$$` becomes `$`, as in Compose.

## `depends_on`

Reliaburger has two kinds of ordering, and neither is a general start-up
graph:

- an app's init containers run before each of its instances starts, inside
  that instance;
- a job with `run_before = ["app.NAME"]` must succeed before that app's new
  revision is published (manual, "Jobs and cron").

The second is exactly Compose's
`condition: service_completed_successfully`: a one-shot service (a
migration, a schema load) that must finish before another starts. So such a
dependency turns the dependency into a `[job.DEP]` with `run_before` naming
every app that waits for it. The job takes the service's image, entrypoint
and command (as one argv: a job's `command` replaces the image's
entrypoint, so a `command` without an `entrypoint` is approximated),
environment and env files. Anything only an app carries (ports, volumes,
health checks, replicas) is dropped by name.

Every other form (`depends_on: [db]`, `service_started`, `service_healthy`)
is dropped with the reason: Reliaburger starts apps independently, routes to
the dependency only once its health check passes, and restarts a dependent
that exits, so the dependent has to retry its connection. Init containers
could wait for a port, but that needs a tool in some image and guesses the
port; we'd rather say so than write a wait loop the user didn't ask for.

## Tests first

In `src/relish/compose_import.rs`, with fixtures under
`tests/fixtures/compose/`:

- insta snapshots of the TOML and the report for six files: a web app with
  Postgres, a WordPress stack, a home-lab media stack (linuxserver.io
  images, bind mounts, `PUID` interpolation), health checks, `env_file`,
  and long-form ports and volumes;
- one test per unsupported key (service level and top level), each
  checking the key appears in the report by name;
- the output of every fixture parses with `Config::parse` and passes
  `Config::validate`;
- detection: Compose, Kubernetes and TOML text;
- the CLI: `relish import -f compose.yaml` through the real binary in
  `tests/suite/relish_cli.rs`, and refusing a mix of Compose and
  Kubernetes files.

## Docs

- Manual, `09_kubernetes.md`: a "Coming from Compose" section with the
  mapping and the reasons.
- Book, chapter 9 ("The Full Package"), after the Kubernetes migration: a
  Compose section on why the walk is untyped and how `depends_on` maps.
- `docs/README.md`: the import line names Compose.

## Not in this change

- `relish apply -f compose.yaml` (Kubernetes YAML applies directly; Compose
  goes through `relish import` first).
- Compose override files and `include`.
- Interpolation.
- `deploy.resources`, `mem_limit` and `cpus` to `memory` and `cpu`.
- The website and `docs/features.toml`, which need the maintainer.
