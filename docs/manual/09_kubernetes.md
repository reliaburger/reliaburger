# Coming from Kubernetes

You don't have to rewrite your manifests to try Reliaburger. `relish apply`
takes Kubernetes YAML as it is, converts it in memory and tells you what it had
to change:

```sh
relish apply -f deploy/podinfo.yaml
relish apply -f https://reliaburger.com/demo/podinfo.yaml
relish apply -f deploy/podinfo.yaml --dry-run
```

A file counts as Kubernetes when it has `apiVersion:` and `kind:` lines, or
is a JSON object with `"apiVersion"` and `"kind"`; anything else is read as
Reliaburger TOML. URLs must be `https://` (redirects included), answer within
30 seconds and stay under 1 MiB. The migration report goes to stderr before
anything is applied.

Coming from Docker Compose instead? `relish import` reads a Compose file
too; see [Coming from Compose](#coming-from-compose).

`relish lint`, `relish deploy`, `relish diff` and `relish compile` read a
Kubernetes file the same way, so you can check or compare one before you apply
it:

```sh
relish lint deploy/podinfo.yaml
relish diff deploy/podinfo.yaml
```

## What converts

Eleven kinds: Deployment, StatefulSet, DaemonSet, Service, Ingress, ConfigMap,
Secret, Job, CronJob, HorizontalPodAutoscaler and Namespace. Anything else
(NetworkPolicy, PersistentVolumeClaim, CRDs) lands in the report's Dropped list
and isn't applied.

| Kubernetes | Becomes |
|------------|---------|
| Deployment, StatefulSet | `[app.NAME]` (StatefulSet loses ordering and stable network ids) |
| DaemonSet | `[app.NAME]` with `replicas = "*"` |
| Service | merged into the workload its `selector` selects: its first port, via `targetPort` |
| Ingress | the app its backend Service selected: `ingress` |
| HorizontalPodAutoscaler | the app its `scaleTargetRef` names: `autoscale` |
| ConfigMap | flattened into `env` when a workload reads it with `envFrom` |
| Job, CronJob | `[job.NAME]`, with the cron `schedule`, `backoffLimit` as `max_attempts` and `activeDeadlineSeconds` as `task_timeout_secs` |
| Namespace | `[namespace.NAME]` |

From the pod template it takes the first container's image, `command`, `args`,
`workingDir`, plain `env` values, CPU and memory requests and limits,
`nodeSelector` (as `placement.required`), init containers, `runAsUser` and
`runAsGroup`, and its probes as the health check (see "Probes" below). An init
container brings its image, `command`, `args` (added to the end of `command`)
and environment, read the way the app's is: plain `env` values come across, a
ConfigMap in the input is flattened, and a `valueFrom` or a Secret in `envFrom`
is named in a warning under the init container's name. A value the app's `env`
already holds is left out, because an init container inherits the app's `env`.
That goes the other way too, so an imported init container also sees variables
Kubernetes gave only the main container. The
`prometheus.io/scrape`, `port` and `path` annotations turn on metrics scraping.
Its stop hooks come across too: `terminationGracePeriodSeconds` becomes
`stop_grace`, `lifecycle.stopSignal` becomes `stop_signal`, and an `exec`
`lifecycle.preStop` becomes `pre_stop`. A grace of 0 is imported as 1 s and
one over an hour as an hour, with a warning. Kubernetes counts preStop inside
the grace, while Reliaburger gives `pre_stop` its own bound
(`pre_stop_timeout`, 30 s by default) before the grace starts, so an imported
`pre_stop` gets a warning saying so. `relish export` maps the same three back;
`pre_stop_timeout` has no Kubernetes field and is listed as unsupported.

Native sidecars (init containers with `restartPolicy: Always`) become
`[[app.NAME.sidecar]]` entries, with their image, `command`, `args`, plain
`env` and resources. So does every container after the first, with a warning:
Kubernetes starts a pod's containers together, while a Reliaburger sidecar
starts before its app and stops after it. A container whose name isn't a DNS
label is skipped, with a warning. `relish export` writes each sidecar back as
a native sidecar, with the app's image when it names none and the app's `env`
under its own, since Kubernetes gives a container neither by default.

Runtime knobs come across where they map (see `security`). The container's
`securityContext.capabilities.add` becomes `capabilities`, the pod's
`securityContext.sysctls` becomes `sysctls`, and a `hostPath` volume of a
device (a path under `/dev` with type `CharDevice`, `BlockDevice` or none)
becomes a device with the default `rwm`. A capability Linux doesn't know, a
sysctl that isn't namespaced, `capabilities.drop` and `privileged: true` are
reported instead. Every imported knob gets a warning too, because it needs
`host-exec` and a node that lists it. `relish export` writes them back the
same way, a device as a `hostPath` mount, and lists devices as unsupported:
Kubernetes only lets a pod use a device through a device plugin or a
privileged container, and has nowhere to keep the permissions.

Services attach the way Kubernetes routes them: a Service belongs to every
workload in its namespace whose pod template labels include all of its
`selector`, whatever the two are called. An app answers only to its own name,
so a Service called `web-http` that selects Deployment `web` gets a warning
telling clients to call `web` instead. A Service that selects nothing, or
several workloads, is reported too. One with no selector at all falls back to
the workload of the same name, with a warning, since Kubernetes would route it
nowhere.

## What doesn't

The report warns about everything it approximates or drops. After converting
a resource, the importer walks every field it holds and warns about each one
it didn't read, as `PATH = VALUE is not imported`, so a field Kubernetes adds
later is reported too. A field at its Kubernetes default loses nothing and
says nothing (`restartPolicy: Always`, `dnsPolicy: ClusterFirst`, a port's
`protocol: TCP`, `imagePullPolicy: IfNotPresent`), and neither do metadata,
`status`, selectors and history limits. The ones most likely to hurt get a
sentence on what to do instead:

- a StatefulSet's `volumeClaimTemplates` and every container's `volumeMounts`:
  declare a `[[app.NAME.volumes]]` entry for each mount path, or the data
  lives in the container and is lost when it restarts;
- `imagePullSecrets`: the pull uses the registry credentials configured on
  each node (see `images-and-volumes`);
- `hostNetwork`, `hostPID`, `hostIPC` and a port's `hostPort`: an app always
  runs in its own namespaces;
- `readOnlyRootFilesystem`, `allowPrivilegeEscalation`, `runAsNonRoot` and
  `seccompProfile`: every container runs in its own user namespace with
  Docker's default capabilities, Docker's default seccomp filter and
  no-new-privileges set, whatever the manifest asks, and Reliaburger has no
  read-only root filesystem;
- a Service's `type` other than `ClusterIP`, its `nodePort`s,
  `sessionAffinity` and a headless `clusterIP: None`;
- a Deployment's `strategy.type: Recreate`, and a `maxSurge` or
  `maxUnavailable` given as a percentage (Reliaburger's are counts);
- an HPA metric after the first, its `behavior`, and a first metric that isn't
  a `cpu` or `memory` resource, which is imported as `cpu` at `70%`;
- a sidecar's probes, `securityContext`, ports and everything else a sidecar
  doesn't carry.

Probes fold into Reliaburger's one `[health]` check, which decides
startup, readiness and restart:

| Kubernetes | Reliaburger |
|---|---|
| `readinessProbe` (`httpGet`, `tcpSocket` or `exec`) | the check: `protocol` `http`/`https`, `tcp` or `exec`, with `periodSeconds` as `interval`, `timeoutSeconds`, `failureThreshold` as `threshold_unhealthy` and `successThreshold` as `threshold_healthy` |
| no `livenessProbe` | `restart = false`: as in Kubernetes, failing the check only withdraws the instance |
| a `livenessProbe` on the same handler | `restart_after` = its `failureThreshold` × `periodSeconds`, less the `threshold_unhealthy` intervals Reliaburger takes to withdraw the instance first (at least one interval), so the restart comes when Kubernetes' would |
| a `livenessProbe` on another handler | dropped with a warning: Reliaburger restarts on the readiness check |
| only a `livenessProbe` | the check, with a warning that it now also decides traffic, and `restart_after` worked out the same way |
| `startupProbe` | `startup_timeout` = `initialDelaySeconds` + `failureThreshold` × `periodSeconds` |
| `exec` with `periodSeconds` under 5 | `interval = 5`, with a warning: exec checks run at most every five seconds |
| no probes, with a port | no `[health]`: the app gets the implicit TCP check on its `port`, so it's routed once the port accepts rather than once its process starts (from 0.4.0), and never restarted for it |

The rest of the usual ones:

- a job's extra containers: a job runs only the first;
- pod volumes and `fsGroup`: declare Reliaburger volumes instead. A `hostPath`
  volume that isn't a device gets a warning of its own, because its replacement, a hand-written
  `source`, needs the `host-exec` permission and a `[storage]
  allowed_host_paths` entry on every node that runs it (see
  `images-and-volumes`);
- `tolerations`, `affinity` and `topologySpreadConstraints`;
- a gRPC probe: run `grpc_health_probe` as an exec check instead;
- a `livenessProbe` on another handler than the `readinessProbe`;
- `lifecycle.postStart`, a `sleep`, `httpGet` or `tcpSocket` preStop (a node
  already withdraws and drains an instance before it signals it), and a
  `stopSignal` Reliaburger doesn't accept, such as `SIGKILL`;
- `env` from `valueFrom`: set the value, or encrypt it with
  `relish secret encrypt` (see `security`);
- `envFrom`: a ConfigMap in the same input and namespace is copied into `env`
  (explicit `env` entries win, as in Kubernetes), which is reported because
  later changes to the ConfigMap no longer reach the app. A Secret, or a
  ConfigMap that isn't in the input, is named in a warning;
- ConfigMaps nothing reads with `envFrom`, and every Secret: move their values
  into `env` or `config_file`;
- a Job's `completions`, `parallelism`, `completionMode` and
  `podFailurePolicy`: a job runs once per trigger. A Job-wide
  `activeDeadlineSeconds` becomes a per-attempt timeout, and a `backoffLimit`
  above 9 is capped at 10 attempts;
- in a job's pod: `workingDir`, `runAsUser`, `runAsGroup`, `nodeSelector` and
  init containers;
- a CronJob's `suspend`, `concurrencyPolicy`, `timeZone` (schedules run in
  UTC) and `startingDeadlineSeconds`;
- extra Service ports and port remapping.

Kubernetes names are unique per namespace, so the importer keys everything by
namespace and name: a Service, Ingress, HPA or ConfigMap only ever matches
workloads in its own namespace. Two apps or jobs with the same name in
different namespaces can't share a TOML key, so the second becomes
`[app.NAMESPACE-NAME]` or `[job.NAMESPACE-NAME]`, with a warning. Report lines
for anything outside `default` read `Kind/namespace/name`.

## Keep the TOML

`relish import` writes the converted config to stdout, so you can review it,
commit it and apply it like any other file:

```sh
relish import -f deployment.yaml -f service.yaml > app.toml
relish import -f deployment.yaml --strict      # exit 1 if anything is approximated or dropped
```

`--strict` is meant for CI: it fails when the report has any warning or any
dropped resource, and the error says how many of each.

`relish export -f app.toml` goes the other way, printing Deployments (or
DaemonSets), Services, Ingresses, HPAs, Jobs, CronJobs and Namespaces as
multi-document YAML. Containers keep their `command`, `args`, `workingDir`
and `runAsUser`/`runAsGroup`; a job's `max_attempts` becomes `backoffLimit` and
`task_timeout_secs` the pod's `activeDeadlineSeconds`. A scheduled job's
`overlap` becomes the CronJob's `concurrencyPolicy` (`allow` → `Allow`,
`forbid` → `Forbid`); an omitted `overlap` still exports as `Forbid`, because
that's Reliaburger's default and Kubernetes' is `Allow`. It reports what it
can't express: firewall and egress rules on apps and jobs, process workloads,
`run_before`, an app's, a sidecar's or a job's `pids`, a job's `replay_unknown`, and for now health checks,
metrics, volumes, config files and placement. Init containers export as
ordinary ones named `init-0`, `init-1` and so on, before any native sidecars,
with the app's image when they name none and the app's `env` under their own,
because Kubernetes doesn't pass either on. An encrypted env
value exports as the placeholder `ENCRYPTED_VALUE`, and each one is listed as
needing a Kubernetes Secret. A `runtime = "process"` job produces no Job at
all, since Kubernetes needs an image. A `runtime = "shared-runc"` job becomes
an ordinary Job, which starts a fresh Pod for every attempt.

