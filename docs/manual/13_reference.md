# Reference

The flags, variables, files and ports you'll reach for. `relish help COMMAND`
(or `--help` on any command) is the complete, current list of flags.

## relish global flags

| Flag | Environment | Meaning |
|------|-------------|---------|
| `--endpoint URL` | `RELIABURGER_ENDPOINT` | Bun API to talk to, in place of the saved context's endpoints and their fallback nodes |
| `--token TOKEN` | `RELIABURGER_TOKEN` | API bearer token |
| `--ca-cert PATH` | `RELIABURGER_CA_CERT` | cluster root CA; switches the default to HTTPS |
| `-o`, `--output FORMAT` | | `human` (default), `json` or `yaml`; every command takes it except the nine interactive ones ([machine output](#machine-output)) |

A flag beats its variable. With neither, `relish` uses the saved context,
then `http://127.0.0.1:9117`. Each variable overrides only its own setting,
and an endpoint that names one of the context's nodes still gets the
context's token and CA; any other endpoint never does ([variables and the
saved context](10_security.md#variables-and-the-saved-context)). A context that lists several nodes asks the
one that last answered, then the rest in order, passing over any that
don't accept a connection within 1.5 seconds ([the appliance
chapter](17_appliance.md#claim-them) shows it).

## Machine output

Every command takes `-o json` or `-o yaml` and prints the same facts the
table does, as data, so a script or an agent never parses prose. Warnings and
progress ("Building web...", "downloading ...") go to stderr, so stdout stays
parseable; where a command has warnings worth keeping (`lint`, `fault list`),
they're in the data too. A command that changes something reports what it
did, not just that it worked.

Reading the cluster:

| Command | What `-o json` prints |
|---|---|
| `status` | the agent envelope (`relish.agent/v2`): `data.verdict`, `data.problems`, `data.lines`, `data.wtf` and `data.summary` (the `GET /v1/cluster/summary` answer), with `next` steps |
| `apps` | one row per app: `namespace`, `app`, `state`, `desired`, `running`, `restarts`, `nodes`, `age_seconds`, `reason` |
| `apps NAME`, `apps --instances` | one record per instance: `node`, `id`, `app_name`, `namespace`, `state`, `pid`, `restart_count`, `age_seconds`, `reason`, and its `sidecars` with their state and restarts |
| `nodes` | one record per node: its gossip state and address, `version`, `cpu_percent`, `memory_percent`, `disk_percent`, `allocated`, `cordoned`, `cordoned_by` (a list of `reason` (`operator`, `drain`, `upgrade`, `os_rollout` or `fault`) and `set_by`, empty when it isn't cordoned), `disk_pressure` and `unanswered`; an empty list on a standalone node |
| `logs` | one object per line (JSON Lines): `at`, `node`, `instance`, `stream`, and the line in `text`, an `untrusted` object |
| `events` | `events`, each with its `message` in an `untrusted` object, and `warnings` for the members that didn't answer |
| `inspect` | `desired` (or `desired_error`; each app with its `last_rehearsal` when it has one), then each node's `answer`: its `instances`, or the `reason` it's missing |
| `routes` | the list of routes |
| `logs-search` | the rows, as one list |
| `batch watch` | one summary per line (JSON Lines), once a second until the run ends |
| `batch logs` | `run`, `index` and the task's kept `output`, an `untrusted` object |
| `snapshot list`, `snapshot create` | the node's snapshot records |
| `snapshot list --from` | one record per manifest, newest first: `manifest` (its key), `created_at`, `node`, `volume_path`, `snapshot`, `archive_bytes`, `cluster` and `written_by`, or `manifest` and an `error` with its `code` and `message` when it can't be read. Every string came from the bucket unauthenticated, so each is an `untrusted` object with origin `archive_manifest` |
| `snapshot rehearsals` | one rehearsal record per line of the listing, newest first: `id`, `namespace`, `app`, `lease_id`, `scratch_namespace`, `node`, `requested_by`, `owner_id`, `lease_expires_at_unix_ms`, `copy_digest` (the SHA-256 of the copy's spec as the council wrote it), `started_at_unix_ms`, `finished_at_unix_ms`, `from`, `archives` (`volume`, `manifest`, `taken_at_unix_ms`), `validation` (`kind`: `command` with its `program` and the `sha256` of its whole command line, never its arguments, or `health`), `outcome` (`status`: `running`, `passed`, or `failed` with `code` and `reason`), `timings` (`restore_ms`, `start_ms`, `validate_ms`, `cleanup_ms`), `cleanup` (`status`: `pending`, `confirmed`, or `unconfirmed` with a `reason`) and `untested` |
| `upgrade check` | `running`, `latest`, each node's `platform`, a `verdict` (`up_to_date`, `available`, `needs_fresh_cluster`, `no_artefact_for_node`, `no_artefacts`), the `reason` behind a verdict that blocks, and the `command` to run when one is available |
| `upgrade plan` | the `stages` in order, with `estimated_secs` |
| `upgrade status` | `scope` (`cluster` or `node`) and the run record as the node keeps it, under `state` |
| `verify` | the `verdict` (`verified`, `mismatch`, `unknown`), the `reasons`, each node's and `relish`'s `sha256`, `published_sha256`, `hash` and `signature` checks, the `metadata` sources and the `trusted_keys` |
| `secret pubkey` | `public_key`, and the `namespace` it belongs to |
| `exec` | `instance` and `node` it ran on, `exit_code` and the command's `output`, an `untrusted` object; relish still exits with that code. Always the one-shot exec: `-i` and `-t` are refused |
| `port-forward` | once it listens: `local_address`, `namespace`, `app`, `instance`, `node` and `port`; then it serves until stopped |

Changing it:

| Command | What `-o json` prints |
|---|---|
| `stop`, `delete`, `release` | `action` (`stop_requested`, `delete_requested`, `released`), `app`, `namespace`, `forced` |
| `rollback` | the `app`, its `namespace`, and whether it was `forced` |
| `apply`, `apply --rerun-jobs`, `batch`, `run` | the node's answer: `created` and `instances`, or `batch_id` and its counts; `apply --dry-run` prints the plan |
| `apply --wait` | the `relish.agent/v2` envelope with `command: "apply"`: `data.ready`, each app's counts, phase, `reason` and `failing` health checks under `data.apps`, and `next`; exit 1 when an app wasn't ready in time |
| `apply --build` | the same envelope, with `stages`: `reached`, how long each stage `took`, `image_count`, `images` (the first 20, as `build` prints them), `rolling_out_count`, `rolling_out` (the first 20 apps whose digest changed: `app`, `namespace`, `image`, `was`, `now`) and `first_failure` (`stage`, `what`, and a failed build's `output`, an `untrusted` object). It's under `data`, or under `error` when the build or the apply failed. Without `--wait`, `data` also has `applied` and `jobs`; with `--dry-run`, it's the plan with a `would_build` list |
| `batch replay`, `batch cancel` | `run` and the `change` (`replay_acknowledged`, `cancelled`) |
| `fault <type>` | the fault, with any it created on other nodes under `routed` |
| `fault list`, `fault clear` | `faults` and `warnings`; the node's `message` |
| `fault scenario` | each step's `outcome` once the run ends; with `--dry-run`, the timeline |
| `snapshot restore`, `snapshot delete` | the `change`, `app`, `namespace` and `snapshot` |
| `snapshot restore --from` | the restore's move record, as `move status ID` prints it, with `mode: "restore"` and a `restore` object: `from`, each volume's `archives` (`volume`, `manifest`, `size_bytes`), `home_off` (the node `--node-is-off` named), `app_stopped`, `writer_lease_until_unix_ms` (while an app with a standby waits for its home's writer lease to run out, by the leader's clock), and, once it has failed, the reader's `failure` code |
| `snapshot rehearse` | the finished rehearsal record, as `snapshot rehearsals` prints each; relish exits non-zero when its `outcome` is `failed` |
| `images delete` | the `repository` and `tag` |
| `build` | each image built: its `name`, `build_id`, `context_digest` and `image`, and the `platforms` it was built for, with `platforms_from` (`config`, `cluster` or `fallback`) and `platforms_reason` |
| `sign` | the `image`, the `digest` it signed and the cluster's `message` |
| `gitops set`, `gitops disable` | whether GitOps is `enabled`, and the `config` file |
| `policy delete` | the policy `deleted` |
| `secret rotate`, `token revoke` | the node's `message` |
| `cluster export` | the `directory`, its export `format`, the `files` written, the counts `exported`, `sealed_to` and `sealed_secrets`, and `left_out`: each `kind`, its `reason` and `items` |
| `cluster import` | the `directory`, the counts `imported`, how many `secrets` it sealed to this cluster's keys, and the export's `left_out` |
| `token create`, `token rotate`, `join-token create` | the new `token`, with its name, role, scope and expiry |
| `join-token list` | `join_tokens`: each one's `id`, `node_id`, `expires_at` and whether it was `consumed`, never the token |
| `join-token revoke` | the `node_id` and how many tokens were `revoked` |
| `identity rotate-signing-key` | the new `key_id`, the `retiring_key_id` and when it stops verifying, `retire_after` |
| `ca rotate` | the `role`, the `stage` (`begun`, `finalised`) and the council's `message` |
| `upgrade start` | `scope`, `target_version`, `upgrade_id`, `already_running` with its `detail`, and `left_out`: the down members it didn't include, each `node_id` and gossip `state` |
| `upgrade rollback`, `resume`, `abort` | the `change`, and the version or upgrade it was about |
| `council recover`, `council re-enrol` | what was restored or removed, and the epochs |
| `decommission-node` | the retirement record |
| `cordon`, `uncordon` | the `node`, whether it's still `cordoned`, and `cordoned_by`, as `nodes` prints it |
| `drain`, `drain status` | the drain: `node`, `phase` (`draining`, `drained`, `timed_out`), `set_by`, `owner` (`{"kind": "operator"}`, or `{"kind": "os_rollout", "rollout_id": ...}` for a node an OS rollout is draining), `started_at_unix_secs`, `deadline_unix_secs`, `force`, and the replicas it's `moving`, the ones `waiting` because no other node can take them (each with the scheduler's `reason`, and the `required` labels when they're the reason), the `blocked` ones with their `blocker` (`managed_volume`, `host_path`), the ones it `stopped` (each with its `blocker`, which is `no_node` for a replica that was waiting, and `reason`, the scheduler's reason for a `no_node` stop and null otherwise), the daemon copies that `stays`, the `jobs` still holding work there, the replicas the node is still `stopping` after they moved or were forced, `job_chunks_running` (the job chunks the node says it still runs, held ones and requeued ones it's still stopping, as a list with one entry per run: `batch_id`, `job` (the job's name, or null for a bare task array) and `chunks`; empty when it runs none), and `awaiting_report` when there's no fresh report or task-sync answer from the node yet; `drain` prints it when it stops following |

On your machine:

| Command | What `-o json` prints |
|---|---|
| `lint` | `apps`, `jobs`, `warnings` and `advice` |
| `compile` | the `files` merged, the `warnings`, and the merged `config` |
| `diff` | `added`, `modified` and `removed`, each with its `field_changes` |
| `fmt` | the `path` and the `result` (`formatted`, or `ok` with `--check`) |
| `import`, `export` | the converted `config` or `manifests`, and the `report` of what was approximated or dropped |
| `secret encrypt` | the `encrypted` value |
| `init`, `join` | the files written and the root CA `fingerprint` |
| `ca backup`, `ca verify` | the backup's `cluster`, `fingerprint` and `expires_at` |
| `sign keygen`, `dev keygen`, `secret keygen` | where the private key is, and the `public_key` |
| `setup --quickstart`, `setup --ssh` | what it built: the `nodes`, `api`, `app`, the `context` file, `back_up` and `root_backup`, `stages` with their `seconds`, `next`, `teardown` and `warnings`; progress goes to stderr. `setup --ssh` prints it as an agent envelope (command `setup ssh`): those facts in `data`, `next` and `warnings` beside it, and a failure as `error` with the code `setup_stopped` (rerun to resume), `usage`, `host_key_unknown` (rerun with `--accept-new-host-keys` once a person has checked the fingerprint; only when unknown keys are the only problem) or `host_key_changed` (no flag accepts it). Over SSH, each node has its `host_key`: its `fingerprints` (`SHA256:...`, as `ssh-keygen -l` shows them) and whether this run `newly_accepted` it |
| `setup --ssh MACHINES --remove` | an agent envelope: whether it was `confirmed`, each machine's `result` (`removed`, `clean`, `would_remove` or `failed`), what it `found` and its `host_key` (as setup's), and whether this machine's state for the cluster was `deleted` or `kept` (`local`); without `--yes` it changes nothing, and `next` is the command with `--yes`. A refused host key fails with `host_key_unknown` or `host_key_changed`, as setup's does |
| `local`, `dev create`, `dev status`, `dev stop`, `dev start`, `dev destroy` | each node and its state, or what the command did to it |
| `dev test`, `dev disk`, `dev clean` | whether the run `passed`; the build VM's report as `output` |
| `dev sign-binary`, `dev countersign-binary` | the `signature` file and the binary's `sha256` |
| `manual examples` | the files `written` |
| `uninstall` | what was `removed` and `kept`, and the `notes` |

`top`, `history`, `events`, `audit`, `wtf`, `path`, `test` and the other
read commands print the same records as their tables.

A secret never appears in the output unless the command exists to hand it
over. `token create`, `token rotate` and `join-token create` print the new
token once, in `token`, exactly as their plain output does: the cluster keeps
only its hash, so this is the only time anyone sees it. Treat the JSON as you
would the token. Everything else names where a secret is (`init`'s
`master_key`, `sign keygen`'s `path`), never the secret itself, and `secret
encrypt` never echoes the plaintext.

Nine commands refuse `-o json`, exit `2` and say they're interactive: `tui`,
`dashboard`, `manual` (the reader and `--web`), `source`, the guided `setup`,
`dev shell`, `machines claim`, `machines logs` and `netboot`. They take over
the terminal or a browser, ask their questions as they go (`machines claim`
asks you to compare each machine's claim key with its console), or serve or
listen until stopped (`netboot`, `machines logs`), so there's nothing to print as data. Bare `relish -o json` is
`relish -o json tui`, so it refuses too. `setup --quickstart` and `setup
--ssh` aren't among them: they never ask, so they print what they built, and
an agent that ran them can quote it. `exec` isn't one of them either: with
`-o json` it runs a command once, with no stdin and no terminal, and prints
what it said, where a person at a terminal gets the output as it comes. It
takes a deployer token with `exec` permission on the app, so an agent with a
read-only token reads an app's configuration with `relish agent spec APP`
instead. Nor is
`port-forward`: it prints where it listens and what it reaches, as data, then
serves until it's stopped. `-f` on
`logs` refuses `-o json` until a followed line carries its time and stream.

## Looking at the cluster

Three commands answer "is it all right?" at three depths:

| Command | Flags | What it shows |
|---|---|---|
| `relish status` | `--quick` skips `wtf`'s checks (otherwise run with a 2 s budget); `--check` sets the exit code from the verdict; `-n`/`--namespace NS` counts only that namespace's apps | one screen: a verdict (`HEALTHY`, `DEGRADED` or `DOWN`), then one line per part of the cluster, each needing attention ending in the command that shows the detail |
| `relish apps [NAME]` | `--namespace NS`, `--unhealthy` (any instance not ready), `--node NODE`, `--instances`, `--spec` (with `NAME`) | one row per app, problems first, then why each isn't fully running; with `NAME` or `--instances`, one row per instance with its state (`starting`, `ready` and `not-ready` for the health phases, with how long and why under a starting or not-ready one), PID, restarts and age, and its sidecars under it; with `NAME --spec`, the spec the cluster runs as TOML: plain configuration values are shown; secret values (by name or shape) read `[redacted]` (a read-only token may; `-o json` lists each in `redacted` with a reason) |
| `relish nodes` | `--unhealthy` (not alive, cordoned, under disk pressure or not answering) | one row per node: gossip state, council seat, leader, version, CPU, memory and disk use, and what the scheduler allocated |

An app's state in `relish apps` is, worst first, `down` (it wants replicas
and none run), `degraded` (some run), `unknown` (a node didn't answer, so what runs there
isn't known), `running` or `stopped` (it wants none). A node
that didn't answer is a warning on stderr for `apps`, and a line under the
table for `nodes`. On `status`, a section a node didn't answer for ends in
`partial (2 of 3 nodes)`, one it couldn't read says `unknown:` and the reason,
and one a scoped token can't see says `not visible to a scoped token`.

`relish wtf` goes one level deeper than `status`, at three lengths:

| Command | Flags | What it shows |
|---|---|---|
| `relish wtf` | none | one row per check, worst first: its status (`critical`, `warning`, `unknown` or `ok`) and, for one that isn't OK, its first problem in a line; then the counts |
| `relish wtf` | `--short` | the counts, then each finding that isn't OK on one line with its `next:` step; just the counts when all is well |
| `relish wtf` | `--explain` | every check over several lines: what it found, what exactly it tests, the thresholds that decide it, a manual link and the `relish manual` chapter |

`--short` and `--explain` can't be combined; both work with `--app` and
`--watch`, and `--output json` or `yaml` refuses them, since the machine
report always carries everything (see [diagnostics](07_diagnostics.md#three-ways-to-read-it)).

## Cluster limits

| Limit | Value | At the limit |
|---|---|---|
| Retired node identities | 65,536 | `relish decommission-node` is refused with `retired identity limit reached`; retired names are permanent, so nothing frees one. `relish council status` shows the count and `relish wtf` warns from 90% |

## Environment variables

| Variable | Read by | Meaning |
|----------|---------|---------|
| `RELIABURGER_HOME` | relish, installer | local state directory (absolute; default `~/.reliaburger`) |
| `RELIABURGER_ENDPOINT`, `RELIABURGER_TOKEN`, `RELIABURGER_CA_CERT` | relish | see above; empty counts as unset, and commands that save a context warn when these override it |
| `RELIABURGER_VERSION`, `RELIABURGER_RELEASE_BASE_URL` | installer | release to install, and where from |
| `RELIABURGER_NO_MODIFY_PATH` | installer | `1` leaves your shell config alone |

Registry passwords come from whatever variables you name in
`[[images.external_registries]] password_secret`. Object-storage exports and
backups use each backend's standard credential variables.

## bun flags

| Flag | Default | Meaning |
|------|---------|---------|
| `--config PATH` | none (all defaults) | node config file |
| `--listen ADDR` | `127.0.0.1:9117` | API listen address |
| `--runtime NAME` | `auto` | `auto`, `process`, `runc`, or `mixed` (Linux); `apple` is accepted only to refuse it with what to run instead |
| `--cluster` | off | form or join a cluster using `[cluster]` |
| `--compatibility` | | print the protocol and state formats this binary supports |

Linux `--runtime mixed` enables both container and host backends. Auto may
select both; explicit `--runtime runc` selects containers only. Restarting a
node from `runc` to `mixed` (or `auto`) keeps its running containers: Bun
adopts each one through runc. A node with running image apps can't yet switch
from `process` to `mixed` (#827). Jobs choose
`runtime="runc"` (default), `runtime="process"` or `runtime="shared-runc"`.
Process jobs refuse images and container jobs refuse host exec/script fields.

On an appliance, two more subcommands run beside the agent, each as its own
systemd service (`relish manual appliance`):

| Command | What |
|---------|------|
| `bun appliance prepare` | prepare the node from its seed: install a create seed's files, or enrol and fetch the master key, then write `node.toml`. With no seed, wait to be claimed |
| `bun appliance console` | the node's read-only dashboard on its terminal (tty1 on an appliance): status and the claim key while it's unclaimed, then metrics, workloads, the cluster, versions and logs |

Two more are for an operator on a stopped node, as root. A stop keeps
Bun's eBPF hooks pinned in `/sys/fs/bpf/reliaburger-<hash>`, so its workloads
stay isolated until the next Bun adopts them; these are how they go away
(the [Linux servers guide](https://github.com/reliaburger/reliaburger/blob/main/docs/linux-servers.md#10-removing-reliaburger-from-a-server)
has the whole removal):

| Command | What |
|---------|------|
| `bun retire` | remove this node's pinned eBPF hooks and maps, before deleting its data directory. Takes `--config`, or `--data DIR` for the data directory (then the cgroup comes from the data directory's own ownership record). Refuses while Bun runs on it; afterwards Bun won't start on that data directory again. `relish setup --ssh --remove` runs it |
| `bun cleanup --orphans` | list every Bun pin directory on the host as live, stopped, orphaned (its data directory is provably gone), unverifiable (it can't be seen, for example because its disk is unmounted) or unrecorded, and remove only the orphaned ones, after asking; `--yes` doesn't ask. Each owner's record is in `/run/reliaburger/kernel-owners` |

Host workloads require an explicit allowlist and `mount_isolation = false`;
CPU/memory limits and container egress enforcement remain unavailable to them.
While no API token exists, Bun refuses any `--listen` address that isn't a
loopback IP.

In a cluster, `--listen` must cover the node's `[network] advertise_address`:
`0.0.0.0` (or `[::]`) or that address itself. Peers call the API there, and
so does the node's own image pull, which asks the leader. A loopback
listener on a routable node fails every image pull, so Bun warns at start-up
and `relish wtf` reports `api-listen-misses-advertise`. On a first node
that's expected until its first API token exists; then restart it with
`--listen 0.0.0.0:9117`.

## Ports

| Port | What | Config |
|------|------|--------|
| 9117 | Bun API, web dashboard | `bun --listen` |
| 9443 | gossip | `[cluster] gossip_port` |
| 9444 | Raft | `[cluster] raft_port` |
| 9445 | state reporting | `[cluster] reporting_port` |
| 5050 | Pickle registry | `[images] registry_port` (same on every node) |
| 80, 443 | ingress, when enabled | `[ingress] http_port`, `https_port` |
| 53 | `.internal` DNS, when enabled | `[dns] listen` |
| 9119 | an unclaimed appliance's claim API (TLS, its claim key) | fixed; closed once it's claimed |

`relish netboot`, on the machine that serves the appliance images, listens on
UDP 67 (ProxyDHCP; not with `--mode-dhcp-proxy`), UDP 4011 (ProxyDHCP), UDP 69
(TFTP) and TCP 8080 (HTTP, `--http-port`).

On a clustered Linux node, Bun's perimeter firewall drops 9117, 9443–9445 and
the host ports it has published (not the rest of the range) for anyone but
cluster members, `[security]
bootstrap_peers` (API and cluster ports) and `[security] operator_cidrs` (API
port only). Loopback is always allowed.

A laptop cluster forwards `127.0.0.1:19117`–`19119` to each node's API,
`localhost:18080` to node 1's ingress and `localhost:15050` to its registry.
`relish setup --quickstart --api-port --ingress-port --registry-port` moves
them.

## Files on your machine

Everything the installer and the quickstart write lives in `~/.reliaburger`
(or `$RELIABURGER_HOME`):

| Path | What |
|------|------|
| `bin/relish` | the CLI (`~/.local/bin/relish` links here if that's on your `PATH`) |
| `context.json` | the current cluster's endpoints, CA path and admin token (mode 0600): the laptop cluster's, or a bare-metal or `setup --ssh` cluster's, node 1 first and every other node after it to fall over to, with the node that last answered, once `relish cluster create --bare-metal`, `relish machines claim --create` or `relish setup --ssh` saves it (they leave another cluster's working context in place, and replace one whose CA certificate is gone) |
| `root-backup-keys/` | the age identities that open each cluster's root CA backup; keep a copy offline, since the root CA key has no other copy |
| `clusters/NAME/` | a laptop cluster's state, node configs and `timings.json` |
| `clusters/NAME/security/` | its master key, admin token and CA (`identity/root-ca.crt`) |
| `cache/` | downloaded guest images and Linux binaries |
| `tools/`, `lima/` | the private Lima install and its VMs |

A bare-metal cluster's own files go in the directory you name to `relish
cluster create --bare-metal` or `relish machines claim --create`:

| Path | What |
|------|------|
| `secrets/master.key` | the cluster's master key: back it up, since `relish council recover` needs it |
| `secrets/admin.token` | the admin token the saved context uses |
| `secrets/security-bootstrap.json`, `secrets/identity/` | node 1's bootstrap material and identity |
| `root-ca.crt` | the cluster's root certificate, which the context trusts |
| `root-ca-backup.age` | the root CA key, sealed to an identity in `~/.reliaburger/root-backup-keys/` |
| `fleet.json` | the cluster's machines, which `relish image seed` and `relish machines claim` read to add more |
| `stick/seeds/<mac>.seed` | a seed per machine, for an `RBSEED` stick |

`relish local destroy --yes` removes a cluster's VMs, credentials and state
and keeps the cache; `relish setup --ssh MACHINES --remove --yes`
does the same for a cluster built over SSH, once every
machine is clean. After that, `relish local status` answers `no local
cluster named "laptop"` and exits `5` (see [exit codes](#exit-codes)). `relish uninstall` then removes the CLI, the tools, the
cache and the Lima home (plus `context.lock` when no `context.json` is left),
and leaves anything else under `~/.reliaburger`.

## Job commands and identities

| Command | Purpose |
|---------|---------|
| `relish jobs` | Bounded run summaries, backlog and accepted rates |
| `relish jobs --definitions` | Definitions, revisions and durable UTC schedules |
| `relish run --batch NAME --image IMAGE -- COMMAND` | Indexed run, count one by default |
| `relish run --batch NAME --count N --schedule "0 3 * * *" --image IMAGE -- COMMAND` | Register a durable array schedule |
| `relish batch watch ID` | Counts, queue, accepted rates and duration buckets |
| `relish batch results ID --index N` | One accepted task outcome |
| `relish batch logs ID --index N` | Retained head/tail output |
| `relish logs NAME --namespace NS --instance run-ID` | Singleton log stream selected by run |
| `relish batch cancel ID` | Cancel one run or all profiles in its parent |
| `relish batch replay ID --node NODE --grant-digest DIGEST --acknowledge-side-effects` | Acknowledge repeated effects for exact unknown grants |
| `relish run --batch …`, `relish batch FILE`, `relish batch submit FILE` with `--idempotency-key KEY` | Retry an uncertain submission without admitting it twice |

Use returned IDs; physical executor slots can be reused.

## App fields

An `[app.NAME]` table takes these fields. Unknown fields are refused, and so
is a field the node can't honour; nothing is silently dropped.

| Field | Meaning |
|-------|---------|
| `image` | OCI image. Not with `exec` or `script` |
| `exec`, `script` | Host binary or inline script: a process workload (needs the node's `[process_workloads]` allowlist) |
| `command`, `args` | Replace the image's entrypoint and its default arguments (`args` only with an image) |
| `working_dir` | Absolute working directory inside the container; image apps only |
| `run_as_user`, `run_as_group` | Container uid and gid, inside its user namespace; refused on `exec` and `script` apps |
| `replicas` | A count from 1 to 10000, or `"*"` for one per node. Default 1 |
| `port` | Port the app listens on; published on the node and in service discovery |
| `cpu`, `memory` | Request–limit ranges, such as `"250m-1000m"` and `"256Mi-512Mi"` |
| `pids` | Most processes and threads the container may hold at once (`pids.max`), 1–32768. Default 4096 for an image app, its init containers (which share its limit) and each sidecar; refused on `exec` and `script` apps, and on a rootless node |
| `gpu` | Refused above 0 until GPU support lands ([#359](https://github.com/reliaburger/reliaburger/issues/359)) |
| `env` | Environment variables: plain, encrypted (`ENC[AGE:...]`) or from a secret provider (`PROVIDER[name:path]`, see `security`) |
| `namespace` | Namespace; `default` when omitted |
| `owner` | The name of the API token of the controller that manages the app. Only that token or an admin may set it; `relish apply` and GitOps then leave the app alone, and `relish release` hands it back (see `writing-a-controller`) |
| `health` | `protocol` (`http`, the default, `https`, `tcp` or `exec`), `path` (`http` and `https` only, and required there: starts with one `/`, no whitespace; a query string is fine), `command` (`exec` only, and required there: run inside the instance with its environment, passing on exit 0; on an `exec` or `script` app its program must be in `allowed_binaries`), `port` (default: the app's `port`), `interval` (10 s; at least 5 s for `exec`), `timeout` (5 s or `interval`, whichever is shorter; at most `interval`, and at most 60 s for `exec`), `startup_timeout` (300 s, or `initial_delay` plus `timeout` if longer; at least that), `threshold_unhealthy` (3 failures before traffic stops), `threshold_healthy` (1 pass before traffic starts again), `restart_after` (60 s, or `interval` if longer; at least `interval`), `restart` (`true`; `false` never restarts on health and refuses `restart_after`), `initial_delay` (0 s). No zeros; `interval`, `initial_delay`, `startup_timeout` and `restart_after` at most 86400 s |
| `[[init]]` | `image` (default: the app's), `command` and `env` (on top of the app's; plain or `PROVIDER[name:path]`, no encrypted values); runs before the app with its env and mounts |
| `[[sidecar]]` | `name` (a DNS label), `image` (default: the app's), `command`, `args`, `env` (on top of the app's; no encrypted values), `cpu`, `memory`, `pids` (default 4096), and its own `stop_signal`, `stop_grace`, `pre_stop` and `pre_stop_timeout`, as an app's. Runs beside each instance in its network namespace, after the init containers and before the app, and stops after it. Restarts on its own with a backoff up to a minute, and is adopted across a Bun restart. `relish apps NAME` lists it under its instance. Its requests add to the app's. Needs rootful runc; refused on `exec` and `script` apps. Held to the app's `egress` allowlist and namespace |
| `[[config_file]]` | `path` and exactly one of `content` (a per-instance read-only copy) or `source` (a node file, allowlisted); not on `exec` or `script` apps |
| `[[volumes]]` | `path`, and `source` (a node directory, allowlisted) or a managed volume with optional `size`; not on `exec` or `script` apps. A `size` needs root, and can't change once the volume exists |
| `placement` | `required` and `preferred` node labels, `key=value`; `strategy`, `"spread"` (default: the emptiest node first) or `"pack"` (the fullest first); the resilience goals `relish wtf` checks, `survive_node_loss = true` and `spread_across = "LABEL"` ([if a node dies](07_diagnostics.md#if-a-node-dies)) |
| `deploy` | `strategy` (`rolling` or `blue-green`), `max_surge`, `max_unavailable`, `drain_timeout` (at most `"1h"`), `health_timeout` (default: a written `[health] startup_timeout`; 300 s for an app with a `port` and no `[health]`; else 60 s or the time the check needs to pass once if longer; long enough for `threshold_healthy` passes from `initial_delay`; at most `"24h"`), `auto_rollback`, `max_failed_probes` (at least 1; default: not set; [give up on a new version early](01_deploy-an-app.md#giving-up-on-a-new-version-early)) |
| `stop_signal` | The signal a stop sends: `SIGTERM`, `SIGINT`, `SIGQUIT`, `SIGHUP`, `SIGUSR1`, `SIGUSR2` or `SIGWINCH`. Default: the image's `STOPSIGNAL`, else `SIGTERM` |
| `stop_grace` | Time to exit after that signal before the kill, `"1s"` to `"1h"`. Default: the deploy's `drain_timeout`, or 10 s for a plain stop. When Bun shuts down, every stop on the node shares 20 s |
| `runtime` | A `[app.NAME.runtime]` table: `capabilities` to add, namespaced `sysctls` and `devices` (`path`, `permissions`). Each needs the node's `[runtime]` allowlist and, from a token with a `[permission]` block, `host-exec`; not on `exec` or `script` apps (see `security`) |
| `pre_stop`, `pre_stop_timeout` | A command run inside each instance before its signal, and its bound (default 30 s, at most an hour). A failure is logged, never fatal. On `exec` and `script` apps it runs on the host and needs an absolute, allowlisted path |
| `autoscale` | `metric` (`cpu` or `memory`), `target`, `min` (at least 1), `max` (at most 10000), `evaluation_window`, `cooldown`, `scale_down_threshold`. Removing it returns the app to `replicas` |
| `ingress` | `host`, `path`, `tls` (`cluster`, `explicit` or `none`), `websocket`, `rate_limit_rps`, `rate_limit_burst`, `idle_timeout` (60s; how long the app may send nothing before its response head or between chunks, at most 1h; past it, 504 or a cut stream), `max_request_body` (the node's `max_request_body_bytes`, which is also its ceiling; past it, 413) |
| `firewall` | `allow_from`: apps (or `namespace/app`) allowed to connect |
| `egress` | `allow`: outside destinations the app may reach. `allow_franchise` is refused |
| `metrics` | `port` (default: the app's) and `path` (default `/metrics`) to scrape |
| `standby` | A `[app.NAME.standby]` table with `max_loss`, `"3m"` to `"24h"`: a second node keeps a copy of the app's managed volumes, and an automatic failover onto it never loses more than that (see `images-and-volumes`). Needs one replica, a managed volume, no host path, and nodes with Btrfs volumes; declaring or removing it restarts the app once, changing `max_loss` doesn't. `failover = "manual"` leaves failing over to an operator (see `operations`); the default, `"auto"`, lets the leader fail it over once its node has been dead two minutes |
| `restarted_at` | When an approved `restart` proposal last asked for every instance to be replaced, in Unix milliseconds (see `security`). The cluster sets it; an apply without it keeps the stored stamp, so applying the same file again restarts nothing. Setting it by hand restarts the app; a policy `default` can't set it |
| `restore_from` | Only a recovery rehearsal's scratch copy carries it: the store, the app the archives were taken of and one archive per managed volume, unpacked into the copy's fresh volumes before it first starts (see `images-and-volumes`). The council refuses it on any app outside a test lease, and on a leased app unless a running rehearsal under that lease names those archives; a policy `default` can't set it |
| `provenance` | `template` and `use`: the template and `[use.*]` that made the app. Template expansion writes it, and `relish compile` keeps it in its output; changing it alone restarts nothing, and a policy `default` can't set it. A label, not a credential: anyone who can apply can set it, so a policy shouldn't exempt on it |

## Address fields

An `[address.NAME]` table declares a failover address (see `networking`, "An
address that moves"). The name is a lowercase DNS label; a cluster may declare
up to eight, no two with the same IP. `relish addresses` shows who holds each.

| Field | Meaning |
|-------|---------|
| `network` | The address and its segment's prefix, such as `"192.168.1.50/24"` or `"2001:db8::50/64"`. A node holds it only with an address of its own on that segment, unless `[ingress] address_interface` names the interface; `relish apply` warns when no ingress node can |
| `serves` | What it's for: `"ingress"`, the only value today |

## Template fields

A `[template.NAME]` table takes `params` and `body`; a `[use.NAME]` table
takes `template` and one key per parameter. Both names are lowercase DNS
labels. See `deploy` for a worked example.

| Field | Meaning |
|-------|---------|
| `params` | Parameter names to types: `"string"`, `"int"` or `"bool"`, or `{ type = "...", default = ... }`. A parameter without a default is required. Names start with a letter or `_`, and `template` is taken |
| `body` | Ordinary `[app.*]` and `[job.*]` TOML with `${param}` placeholders, and nothing else: no other tables, templates or uses |
| `template` (in `[use.*]`) | The template to expand |
| any other key (in `[use.*]`) | A parameter's value, of the parameter's type |

## Job fields

A `[job.NAME]` table takes these fields. Unknown fields are refused.

| Field | Meaning |
|-------|---------|
| `runtime` | `runc` (default), `shared-runc` or `process` |
| `image` | OCI image, for `runc` and `shared-runc` |
| `exec`, `script` | Host binary or inline script, for `process` only |
| `command` | Command and arguments |
| `cpu`, `memory` | Request–limit ranges, as for apps |
| `pids` | Most processes and threads one command may hold (`pids.max`), 1–32768. Default 256 for `shared-runc` and host executor commands; no limit for a fresh `runc` container |
| `env` | Environment variables, plain or encrypted; `PROVIDER[...]` values are refused (apps only) |
| `namespace` | Namespace; `default` when omitted |
| `schedule` | Cron schedule in UTC: five fields or a macro such as `@daily` |
| `run_before` | `["app.NAME"]`: run as a hook before that app publishes |
| `firewall` | Apps in other namespaces allowed to connect to the job, as for an app's `[firewall]`; container jobs only |
| `egress` | Outside destinations the job may reach, as for an app's `[egress]`; container jobs only |
| `max_attempts` | 1–10. Default 4, or 1 for a hook |
| `task_timeout_secs` | 0–86400 per attempt; 0 means no deadline. Default none, or 600 for a hook |
| `overlap` | Cron only: `forbid` (default) skips an occurrence while a run is active; `allow` starts another |
| `replay_unknown` | `true` replays automatically after an unknown outcome and counts a timeout as an ordinary failure; hooks refuse it. Default `false` |
| `provenance` | `template` and `use`: the template and `[use.*]` that made the job, written by template expansion, as for an app |

Ordinary TOML jobs, cron and hooks use the same executor as arrays. See [batch jobs](14_batch-jobs.md)
for retry, overlap, retention, supported runtimes and API shapes.

Job limits, all enforced by the council:

| Limit | Value |
|-------|-------|
| Active runs in the cluster | 128, of which 32 only cron fires and deployment jobs may use |
| Active arrays, batches, profiles and manual runs per namespace | 64 |
| Job definitions per namespace / in the cluster | 64 / 1,024 (one-off definitions expire with their last run) |
| Retained run receipts in the cluster | 2,048 |
| Named jobs in one finite batch | 64 |
| Leader sync call accepted by a node | 8 MiB |

Namespace `cpu`, `memory` and `gpu` quotas also bound the job attempts the
leader grants; a run waiting on its quota shows `quota_blocked_reason`, and
one waiting because every node that could run it is withheld (not ready,
retired or cordoned) shows `withheld_reason` and `withheld_nodes`.

## Files on a node

`relish setup` puts `bun` in `~/.reliaburger/bin` as `bun-vX.Y.Z` plus a `bun`
symlink, ready for self-upgrade, and writes `reliaburger.toml` in the current
directory (`--dir` to change it). It doesn't install a service; run `bun`
under systemd or another supervisor yourself. Bun's own data goes where
`[storage]` says:

| Setting | Default |
|---------|---------|
| `[storage] data` | `/var/lib/reliaburger/data` (Raft, standalone `job-state/jobs.json`, worker ledgers, ownership records, identity) |
| `[storage] images` | `/var/lib/reliaburger/images` |
| `[storage] logs` | `/var/lib/reliaburger/logs` |
| `[storage] metrics` | `/var/lib/reliaburger/metrics` |
| `[storage] volumes` | `/var/lib/reliaburger/volumes` |
| `[storage] allowed_host_paths` | `[]`: absolute prefixes a volume or `config_file` `source` may mount from; empty refuses every host path, and the directories above are always refused (see `images-and-volumes`) |
| `[storage] audit_max_bytes` | `67108864` (64 MiB): the bound on the audit log in `{data}/audit`, which `relish audit` reads; at least 64 KiB (see `security`) |

Fixed limits on the image directory, not settings (see `images-and-volumes`):

| Limit | Value |
|-------|-------|
| One image's unpacked file content | 16 GiB, and at most the image filesystem's free space less 1 GiB |
| One image's files (tar entries, across all layers) | 1,000,000 |
| Unpacked images no container uses | collected at most hourly after a create from an image, or at once when the image filesystem is 95% full; anything a pull handed out, or an interrupted unpack left, within the last hour stays |

## Node config sections

Every section is optional, and an unknown key is an error, so a typo fails at
startup instead of being ignored. Two keys aren't for operators:
`[reporting_tree] max_events_per_report` accepts only its default, `100`, and
`[upgrades] release_keys_override` swaps the release signing keys in debug
builds for tests and is ignored in a release build.

| Section | For |
|---------|-----|
| `[node]` | `name` (one DNS label: 1 to 63 lowercase letters, digits and `-`, not starting or ending with `-`; default `node-<gossip_port>`), `labels` (matched by `placement`; at most 16, each name and value at most 64 bytes, 512 bytes together, or Bun refuses to start), `loop_stall_snapshot_ms` (750: when one turn of Bun's agent loop runs this long, a watchdog thread writes a snapshot of every Bun thread to the journal, starting `bun: agent loop stalled`; at most ten an hour; `0` turns it off), `lock_code_in_memory` (true: Bun reads all its code, and its libraries' code, into memory at startup and locks it there, so memory pressure can't stall its loop; it pins about 120 MiB; see `operations`, "Small devices") |
| `[cluster]` | `name`, `join`, ports, `council_size` (unset: the council grows to seven voters; an odd number from 1 to 7 caps it lower; only the node that bootstraps the cluster reads it), `environment` (a free-form tag such as `"production"`, descriptive only: safety gates read `[testing] safety_class`), `[cluster.backup]` (see `operations`) |
| `[storage]` | data directories, `allowed_host_paths`, `audit_max_bytes` (see `security`), `[storage.snapshots]` (see `images-and-volumes`) |
| `[resources]` | CPU and memory held back for the node itself: `reserved_cpu` (`"500m"`, or `"0.5"` cores), `reserved_memory` (`"512Mi"`); `gpu_enabled` (true: detect NVIDIA GPUs at startup); `profile` (`"standard"`, or `"lite"` for a 1 GiB node: a smaller metrics buffer and at most 256 open API connections; `relish setup --profile lite` writes it with 60 s metrics intervals) |
| `[network]` | `advertise_address`, host `port_range` (default `{ start = 10000, end = 32767 }`, end exclusive: below Linux's ephemeral range; ports something on the host already listens on are skipped) |
| `[security]` | `master_key_path`, `bootstrap_path` (the security bootstrap that seeds a brand-new cluster), `identity_dir` (default `{storage.data}/identity`: this node's certificate, key and CA chain, written by `relish init` and `relish join`), `require_mtls` (default `true`: `bun --cluster` refuses to start without an identity from `relish init` or `relish join`; `false` is the explicit plaintext opt-in, and single-node `bun` ignores it; a plaintext cluster with no master key takes a node's placement poll and rollout-failure report without a service token, and refuses the first API token with 409 "refusing to create the first API token: this plaintext cluster has no master key, …" until every node has the same `master_key_path`, see `security`), `allow_insecure_cluster` (default `false`: a plaintext node whose gossip address isn't loopback also needs `true`, or `bun --cluster` refuses to bind its cluster transports; `relish init --development-plaintext` writes both keys), `allow_insecure_volume_transfer` (default `false`, development only: move an app's volumes on a cluster with no node certificates; without it such a move is refused, see `operations`; set it on every node), `bootstrap_peers` (joining nodes through the perimeter), `operator_cidrs` (your networks to the API port only, see `security`), `leaf_lifetime_override_secs` (development only, see below), `[security.tokens] default_ttl` (the lifetime of a new deployer or read-only token, `"90d"` unless set; see `security`), `spec_redaction` (default `"secrets"`: an app's spec read, deploy history and the dashboard's env page hide secret-looking env values and show plain config; `"all"` hides every env value, and the strictest node an answer passes through wins, so set it on every node; see `security`) |
| `[ebpf]`, `[dns]` | the data plane (see `networking`); `[dns] upstream` defaults to the host's `/etc/resolv.conf` nameservers; `[dns] restrict_sources` (true: answer `.internal` names only to loopback and private-range clients; turn off only to debug); `[ebpf] program_dir` (unset: the programs built into `bun`; a directory overrides them, for development), `[ebpf] cgroup_path` (`/sys/fs/cgroup`: the cgroup v2 root the connect hook attaches to), `[ebpf] sweep_interval_secs` (60: how often the firewall and egress maps are reconciled with live instances; `0` turns the sweep off) |
| `[ingress]` | `enabled` (false), `http_port` (80), `https_port` (443), `tls_cert` and `tls_key` (both or neither), `max_connections` (10,000 requests in flight, WebSockets included; past it, 503), `max_request_body_bytes` (10 MiB, for routes that set no `max_request_body`, and the most any route's may be; past it, 413), `request_body_budget_bytes` (256 MiB shared by the first MiB of every body being read; past it, 503), `max_open_connections` (32,768 connections across both listeners; past it, the connection is closed), `max_tls_handshakes_per_source` (16 TLS handshakes in progress from one client address; past it, the connection is dropped), `address_interface` (unset: a failover address goes on the interface with an address of the node's own on its segment; set it only when that can't be found; see `networking`, "An address that moves"). A request body that sends nothing for 30 s gets 408; a body over 1 MiB streams to the app. A response is cut after the route's `idle_timeout` with no byte from the app (see `networking`) |
| `[images]` | registry, storage caps (`max_storage`, unlimited by default; `max_files`, 65,536 by default), tag retention (`keep_tags`, 50 newest tags per repository; 0 keeps every tag; see `images-and-volumes`), pull-through cache, mirrors, trust policy and upstream rules (see `security`), builds (`build_timeout_secs`, `max_context_bytes`, `build_cache_max_bytes`: 100 GiB, 2 GiB on a quickstart, 1 GiB on an appliance; see `images-and-volumes`), `registry_bind` (`"127.0.0.1"`: the address the registry listens on; a clustered node's explicit bind must cover its advertised address), `p2p_concurrency` (4 layers fetched at once per peer-to-peer pull), `pull_through` (true: external images go through the cluster's cache, so a later pull anywhere comes from a peer), `cache_recheck_secs` (3600: how long a cached upstream image is served before Pickle checks whether its tag moved) |
| `[metrics]` | `collection_interval_secs` (10, not 0: node and process metrics), `scrape_interval_secs` (30: static `scrape_targets`), `app_scrape_interval_secs` (10, not 0: apps that declare `metrics`), `alerts_enabled` (true: evaluate the built-in alerts), `rollup_interval_secs` (60, not 0: how often rollups go to the council), `rollup_retention_hours` (24: how long council members keep them), `export_path` (unset; a path, `file://`, `s3://` or `gs://` URL for Parquet export), and retention and storage (see `observability`) |
| `[logs]` | retention, storage and export (see `observability`) |
| `[alerts]` | `evaluation_interval_secs` (30, not 0: how often the alert rules run), webhook destinations, and `[alerts.thresholds]`: `cpu_throttle` (90), `oom_risk` (95), `memory_high` (85, at most `oom_risk`) and `disk_high` (80), each a percentage above 0 and at most 100 (see `observability`) |
| `[gitops]` | see `operations` |
| `[upgrades]` | see `operations`; `binary_dir` (unset: the directory of the running binary, which holds the versioned binaries and the `bun` symlink), `boot_grace_secs` (30: how long a new binary must stay up after it answers `/v1/version` before the upgrade counts), `gossip_rejoin_secs` (60: how long it has to rejoin gossip, in a cluster, or to lead its own council if it had no live peer when the upgrade started), `max_boot_attempts` (2, not 0: boots on the new version before Bun reverts) |
| `[smoker]`, `[testing]` | fault durations, `default_duration_secs` (600) and `max_duration_secs` (3600), where `0 < default <= max <= 86400`, and the fault and test policy (see `chaos`), including `[testing] max_lease_seconds` (3600, at most 86400: the longest test lease this node issues) and `allowed_operations`: `inject_workload_faults`, `inject_agent_workload_faults` (an agent token's faults, on top of the first), `alter_node_state`, `saturate_capacity`, `provision_isolated_workloads`, `probe_external_destination` |
| `[process_workloads]` | `allowed_binaries` for `exec` workloads (empty: none; a `script` needs `/bin/sh`), which the scheduler also places by; host commands inherit only `PATH`, `HOME`, `LANG`, `LANGUAGE`, `TZ`, `USER`, `LOGNAME`, `SHELL`, `TMPDIR` and `LC_*` from Bun |
| `[secret_providers.NAME]` | `binary` (absolute), `timeout_secs` (5, at most 60), `max_output_bytes` (64 KiB, at most 1 MiB), `env`: the exec secret providers this node runs for `PROVIDER[NAME:path]` values, which the scheduler also places by (see `security`) |
| `[reporting_tree]` | `report_interval_secs` (5, not 0: how often a node reports to the leader when it has no news; news goes at once), `stale_report_timeout_secs` (30: more than `report_interval_secs`, at most 86400), `stale_node_grace_secs` (300, not 0: how long a live node whose reports stopped keeps its replicas before they move; see `deploy-an-app`) |
| `[reconstruction]` | the learning period after a new leader is elected, when it collects state reports before it reconciles: `report_threshold_percent` (95, 1 to 100: the share of live nodes that must report to end it early), `learning_period_timeout_secs` (15, not 0: the longest it lasts), `large_cluster_timeout_secs` (30, not 0: the longest it lasts in a large cluster), `large_cluster_node_count` (5000: the node count from which a cluster is large) |
| `[runtime]` | `stop_confirmation_timeout_secs`; `allowed_capabilities`, `allowed_sysctls` and `allowed_devices`, the runtime knobs apps may use here, which the scheduler also places by (empty: none; see `security`) |

### Shorter certificates for soak runs

`[security] leaf_lifetime_override_secs` shortens two certificate lifetimes so
a long test run can watch renewal happen many times a day:

| Certificate | Default | With the override |
|-------------|---------|-------------------|
| Node leaf (mTLS between nodes) | 1 year, renewed at 6 months | the override, renewed at half of it |
| Cluster-issued ingress leaf (`tls = "cluster"`) | 90 days, renewed at 45 | the override, renewed at half of it |

Workload identity (1 hour) and the CA certificates don't change. Bun refuses
to start unless the node also sets `[testing] safety_class = "development"`,
and the value must be between `600` (10 minutes) and `7776000` (90 days):

```toml
[testing]
safety_class = "development"

[security]
leaf_lifetime_override_secs = 3600
```

The member that signs a certificate decides its lifetime: the council leader
for node renewals, the member that handles a join for a new node, and each
node for its own ingress leaves. Give every node the same value. A node with
the override also renews no later than half the override after its leaf was
issued, so a node holding a year-long leaf when you add the setting renews
within half the override rather than in six months, and a node whose leader
lacks the setting renews once per half-override instead of spinning.

## Exit codes

Most commands exit `0` on success and `1` on error. A usage error (an
unknown flag, a missing argument, or `--output json` on an interactive
command) exits `2`.

`wtf`, `path`, `test`, `bench` and `verify` exit `1` when they find a failure,
and `wtf`, `path` and `verify` exit `3` for warnings, degraded paths or
incomplete evidence. Before
0.2.2 that was `2`, which a script couldn't tell from a usage error.

`relish status` exits `0` whenever it got an answer, whatever the verdict.
With `--check` it exits `1` on `DEGRADED` and `2` on `DOWN`, for a script or
a monitor. A usage error exits `2` as well, so try the command once by hand
before you wire it in. When the cluster doesn't answer, `status` exits with
the agent codes below, with `--check` or without it and in every output
format: `3` when it couldn't reach or authenticate to the cluster, `4` when
it was refused, `5` for anything else. Human output says why on stderr;
`-o json` and `-o yaml` print a failed envelope.

`relish agent` commands use their own codes, which say only whether the
command answered: `0` answered, `2` usage, `3` couldn't reach or authenticate
to the cluster, `4` refused, `5` anything else. A usage error there is a JSON
envelope on stdout, not text on stderr. See
[Working with an AI agent](16_working-with-an-ai-agent.md#exit-codes).

With `-o json` or `-o yaml`, `apply` and `deploy` against an agent that
doesn't answer still print the plan of what they would have done, as data,
then exit `1` with `nothing was deployed` on stderr. The JSON parses either
way, so check the exit code before you trust it.

`relish local` exits `1` when an action fails, including `status` on a
cluster that isn't ready. When the cluster `--name` names doesn't exist on
this machine, because it was never created or `relish local destroy` removed
it, every `relish local` action exits `5`, the code `not_found` has in the
agent envelope. Human output says so in one line on stderr and names the
command that creates it. `relish local status -o json` (or `-o yaml`) then
prints a failed envelope with `"command": "local status"` and `error.code`
`not_found`; when the cluster exists, its JSON is the status itself.

`relish exec` exits with the remote command's own exit code, so
`relish exec web ls /ready` works in a shell `if`. It exits `1` when it
can't run the command at all, with an `error:` line on stderr (no running
instance, a refused token), and when a signal killed the command, with a
line saying so. A command the instance couldn't start exits as a shell
would: `127` when it isn't there, `126` when it can't be executed, with a
`relish:` line saying which. A missing
command is a usage error, exit `2`. It exits `130` when you end
a session without a terminal with Ctrl-C. With `-o json` it prints at most
1 MiB of the command's output; longer output is cut and ends with the line
`[output cut at 1 MiB]`. A session streams everything.

| `relish exec` flag | What it does |
|---|---|
| `-i`, `--interactive` | Send your stdin to the command; its end is the command's end of input |
| `-t`, `--tty` | Give the command a terminal of your terminal's size; with `-i`, your terminal goes raw for the session. Needs stdin to be a terminal |
| `--instance NAME` | Run in this instance: its id (`default__web-0`), `web-0` or just `0`. Without it: an instance on the node you're connected to, or else on the lowest-named node with one. Either way relish names the instance and node, on stderr (`exec: default__web-0 on node-1`) or in `-o json` |
| `--namespace NS` | The app's namespace (default `default`) |

With `-o json` or `-o yaml`, every `relish exec` outcome is an agent
envelope with `"command": "exec"`. A command that ran has `ok: true`, its
exit code in `data.exit_code`, and relish exits with that code. When relish
can't run the command it prints `ok: false` with an `error.code` and exits
with the envelope's code instead of `1`: `2` for `usage` (`-i` or `-t` with
`-o json`, a bad name), `3` for `unreachable`, `4` for `forbidden`, `5` for
`not_found` and `api`. A command the instance couldn't start is `ok: false`
too, with `command_not_found` when it isn't there and `api` when it can't be
executed, and exits `127` or `126` as above. `command_not_found` is its own
code because the fix differs: `not_found` means no running instance, so check
the app; `command_not_found` means the instance is there but the command
isn't, so check its name or give its full path. A command can exit with any of
those numbers itself, so read `ok` before the exit code.

`relish port-forward` exits `0` when you stop it with Ctrl-C, and `1` with
`error: the forward has closed: ...` when its instance stops or is replaced.
It exits `1` before it listens when it can't find a running instance, when
the node refuses (`403` for a token that can't exec into the app, `400` for
a port a host app doesn't listen on), or when the local port is taken.

## Terminal UI keys

`relish tui` (or `relish` with no command) opens the terminal UI. `?` shows
these keys inside it too.

| Key | Where | What it does |
|-----|-------|--------------|
| `a`, `n`, `j`, `e`, `l`, `r` | anywhere | apps, nodes, jobs, events, logs, routes (`r` refreshes a list) |
| `s`, `?`, `:` | anywhere | search, help, command palette |
| `q`, Esc | anywhere | back; `q` on the dashboard quits |
| Enter, ↑/↓ | lists | open the selected row, move the selection |
| `/` | lists | filter; Esc clears it |
| `/` | logs, app detail Logs and Metrics tabs | search: show only the lines (or metrics, by name and labels) containing the text, ignoring case, each match in red and bold; Enter keeps it, Esc clears it |
| → or Tab, ← or Shift-Tab | app detail | next or previous tab (Overview, Instances, Logs, Metrics, Deploys, Config) |
| → or Tab, ← or Shift-Tab | node detail | next or previous tab (Overview, Workloads, Maintenance); Maintenance lists what would go down or lose redundancy if the node went away, and whether the council keeps quorum |
| ↑/↓, Enter | node detail Workloads tab | select an instance on the node; Enter opens its app |
| ↑/↓ | app detail Instances tab | select an instance |
| `k` or Ctrl-K | app detail Instances tab | kill the selected instance, after a `[y/N]` prompt (only `y` kills); it sends the same audited kill as `relish fault kill APP --instance ID --node NODE --acknowledge --reason "relish tui"`, and the scheduler starts a replacement |
| `+`, `-` | app detail Instances tab | scale the app up or down by one, after a `[y/N]` prompt (only `y` scales); it's `relish scale APP --replicas N --current-replicas M`, and the next apply of the app's file puts back the file's count |
| `f` | logs | follow the newest lines, or stop |
| PgUp/PgDn | logs, events | scroll |

The events and logs views follow the cluster over WebSockets and ping the
node every 15 seconds. If nothing comes back for 45 seconds, not even a pong,
the view shows the stream as down with "silent for 45s", and opens a new one
five seconds later: the node may have lost power without closing the
connection.

## Every relish command

<!-- relish-commands:start -->
<!-- Generated from relish's own command definitions: run `make reference-commands` after changing them. -->

Run `relish` with no command for the terminal UI. `relish help COMMAND` (or `--help` anywhere) lists every flag; the sections above cover [global flags](#relish-global-flags), [environment variables](#environment-variables) and [exit codes](#exit-codes).

### Set up and run a cluster

See [getting started](00_getting-started.md) and [cluster basics](02_cluster-basics.md).

- `relish setup`: Guided setup: detect or install bun, then write a starter config
- `relish local <status|start|stop|destroy> [NODE]`: Manage a laptop cluster created by setup --quickstart
- `relish init [DIR]`: Initialise a new cluster (generates CAs, age keypair, node identity)
- `relish cluster`: Create a cluster of bare-metal appliances (`relish manual appliance`), or export a cluster's configuration and import it into another
  - `relish cluster create --bare-metal --name <NAME> --operator <OPERATORS>... <DIRECTORY> <MACHINES>...`: Create a cluster for appliance machines: its PKI and admin token on this machine, and a seed per machine for an RBSEED stick
  - `relish cluster export <DIRECTORY>`: Write the cluster's apps, scheduled jobs, namespaces, permissions, policies and failover addresses as `relish apply` TOML, to carry them to a fresh cluster. Changes nothing on the cluster, and says what it left out
  - `relish cluster import <DIRECTORY>`: Apply a `relish cluster export` directory to this cluster
- `relish image`: Appliance OS images: download, write to a disk, and seed machines
  - `relish image download`: Download the newest OS build for every architecture and check it against the release key
  - `relish image write <IMAGE> <DEVICE>`: Write a disk image (.raw or .raw.zst) onto a device, erasing it
  - `relish image seed <DIRECTORY> <MACHINES>...`: Write seeds for machines joining a running bare-metal cluster
  - `relish image delete <REFERENCE>`: Delete a registry tag: the same as `relish images delete`
- `relish machines`: Unclaimed appliances on the LAN: list them, or claim them with seeds over the network
  - `relish machines claim <DIRECTORY> <MACHINES>...`: Claim machines: compare each one's claim key with its console, then send it a seed, joining it to the cluster in DIRECTORY (or, with --create, making a new cluster there from them)
  - `relish machines logs`: Print the kernel and boot logs machines send over the network (UDP 6666), as `relish netboot --stream-logs` does, without serving anything. Runs until Ctrl-C
- `relish netboot <DIR>`: Install appliances over the network: ProxyDHCP, TFTP and HTTP for the OS that `relish image download` saved
- `relish os`: The appliance OS across the cluster: what each node runs, and rolling a new version out node by node
  - `relish os list`: Each node's OS version, and the newest release
  - `relish os upgrade [VERSION]`: Roll an OS version across the cluster, one node at a time: workers, then the council, the leader last. Each node's workloads move off before it reboots
  - `relish os status`: The rollout in progress, or the last one
  - `relish os settings`: The cluster's `[appliance]` settings, such as whether the console invaders' kill mode is on, or change them: with --set, replace them with a file's `[appliance]` section (admin only; audited; a key left out is off)
  - `relish os resume`: Carry on with a paused rollout, retrying the node that stopped it
  - `relish os abort`: Stop the rollout; nodes keep the version they're on
  - `relish os boot-logs`: Where each appliance sends its kernel and boot logs over UDP, or change it: with --to, to that machine from now on, where `relish machines logs` or `relish netboot --stream-logs` shows them; with --off, nowhere. The lines cross the LAN in cleartext. Each node keeps the setting on its ESP, so it holds across reboots and OS updates
  - `relish os set-aside --node <NODE>`: Move a saved OS update state a node can't read to a new name beside it, so the node takes OS updates again. Nothing is deleted; the node refuses if it can read its state. Admin only; audited *(0.4.3, not in 0.4.2)*
- `relish join --node-id <NODE_ID> <ADDR>`: Join an existing cluster
- `relish join-token`: Manage short-lived node-enrolment tokens
  - `relish join-token create --node-id <NODE_ID>`: Create a single-use token for enrolling one node
  - `relish join-token list`: List join tokens: node id, expiry and whether each has been used
  - `relish join-token revoke <NODE_ID>`: Revoke every unused join token for a node id
- `relish nodes`: List cluster nodes: gossip state, version, usage and what's allocated
- `relish move [TARGET]`: Move one replica of an app, and its volumes, to another node (admin only): it stops on its node and starts fresh on the target, keeping its name, service and DNS. `move status` follows moves, `move cancel` stops one before it activates
  - `relish move status [ID]`: One move, or every move the cluster keeps, newest first. Leads with the outcome: source, target, phase and what's unresolved
  - `relish move cancel <ID>`: Cancel a move before it activates (admin only): the replica stays on its source. After activation the target's copy is the current one, and the council refuses
  - `relish move resolve <ID>`: Release a move's hold on its replica after it activated (admin only): one that needs recovery, or one waiting on its target. The replica stays where it's placed and is scheduled as usual from then on
- `relish council`: Show the council (Raft) on every node, or recover from full loss
  - `relish council status`: Show every node's view of the council (the default)
  - `relish council recover --data-dir <DATA_DIR>`: Recover a cluster whose entire council was lost
  - `relish council recovery-identity --root-backup <ROOT_BACKUP> --node-id <NODE_ID> --out <OUT>`: Sign a recovery identity offline, from the root CA backup
  - `relish council backups --from <FROM>`: List the sealed council backups at an object-store URL
  - `relish council re-enrol --data-dir <DATA_DIR>`: Re-enrol a voter fenced out by `council recover`
- `relish cordon <NODE>`: Keep new work off a node; what it already runs stays
- `relish drain [NODE]`: Empty a node for maintenance: cordon it, move what can restart elsewhere, and name what can't
  - `relish drain status <NODE>`: Where a node's drain stands: what's moving, what blocks it, what a forced drain stopped, and the job work it waits for
- `relish uncordon <NODE>`: Put a node back into service: end its drain and clear your cordon
- `relish decommission-node --workloads-stopped --reason <REASON> <NODE_ID>`: Permanently retire a stopped or fenced node; return requires fresh enrolment
- `relish uninstall`: Remove the CLI, its PATH link, the managed Lima tools and the image cache

### Deploy and manage apps

See [deploy an app](01_deploy-an-app.md) and [writing a controller](15_writing-a-controller.md).

- `relish apply [PATH_OR_URL]`: Apply a Reliaburger TOML or Kubernetes YAML manifest
- `relish status`: Is the cluster all right? One screen: a verdict, then one line per part of the cluster with the command that lists the detail
- `relish apps [NAME]`: List apps with their state, problems first; with NAME, that app's instances
- `relish inspect <NAME>`: Show every instance of an app across the cluster, with its node
- `relish exec <APP> <COMMAND>...`: Run a command inside a running instance, streaming its output, and exit with its exit code. `-it` gives it your terminal: `relish exec -it web -- sh` is a shell
- `relish deploy <PATH>`: Trigger a rolling deploy for an app
- `relish cancel-deploy <OPERATION_ID>`: Cancel a node-local deploy and wait for its current work to finish
- `relish history <APP>`: Show deploy history for an app, from every node
- `relish rollback <APP>`: Rollback an app to the previous version
- `relish scale --replicas <REPLICAS> <APP>`: Set an app's replica count. It lasts until the app's file is applied again, which puts back the file's count
- `relish set`: Change one of an app's settings without a manifest, as a deploy
  - `relish set env <APP> [KEY=VALUE]...`: Set or unset an app's environment variables. It's a deploy like any other: the cluster changes the app's stored spec and rolls it out, and `relish history` and the audit log show it. It lasts until the app's file is applied again, which puts back the file's env. Output names the keys, never their values
- `relish stop <APP>`: Scale an app to zero, keeping its configuration; `relish apply` starts it again
- `relish delete <APP>`: Remove an app from the cluster; each node then stops its instances
- `relish release <APP>`: Take an app back from the controller that owns it, so `relish apply` and GitOps manage it again (owner or admin)
- `relish batch [PATH]`: Submit a batch of jobs, or manage a task array
  - `relish batch submit <PATH>`: Submit a compact TOML manifest containing mixed resource profiles
  - `relish batch replay --node <NODE> --grant-digest <GRANT_DIGEST> --acknowledge-side-effects <ID>`: Acknowledge repeating side effects for the exact unknown owner grants
  - `relish batch watch <ID>`: Watch rates, bounded profile summaries and duration distributions
  - `relish batch cancel <ID>`: Cancel an array or mixed manifest and retire its active attempts
  - `relish batch results <ID>`: Read a bounded indexed page of accepted task outcomes
  - `relish batch logs --index <INDEX> <ID>`: Print a task's retained output (the first and last 2 KiB): any singleton's, or a failed task's in a larger array
- `relish run --batch <NAME> [ARGS]...`: Run a resource-aware task array from an image or allowlisted host binary
- `relish batch-status <ID>`: Show the progress of a submitted batch
- `relish jobs`: List bounded job run summaries and rates, or durable definitions with their last outcomes

### Work with config files

See [deploy an app](01_deploy-an-app.md) and [coming from Kubernetes](09_kubernetes.md).

- `relish lint <PATH>`: Validate a config file without deploying
- `relish fmt <PATH>`: Format a TOML config file with canonical ordering
- `relish compile <PATH>`: Compile configs into a single resolved output
- `relish diff <PATH_A> [PATH_B]`: Show structural diff between two configs
- `relish import --file <FILES>...`: Convert Kubernetes YAML manifests or a Compose file to Reliaburger TOML
- `relish export --file <FILE>`: Export Reliaburger TOML to Kubernetes YAML manifests

### Networking

See [networking and ingress](03_networking.md).

- `relish resolve <NAME>`: Resolve a service name to its VIP and backends
- `relish routes`: Show the ingress routing table as the answering node serves it, with each route's request body limit there
- `relish port-forward <TARGET> <PORTS>`: Forward a local port to a port of one running instance, tunnelled over the API connection. TCP only; it runs until Ctrl-C, or until the instance stops or is replaced
- `relish acme`: Show the cluster's ACME directory, contact and account, and each `tls = "acme"` host's certificate dates and last failure (no keys), or change the settings: with --set, replace them from a TOML file's `[ingress]` section (admin only)
- `relish addresses`: The cluster's failover addresses: who holds each, and moving or removing one
  - `relish addresses move <NAME>`: Hand an address over to another node (admin only), gracefully: the holder drains, gives it up, and the leader grants it on
  - `relish addresses remove <NAME>`: Remove an address (admin only). Its holder gives it up first

### Watch what's running

See [observability](04_observability.md).

- `relish tui`: Launch the interactive terminal UI
- `relish dashboard`: Open a read-only web dashboard through the current authenticated context
- `relish top`: Show every workload on every node, with its latest CPU, memory, CPU throttling and request rate beside p50 and p99
- `relish metrics <APP>`: Show an app's own Prometheus metrics, scraped by the nodes running it
- `relish logs <NAME>`: Stream logs from an app or job
- `relish logs-export --dest <DEST>`: Copy a node's Parquet log files here, or have it ship them to object storage
- `relish logs-search <SOURCE> <SQL>`: Search exported Parquet log archives with SQL
- `relish events`: Show the cluster's recent events: deploys, restarts, health, faults, tokens, secrets and audited operations, newest last
- `relish timeline`: What changed in a window, newest first: events (with the decisions they record), the audit log, OS rollouts' steps and an app's deploys

### Diagnose and test

See [diagnostics](07_diagnostics.md).

- `relish wtf`: Diagnose cluster health and correlate likely causes
- `relish path --to <TO> <SOURCE>`: Walk the network path from a workload to a destination, hop by hop
- `relish test`: Run the built-in integration test suite against the cluster
- `relish bench`: Run reproducible performance benchmarks against the real data plane

### Work with an AI agent

See [working with an AI agent](16_working-with-an-ai-agent.md).

- `relish agent`: Commands for LLM agents: one JSON envelope, bounded, never interactive
  - `relish agent guide`: How to use relish as an agent: the guide's core, with an index of the sections to fetch
  - `relish agent version`: This binary's version, commit, target and cluster formats
  - `relish agent schema [guide|version|schema|source-version|source-tree|source-grep|source-show|source-extract|logs|spec|manual-search|manual-show|context|diagnose|explain|timeline|fault-list|fault-inject|fault-clear|upgrade-check|verify|report|patch-init|patch-build|patch-test|patch-try|patch-diff|patch-apply|patch-destroy|setup|lease-take|lease-renew|lease-release|propose|proposals|withdraw|undo|status|apply|exec|setup-remove|setup-ssh]`: The JSON Schema of the envelope and of each command's data
  - `relish agent source`: The source this binary was built from: search it, read it, extract it
    - `relish agent source version`: This binary's source: version, commit, digest, file count, and the commit every node runs
    - `relish agent source tree [PREFIX]`: Files with their size in bytes and their line count
    - `relish agent source grep <PATTERN>`: Search relish's own source by regex: for a suspected relish bug
    - `relish agent source show <TARGET>`: Print up to 400 numbered lines of one file: `path` or `path:from-to`
    - `relish agent source extract <DIR>`: Write the source into a new or empty directory, as a git repository when git is installed
  - `relish agent logs <APP>`: An app's newest log lines, as untrusted text: usually why it fails
  - `relish agent spec <APP>`: An app's settings, labels and resources, declared and running, secrets redacted
  - `relish agent manual`: The manual compiled into this binary: search it, show a section
    - `relish agent manual search <WORDS>...`: Up to ten sections that mention every word, best first, with excerpts
    - `relish agent manual show <TARGET>`: One chapter, or one section of it, as Markdown: `diagnostics` or `diagnostics#SECTION`
  - `relish agent context`: Start here: the cluster's status and findings, each with its nodes, first error line and the command that answers it
  - `relish agent diagnose`: Every finding with its evidence, read-only next steps, and pointers into the manual and the source
  - `relish agent explain [ID]`: What a finding means and where it's decided, or why the cluster made a decision: --restart, --placement, --refusal
  - `relish agent timeline`: What changed in a window: events, audit and deploys, newest first
  - `relish agent fault`: Smoker faults: list them; inject and clear them with a --faults agent token
    - `relish agent fault list`: Every active fault you may see, on every node, soonest to expire first
    - `relish agent fault inject --namespace <NAMESPACE> --reason <REASON> <delay|drop|dns|kill|pause|cpu|memory> <APP>`: Inject a workload fault (a --faults agent token, under a lease)
    - `relish agent fault clear [ID]`: Clear a fault, or every one in a namespace
  - `relish agent upgrade-check`: Whether the cluster can take the latest release: `ready`, `up_to_date`, `needs_fresh_cluster`, `blocked` or `unknown`
  - `relish agent verify`: Whether the cluster runs the published release, byte for byte: `verified`, `mismatch` or `unknown`
  - `relish agent report --title <TITLE> --what-happened <WHAT_HAPPENED> --expected <EXPECTED> --not-tested <NOT_TESTED> --caught-by <CAUGHT_BY> --out <OUT>`: Draft a redacted bug report for a human to post. Never posts
  - `relish agent patch`: Build, test and try a fix on a throwaway cluster
    - `relish agent patch init <DIR>`: Extract this binary's source into a new workspace, on a `patch` branch
    - `relish agent patch build <DIR>`: Build the workspace's `relish` for this machine and `bun` for the nodes (in the build VM on macOS)
    - `relish agent patch test <DIR> [FILTER]`: Run the portable test suite in the workspace, optionally filtered
    - `relish agent patch try <DIR>`: Boot a throwaway cluster from the workspace's binaries, with its own `RELIABURGER_HOME`
    - `relish agent patch diff <DIR>`: The change against the extracted source, and the tests that ran
    - `relish agent patch apply <DIR> <DIFF>`: Apply a unified diff to the workspace, all or nothing, matching hunks by their lines
    - `relish agent patch destroy [DIR]`: Remove the workspace's throwaway cluster, or every one with `--all`
  - `relish agent setup [claude-code|codex|cursor|vscode|goose|gemini]...`: Wire Reliaburger into the AI agents on this machine. Shows the diff; writes only with --yes
  - `relish agent lease`: Take, renew or release a lease on an app or a namespace
    - `relish agent lease take <app|namespace> <NAME>`: Take a lease before changing an app or a namespace, or renew yours
    - `relish agent lease renew <app|namespace> <NAME>`: Extend a lease you hold
    - `relish agent lease release <app|namespace> <NAME>`: Give up a lease you hold
  - `relish agent propose --reason <REASON> <apply|scale|rollback|stop|delete|restart|cancel-deploy|set-env|clear-fault> <TARGET> [KEY=VALUE]...`: Propose a change for a person to approve, with its blast radius and undo command
  - `relish agent proposals [ID]`: Proposals you can see, newest first; one when given its number
  - `relish agent withdraw <ID>`: Withdraw a pending proposal you made
  - `relish agent undo --reason <REASON> <ID>`: Propose undoing an applied proposal, for a person to approve
- `relish mcp`: Serve the `relish agent` commands as read-only MCP tools over stdio
- `relish lease`: List, take, renew, release or break leases on apps and namespaces, which keep agents and people from changing the same thing at once
  - `relish lease list`: List the leases held now: target, holder, time left and purpose
  - `relish lease take <app|namespace> <NAME>`: Take a lease to keep agents out while you work; renews one you hold
  - `relish lease renew <app|namespace> <NAME>`: Extend a lease you hold
  - `relish lease release <app|namespace> <NAME>`: Give up a lease you hold
  - `relish lease break <app|namespace> <NAME>`: End someone else's lease (deployer or above over the target; audited)
- `relish proposal`: List, show, approve or reject the changes agents propose. Approving applies it; each shows its blast radius and undo command first
  - `relish proposal list`: Every proposal you can see, newest first
  - `relish proposal show <ID>`: One proposal: summary, undo, findings, blast radius, diff, reason
  - `relish proposal approve <ID>`: Approve a proposal, which applies it at once. You can't approve your own, and need deployer rights over every app it touches
  - `relish proposal reject <ID>`: Reject a pending proposal
- `relish undo <ID>`: Put an applied proposal back, if nothing has changed its apps since

### Break things on purpose

See [chaos](05_chaos.md).

- `relish fault`: Inject faults for chaos testing (Smoker)
  - `relish fault delay <TARGET> <DELAY>`: Add latency to connections to a service
  - `relish fault drop <TARGET> <PERCENTAGE>`: Fail a percentage of connections
  - `relish fault dns <TARGET> <FAULT_TYPE>`: Return NXDOMAIN for DNS resolution
  - `relish fault partition <TARGET>`: Block traffic between services
  - `relish fault bandwidth <TARGET> <LIMIT>`: Throttle bandwidth to a service (not implemented yet: Bun refuses it)
  - `relish fault cpu <TARGET> <PERCENTAGE>`: Cap a service's CPU, so it gets less than it's entitled to
  - `relish fault memory <TARGET> <VALUE>`: Push memory usage toward a service's limit
  - `relish fault disk-io <TARGET> <LIMIT>`: Throttle disk I/O for a service
  - `relish fault kill <TARGET>`: Kill instances of a service, or running attempts of a job (SIGKILL)
  - `relish fault pause <TARGET>`: Freeze instances of a service, or running attempts of a job (SIGSTOP)
  - `relish fault resume <TARGET>`: Resume (unfreeze) previously paused instances of a service
  - `relish fault node-drain <TARGET>`: Simulate graceful node departure
  - `relish fault node-kill <TARGET>`: Simulate abrupt node failure
  - `relish fault node-pressure <TARGET>`: Consume bounded CPU and memory capacity on one node
  - `relish fault list`: List all active faults
  - `relish fault clear [TARGET]`: Clear faults: every one your token may clear, one by id (on every node it's on), or a service's. Says what it cleared
  - `relish fault scenario <PATH>`: Run a scripted chaos scenario from a TOML file
- `relish gym`: Test your own agent on your own cluster: break a staging namespace in known ways, run the agent, score it
  - `relish gym run --namespace <NAMESPACE>`: Deploy the gym's apps into a staging namespace, break them, run your agent, score it and clean up
  - `relish gym list`: List the scenarios: what each deploys, breaks and scores

### Security and access

See [security and access](10_security.md).

- `relish token`: Manage API tokens
  - `relish token create --name <NAME>`: Create a new API token
  - `relish token list`: List all API tokens with their scope, expiry, last use and fault grant
  - `relish token revoke <NAME>`: Revoke an API token by name
  - `relish token rotate <NAME>`: Give a token a new secret under the same name. The old secret keeps working for the grace period, then stops
- `relish secret`: Manage secrets (encrypt values for use in app configs)
  - `relish secret pubkey [DIR]`: Print the cluster's age public key (for `relish secret encrypt`)
  - `relish secret encrypt --pubkey <PUBKEY> [VALUE]`: Encrypt a plaintext value for use in app config ENC[AGE:...] fields
  - `relish secret keygen --out <OUT>`: Write a new age key pair for `relish cluster export --seal-to`
  - `relish secret rotate`: Rotate the secret encryption key (start or finalise)
- `relish ca`: Back up the cluster's root CA, check the backup, and rotate intermediates
  - `relish ca backup --from <FROM> --out <OUT>`: Re-seal a root CA backup to a new passphrase or age recipient
  - `relish ca verify --fingerprint <FINGERPRINT> <FILE>`: Check a root CA backup offline
  - `relish ca rotate --role <ROLE>`: Rotate an intermediate CA, signing the new one with your root backup
- `relish identity`: Rotate the key that signs workload identity tokens
  - `relish identity rotate-signing-key`: Sign workload identity tokens with a new key
- `relish sign --key <KEY> <IMAGE>`: Sign a Pickle-hosted image with your own key so `require_signatures` admits it
  - `relish sign keygen --out <OUT>`: Generate an image signing key and print the public key line for `[images.trust_policy] keys`
- `relish audit`: Show who did what: the durable audit log of applies, deletes, execs, upgrades, faults, tokens and the other changes to the cluster
- `relish policy`: List, audit or delete the cluster's policies, or test policies offline
  - `relish policy list`: List the cluster's policies, with their action and rule
  - `relish policy delete <NAME>`: Delete a policy (admin only; audited). Policies never judge policies, so this works even when one refuses every app
  - `relish policy audit`: List the committed apps and jobs the cluster's policies would now refuse, warn about or record. Changes nothing: a new policy never touches running work
  - `relish policy test --file <FILES>...`: Judge the apps and jobs in some files by the policies in them, offline, the way the cluster would. Exits non-zero when an apply would be refused

### Images and volumes

See [images and volumes](11_images-and-volumes.md).

- `relish images`: List images in the Pickle registry, or delete a tag
  - `relish images delete <REFERENCE>`: Delete a tag (`repository:tag`). The image stays pullable by digest until it has been untagged for `[images] gc_retain_days`; then it expires, unless an app or job pins it, and GC reclaims its layers
- `relish build <PATH>`: Build an OCI image and push to Pickle
- `relish volumes`: List the managed volumes on every node and whether an app still claims each, or remove one that no app does
  - `relish volumes delete <APP> <VOLUME>`: Remove one managed volume, and its data, for good, after asking. Refused while an app is placed with it or waits to start on it; a stopped app's volume may go, and the app then starts on an empty one
  - `relish volumes failover <APP>`: Start a standby-protected app on its standby's newest cut now, without waiting for the leader's two minutes. Only for a home you know is powered off: this doesn't wait for its writer lease to run out, so a home that's only paused or cut off would write beside it
- `relish snapshot`: Manage volume snapshots (Btrfs-backed volumes only)
  - `relish snapshot create <APP>`: Snapshot an app's managed volumes
  - `relish snapshot list <APP>`: List an app's snapshots, newest first
  - `relish snapshot restore <APP> [NAME]`: Restore a snapshot over its live volume (stop the app first)
  - `relish snapshot rehearse --from <FROM> <APP>`: Rehearse a recovery: restore the app's archives into an isolated scratch copy, start it, check it, and remove it
  - `relish snapshot rehearsals [APP]`: List the recovery rehearsals the cluster keeps, newest first: the last five of each app
  - `relish snapshot delete <APP> <NAME>`: Delete a snapshot

### Upgrades and GitOps

See [operations](12_operations.md).

- `relish upgrade`: Roll a new bun binary across the cluster, or back
  - `relish upgrade check`: Check for available updates
  - `relish upgrade start [VERSION]`: Start a rolling upgrade (network: pass a version; air-gapped: pass --binary)
  - `relish upgrade plan <VERSION>`: Preview the rolling order and estimated duration
  - `relish upgrade status`: Show upgrade progress
  - `relish upgrade rollback [VERSION]`: Roll back to a previous version (cluster: version required)
  - `relish upgrade resume`: Resume a paused upgrade
  - `relish upgrade abort`: End a paused upgrade in which no node has moved. When some nodes already swapped, use `rollback <version>` instead
  - `relish upgrade set-aside --node <NODE>`: Move an upgrade marker a node can't read to a new name beside it, so the node takes upgrades again. Nothing is deleted; the node refuses if it can read its marker. Admin only; audited *(0.4.3, not in 0.4.2)*
- `relish verify`: Check the cluster runs exactly the published release: each node's bun and this relish, by SHA-256 and release signature
- `relish gitops`: Show or change the cluster's GitOps configuration
  - `relish gitops status`: Show the cluster's GitOps configuration, sync status and what GitOps owns. Credentials are never shown
  - `relish gitops set <PATH>`: Replace the cluster's GitOps configuration from a TOML file holding a `[gitops]` section (admin only; audited). Credentials in it are sealed with the cluster master key before they reach Raft
  - `relish gitops disable`: Turn GitOps off for the whole cluster (admin only; audited). What GitOps wrote stays in place

### Learn

See [under the hood](06_under-the-hood.md).

- `relish manual [CHAPTER]`: Read the built-in manual (searchable TUI; --web for the browser)
  - `relish manual examples`: Write the embedded example configs into a directory
- `relish source [QUERY]`: Browse and fuzzy-search the source this binary was built from

### Contributor tools

See [dev cluster](../README.md#dev-cluster).

- `relish dev`: Manage a local dev cluster (Lima VMs)
  - `relish dev create [NAME]`: Create a new dev cluster
  - `relish dev status [NAME]`: Show dev cluster status
  - `relish dev shell <NODE>`: Open a shell on a node
  - `relish dev stop [NAME]`: Stop a dev cluster (VMs stay on disk)
  - `relish dev start [NAME]`: Start a stopped dev cluster
  - `relish dev destroy [NAME]`: Destroy a dev cluster (delete all VMs)
  - `relish dev test [FILTER]`: Run tests in a Linux VM (all Linux-gated tests enabled)
  - `relish dev disk`: Show disk usage in the test VM
  - `relish dev clean`: Clean cargo build artefacts in the test VM
  - `relish dev keygen --out <OUT>`: Generate an Ed25519 release signing keypair
  - `relish dev sign-binary --key <KEY> <BINARY>`: Sign a binary, producing a detached .sig envelope
  - `relish dev countersign-binary --external-key <EXTERNAL_KEY> <BINARY>`: Add your external signature to a release binary's .sig envelope, keeping the release signature as it is (no release key needed)
<!-- relish-commands:end -->