`relish export --strict` is the same CI gate in the other direction: it exits
1 when the report lists anything unsupported or not exported yet, and the
error says how many of each.

```sh
relish export -f app.toml > k8s.yaml
relish export -f app.toml --strict             # exit 1 if anything isn't exported
```

## Coming from Compose

`relish import` reads a Compose file too. It knows one by its top-level
`services:` key, writes the TOML to stdout and the same three-part report to
stderr: what converted, what it approximated and what it dropped.

```sh
relish import -f compose.yaml > stack.toml
relish import -f compose.yaml --strict         # exit 1 if anything is approximated or dropped
relish apply stack.toml
```

It takes one Compose file at a time, and not beside Kubernetes files:
Compose merges `compose.override.yaml` in its own order, and the importer
doesn't guess it. `relish apply` doesn't read Compose directly; give it
`compose.yaml` and it says to import it first. Keep the TOML: it's what you
edit and apply from now on.

Read the report before you apply. A typical stack needs three edits by hand:
a `port` on each database or cache that nothing published (Compose let
other services reach any port), the real value of each `${VAR}` the TOML
still holds, and `relish secret encrypt` for the passwords an `env_file`
put into the TOML as plain text. Relative bind mounts become absolute paths
on the machine you ran the import on, so check they exist on your nodes.

Compose services run images, and images need a container runtime: runc on
Linux, or the quickstart's Linux VMs on macOS (see `getting-started`). A node
started with `--runtime process` runs only host binaries, so applying the
TOML to it fails with `container tasks require the rootful owned Linux
runtime`.

Each service becomes an app named after it. A name that isn't a lowercase
DNS label is lowercased, with `_` and `.` turned into `-`, and the report
says so, because other services now have to call it by the new name. Here's
the database from Docker's WordPress sample:

```yaml
services:
  db:
    image: mariadb:10.6.4-focal
    command: '--default-authentication-plugin=mysql_native_password'
    volumes:
      - db_data:/var/lib/mysql
    restart: always
    environment:
      - MYSQL_DATABASE=wordpress
    expose:
      - 3306
      - 33060
```

```toml
[app.db]
image = "mariadb:10.6.4-focal"
args = ["--default-authentication-plugin=mysql_native_password"]
port = 3306

[app.db.env]
MYSQL_DATABASE = "wordpress"

[[app.db.volumes]]
path = "/var/lib/mysql"
```

The report drops `expose 33060`, because an app has one port.

| Compose | Becomes |
|---------|---------|
| `image` | `image`; a service with `build` and no `image` is dropped whole |
| `entrypoint` | `command` |
| `command` | `args` (a string is split as a shell would) |
| `environment`, `env_file` | `env`; `environment` wins, and env files are read relative to the Compose file |
| `ports`, `expose` | `port`: the first TCP container port |
| a named or anonymous volume | `[[app.NAME.volumes]]` with a managed directory |
| a bind mount | `[[app.NAME.volumes]]` with `source`, made absolute against the Compose file's directory |
| a `healthcheck` that runs `curl` or `wget` on a local URL | `[app.NAME.health]` probing that URL over HTTP, with `interval`, `timeout`, `retries` and `start_period` |
| any other `healthcheck` (`pg_isready`, `redis-cli ping`) | an `exec` check running the same command in the container: `CMD` as written, `CMD-SHELL` or a string through `/bin/sh -c` |
| `deploy.replicas`, `scale` | `replicas` |
| `deploy.mode: global` | `replicas = "*"` |
| `working_dir` | `working_dir` |
| a numeric `user` such as `"1000:1000"` | `run_as_user` and `run_as_group` |
| `stop_signal`, `stop_grace_period` | `stop_signal`, `stop_grace` |
| a service another waits for with `condition: service_completed_successfully` | `[job.NAME]` with `run_before` naming the apps that wait |

That last row is the one ordering Reliaburger has between workloads: a
`run_before` job must succeed before its app's new revision goes out (see
`deploy-an-app`). It's what a migration service in Compose is for. The job
runs the service's entrypoint and command as one argv, so a `command`
without an `entrypoint` gets a warning: a job's command replaces the image's
entrypoint. A `run_before` job gets one attempt unless it sets
`max_attempts`, and nothing makes it wait for the database, so a migration
that `depends_on` one needs `max_attempts` (up to 10) or a retry loop of its
own; the report says so.

The approximations, each a line in the report:

- a published host port: inside the cluster, call the app `NAME:PORT`; from
  outside, add `[app.NAME.ingress]` for HTTP (see `networking`);
- a service with no `ports` or `expose`: Compose lets other services reach it
  on any port, but Reliaburger routes only to an app's `port`, so a database
  needs `port = 5432` (or its own) added by hand;
- a bind mount: the directory must exist on every node that may run the app,
  and each node must list it in `[storage] allowed_host_paths` (see
  `images-and-volumes`);
- a named volume two services share: each app gets its own directory, so
  share a host directory instead;
- `:ro` and `read_only`: Reliaburger mounts volumes read-write;
- an env file: its values are now plain text in the TOML, so encrypt the
  secrets with `relish secret encrypt`;
- a health check: a `curl` or `wget` of a local URL becomes an HTTP probe
  from the node, which is cheaper than a process; anything else runs in the
  container as an exec check, at least every 5 seconds. Compose probes
  every 30 seconds by default, so the importer writes `interval = 30` when
  the file gives none. Compose never restarts a container for failing its
  check, so the import sets `restart = false`: it's withdrawn while it fails.
  `start_period`, in which Compose doesn't count failures, becomes
  `startup_timeout`, plus the `retries` intervals Compose allows after it;
- `restart: "no"` and `on-failure`: Reliaburger restarts an app whenever it
  exits, so a one-shot task belongs in a `[job.NAME]`;
- a `container_name` other than the service's name;
- `${VAR}` and `$VAR`: the importer doesn't interpolate, because it can't see
  the shell or `.env` that `docker compose up` would. The TOML keeps the text
  as written and the report names every string that uses one. `$$` becomes
  `$`, as in Compose.

And what's dropped, each by name and with what to do instead:

- `depends_on` with `service_started`, `service_healthy` or the list form:
  Reliaburger starts apps independently, routes to a dependency only once
  its health check passes, and restarts a dependent that exits, so the
  dependent must retry until the dependency answers;
- networks other than `default`, and `network_mode`: every app in a
  namespace reaches every other, and namespaces with `allow_from` separate
  them;
- UDP ports, port ranges and every port after the first;
- `build`: build the image with `relish build` and keep `image`;
- `profiles`: the service is imported and runs with the rest;
- `labels`, including a reverse proxy's routing labels (write
  `[app.NAME.ingress]` instead);
- `deploy.resources`, `mem_limit` and `cpus`: set `cpu` and `memory` by
  hand; the rest of `deploy`;
- `cap_add`, `devices`, `privileged` and `sysctls` (see `security` for
  `[app.NAME.runtime]`), `secrets`, `configs`, `logging`, `tmpfs`, user
  names, `~` paths and anything else Reliaburger has no equivalent for;
- at the top level, `name` (the apps go into the `default` namespace),
  `networks`, `secrets`, `configs` and `include`. Volume `driver_opts` and
  `external` are approximated: the app starts with an empty directory.

`x-*` extension fields and `version` are ignored without a word, because
Compose ignores them too. `<<: *anchor` merges work as they do in Compose.
