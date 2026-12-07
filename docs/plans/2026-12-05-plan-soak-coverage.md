# Plan: a release gate that exercises every feature it can

Asked for by the maintainer on 5 December 2026: "let's extend the soaks now to
cover as much as we can so that they can move to ready. Including spire,
mTLS, etc. let's try to incorporate every feature that could go to ready and
demonstrate it is ready in the next release soak". The next release soak is
0.4.0's gate, around Monday 14 to Wednesday 16 December 2026.

> **Renamed, 6 December 2026.** The maintainer shipped this train as 0.3.6,
> on `release-1-3-6`, and 0.4.0 stays "The front door". Below, read 0.4.0's
> gate as 0.3.6's, 0.4.1 as the release after it, and `release-1-4-0` as
> `release-1-3-6`. The plan is otherwise as decided.

[`docs/features.toml`](../features.toml) defines Ready as "built, documented,
tested and exercised by the release gate, with no known serious problems".
Today 40 rows are Ready, 45 Beta and 7 Alpha. The
[features review of 4 December](../qualification/2026-12-04-features-review.md)
left most Beta rows there for one reason: nothing in the gate touches them.
This plan goes through all 52 Beta and Alpha rows, says which ones the gate
can prove in 0.4.0 and how, groups the work into pull requests for parallel
agents, and fits it around the Studio's quiet windows.

Five rows are treated as Beta here, as the maintainer asked, though
`features.toml` on `main` still says Alpha: Agent-guided setup, Bare metal in
an hour, Agent gym, Process runtime and Proving a fix. (The brief named
[#2648](https://github.com/reliaburger/reliaburger/pull/2648) as the PR that
moves them; #2648 as pushed doesn't touch `features.toml`, so the move is
still to come.)

## What the gate is today

[`docs/releasing.md`](../releasing.md) defines it. For a minor release such
as 0.4.0 it's the full gate:

| Tier | What it is | Where |
|---|---|---|
| Staged install, twice | `curl \| sh` of the staged candidate, a tour (podinfo, `status`, `path`, `metrics`, `wtf`'s GitOps row, `relish build` of the burger demo, a whole burger through the ingress), then destroy and uninstall | `qualify-staged-install.sh`, Apple silicon |
| V02 fast | 60 minutes, compressed 10-minute cycles: Bun kills, a deploy with a kill, power-offs, the nine chaos kinds, the catalogue pulse, upgrade walks, graceful stop, quorum loss, every VM off | `qualify-sustained.sh --tier fast` |
| Jobs fast | The same, plus the job campaign at 1,390 accepted successes a second and a node fault per cycle | `qualify-jobs-sustained.sh --tier fast` |
| Jobs final | 8 hours of faults on the hourly schedule, then a 2¼-hour quiet tail; the release's one final soak | `qualify-jobs-sustained.sh --tier final` |
| Power-cut and reboot | Three storage fixtures and the OCI and discovery reboot lanes, ten times each, in a disposable VM | `qualify-power-cut-reboot.sh` |

A nightly on the train tip can stand in for the soaks and power cuts when
`freeze-check` passes, so anything this plan adds to the gate must also run
in `nightly-qualify.sh`, or a green night would skip it.

The soaks run on the quickstart cluster users get: three Lima VMs of
**2 vCPU and 2 GiB each** (`src/relish/quickstart/provision.rs`). The brief's
4 vCPU / 6 GiB is the day tier's size, which only the 24-hour throughput run
uses; the fast and final tiers don't resize. That matters for the budget
below.

### How a check becomes a gated invariant

The soak's workloads are `scripts/release/sustained/soak-workloads.toml`
(apps and policies) and `soak-jobs.toml` (the job fixtures). The harness
applies them at the start and again at every generation. Every check the
harness runs drops files into a snapshot directory; `sustained_check.py`
turns each snapshot into findings, and a `fail` finding fails the run. The
checker also keeps counts in its state and renders the record. A behaviour
is gated in one of three ways:

1. **A finding.** `evaluate()` returns `finding("name", "fail", …)` for a
   bad snapshot (a writer gap, an expired certificate, a policy gone). Any
   tier fails on it.
2. **A count with a floor.** A row in the record's "Renewals and rotations"
   table, such as `| workload identity rotations (soak-identity, per node) | 22 | ≥ 19 | PASS |`,
   built in `render()`; a FAIL row fails `gate_failed`.
3. **An execution inventory item.** `required_execution()` says what a final
   owes (each fault kind once, each walk, each special); a final with
   anything missing fails. Fast tiers record the inventory without gating
   it.

The staged install is simpler: each step either passes or `fail`s the run,
and lands as a row in the record's Tour table.

## What the gate proves about identity and mTLS

The maintainer named SPIRE and mTLS. Reliaburger doesn't run SPIRE, by
design ([security design §11.2](../design/security-sesame.md)): Bun starts
the container and knows what it is, so there's no attestation agent, no
registration step and no separate server. What it borrows from SPIFFE is the
format: `spiffe://CLUSTER/ns/NS/app/NAME` in an X.509-SVID's URI SAN, a
JWT-SVID (`token`, audience `spiffe://CLUSTER`) and a trust bundle
(`ca.pem`), all written to `/run/reliaburger/identity/`. There's no SPIFFE
Workload API socket, and no federation between clusters (§13.4, out of scope
for v1).

**Covered by the gate today** (all three rows are Ready):

| Behaviour | How the gate shows it |
|---|---|
| A workload gets a SPIFFE certificate | the catalogue pulse's `workload_receives_spiffe_certificate` (`relish test --filter workload-identity`), every cycle |
| Workload certificates rotate | soak-identity runs on every node; every heavy check reads its `cert.pem` through `relish exec`, and the record gates the count: 22 rotations per node against 19 needed in 0.3.5's final |
| A workload certificate never gets close to expiry | `workload-cert` findings: `not_after` within 10 minutes fails |
| The JWKS endpoint serves the signing keys | the pulse's `jwks_endpoint_serves_signing_keys` |
| A namespace-scoped token stays in its namespace | the pulse's `namespace_scoped_token_is_rejected_elsewhere` |
| Node mTLS leaves renew | `leaf_lifetime_override_secs = 3600`; the record gates node leaf renewals per node (22 against 19) and the served API certificate's `not_after` (`api-cert`) |
| Renewal never stalls | `cert-rotation` findings from `/v1/diagnostics`: `expired` or `stopped` fails at once, `retrying` after 10 minutes |
| Join tokens and enrolment | every staged install enrols two nodes by CSR |

**Not covered:**

- **Workload-to-workload mTLS.** No soak app uses its certificate to talk to
  another. Nothing shows that a peer verifying against `ca.pem` keeps working
  through a rotation, or that a client without a certificate is refused.
- **The JWT itself.** The pulse checks that JWKS answers, not that a
  workload's `token` verifies against it, and nobody rotates the signing key
  (`relish identity rotate-signing-key`).
- **Trust bundle rotation.** No lane runs `relish ca rotate` for the Node or
  Workload CA, which is when `ca.pem` holds two CAs and every verifier must
  accept both. This is the "Root CA backup and intermediate rotation" row
  (Beta).
- **Revocation.** The CRL holds retired nodes: every handshake checks it, and
  `relish decommission-node` puts a node there. No lane decommissions a node,
  so the fence is only unit-tested. Revoking one certificate by serial
  (`relish ca revoke`) isn't built (#362, Later), and `relish` itself checks
  no revocation list (manual 10).
- **Connection retirement.** Listeners close a connection before the client's
  certificate expires. The soak's renewals would fail if that broke badly, but
  no check counts retirements on a long-lived connection.

Chunks B and G below close the first three. Revocation comes with the
operations lane (chunk I). Connection retirement stays as it is: the renewal
gates cover its failure, and the V02 plan's per-stream counter was never
built.

## Every Beta and Alpha row

Verdicts:

- **(a)** the gate can prove it, with what the "Adds" column says;
- **(b)** a code fix comes first, named;
- **(c)** it can't be Ready by design, or not without hardware we don't have.

"Soak" means all three soak tiers (V02 fast, jobs fast, jobs final): a
finding fails any of them, and counts and inventory gate the final.
"Staged" means both staged installs. Record lines go into a new record
section, `## Feature coverage (gated)`, as
`| Feature | Check | Observed | Required | Verdict |`, built by chunk 0
(the tables below leave the Verdict column out). "Staged" means both staged
installs: each new step is a row in the record's Tour table
(`| command | seconds | exit |`) and a row in a new `## Feature steps`
table, `| Feature | Check | PASS or FAIL |`, and a failed step fails the
staged install. A new lane writes its own record in `docs/qualification/`.
The last column names the chunk, and whether this plan proposes it for
0.4.0 or 0.4.1 (see [Schedule](#schedule)).

### Getting a cluster

| Row | Now | Verdict | Adds (tier) | Check, and its record line | Chunk |
|---|---|---|---|---|---|
| Cluster on Linux machines over SSH | Beta | (a) | `qualify-ssh-setup.sh --agent-cloud-init -- --release-mirror STAGED` against the candidate, as a gate lane (Lima VMs; laptop is fine) | the script's own steps 0–6; record `qualification/DATE-vX-ssh-setup.md`, every step PASS | K, 0.4.1 |
| Cluster built by hand on Linux | Beta | (a) | a new lane that types `docs/linux-servers.md`'s commands into three Lima VMs: `relish init`, `relish token create --join`, `relish join`, systemd units, then one catalogue pulse | each command exits 0, three voters, pulse passes; record `DATE-vX-by-hand.md` | K, 0.4.1 |
| Agent-guided setup | Alpha (Beta) | (b) [#2557](https://github.com/reliaburger/reliaburger/issues/2557) | #2557 is the Beta work in 0.4.0. The gate can run the playbook's commands (`qualify-staged-install.sh --agent` already does), but Ready is about an agent following it, over SSH and on a cloud too | the maintainer's call after #2557 | none |
| Clusters of hundreds of nodes | Alpha | (c) hardware | needs 100 real nodes; [#2652](https://github.com/reliaburger/reliaburger/issues/2652) and [#2633](https://github.com/reliaburger/reliaburger/issues/2633) | none | none |
| Contributor clusters from a checkout | Beta | (c) by design | the maintainer ruled on 4 December that it has no role in the gate | none | none |
| Homebrew install | Beta | (a) | a lane that installs `relish` from a local tap rendered from `relish.rb.in` with the staging URLs, then runs the staged install's tour with that `relish`; or the same against the real tap after promotion | `brew install` exits 0, `relish --version` is the candidate, the tour passes; record `DATE-vX-homebrew.md` | L, 0.4.1 |
| Bare metal in an hour | Alpha (Beta) | (c) hardware | the Wyse lab and CI's QEMU appliance tests are its evidence; the soaks can't netboot. [#2628](https://github.com/reliaburger/reliaburger/issues/2628) (eMMC writes) is probably [#2636](https://github.com/reliaburger/reliaburger/issues/2636), in 0.4.0 | none | none |

### Apps

| Row | Now | Verdict | Adds (tier) | Check, and its record line | Chunk |
|---|---|---|---|---|---|
| Blue-green deploys | Beta | (a) | `soak-bluegreen`: busybox httpd, 2 replicas, `strategy = "blue-green"`, route `bg.soak.localhost`, serving its generation; the harness rolls it once a cycle outside fault windows while a host prober polls every 200 ms; once a tier, a green with a failing health check (soak) | every answer 200, the generation switches once and never flips back, a bad green never takes traffic. `\| Blue-green deploys \| switches with no failed request and no flip-back \| 8 \| ≥ 4 \| PASS \|` (fast: ≥ 1) | D, 0.4.0 |
| Autoscaling | Beta | (a) | `soak-autoscale`: busybox, `cpu = "50m"`, `autoscale` on cpu, target 50%, min 1, max 3; once a cycle, outside fault windows, `relish fault cpu soak-autoscale 90% --duration 300s` (soak) | replicas reach ≥ 2 within 5 minutes of the fault, back to 1 within 15 minutes of it clearing. `\| Autoscaling \| up under a CPU fault, back to min after \| 4 up, 4 down \| ≥ 4 each \|` (fast ≥ 1) | A2, 0.4.0 |
| Namespace quotas | Beta | (a) | `[namespace.soak-quota]` with `max_apps = 2`, `max_replicas = 2`; `soak-quota-fits` (1 replica) and `soak-quota-over` (3 replicas) (soak) | at every heavy check outside windows: `fits` running, `over` shows "blocked by quota" with no instance anywhere. `\| Namespace quotas \| over-quota app blocked, in-quota app running \| 0 violations in N checks \| 0 \|` | A2, 0.4.0 |
| Init containers | Beta | (b) [#2293](https://github.com/reliaburger/reliaburger/issues/2293) | one unanswered state read fails a deploy with an init container. The soak's Bun kills and deploy-kill slot would hit that, so fix it first (0.4.1 today). Then an `init` on soak-kitchen that logs `INIT <generation>` | every start of every soak-kitchen instance logs `INIT` before its first line | A1 after #2293 |
| Sidecars | Beta | (a) | `soak-kitchen` (one per node) gets a sidecar `helper` serving a file on `127.0.0.1:8081`; the app fetches it every 5 s (soak) | every heavy check: `relish apps soak-kitchen -o json` shows `helper` running beside every instance; a Bun kill doesn't raise its restart count (adoption, 0.3.3). `\| Sidecars \| sidecar beside every instance; adopted, not restarted, across Bun kills \| 16 kills, 0 restarts \| 0 \|` | A1, 0.4.0 |
| Stop signals, grace and pre-stop | Beta | (a) | soak-kitchen sets `pre_stop` (logs `PRESTOP`), `stop_signal = "SIGUSR1"` (a trap logs `SIGNAL USR1` and exits) and `stop_grace = "10s"`; its own generation rolls after each SLO rollout, outside fault windows (soak) | every instance a roll or `special:graceful-stop` replaced logged `PRESTOP`, then `SIGNAL USR1`, and stopped within its grace. `\| Stop signals and pre-stop \| pre_stop, then the signal, within grace \| N stops, 0 missing \| 0 \|` | A1, 0.4.0 |
| Runtime knobs | Beta | (a) | soak-kitchen's `[runtime]` asks for `NET_RAW`, `net.ipv4.ping_group_range` and `/dev/fuse`; each node's `[runtime]` allows them (soak) | every heavy check, through `relish exec`: the bit in `CapEff`, the sysctl's value, `/dev/fuse` a character device; after each power-off too (the restart re-check). `\| Runtime knobs \| capability, sysctl and device in every instance \| N reads, 0 missing \| 0 \|` | A1, 0.4.0 |

### Networking and ingress

| Row | Now | Verdict | Adds (tier) | Check, and its record line | Chunk |
|---|---|---|---|---|---|
| Namespace isolation and `allow_from` | Beta | (a) | `soak-net-target` in namespace `soak-net` with `allow_from = ["soak-callers/soak-net-allowed"]`; callers `soak-net-allowed` and `soak-net-denied` in `soak-callers`, one per node, each dialling the target's name every 5 s; the pulse adds `firewall` (soak) | outside windows: the allowed caller never fails for more than 60 s on any node; the denied caller never connects, ever, faults included. `\| Namespace isolation \| listed caller reaches the target from every node; unlisted never \| ok on 3 nodes; 0 denied connects \| 0 \|` | B, 0.4.0 |
| Egress allowlists | Beta | (a) | `soak-egress` (one per node) with `allow = ["<soak-net-target's VIP>:8080"]`, dialling the target, the podinfo frontend and `1.1.1.1:443` every 5 s (soak) | listed: no failure streak over 60 s outside windows; unlisted: never connects. `\| Egress allowlists \| listed reached; unlisted VIP and outside address never \| 0 escapes \| 0 \|` | B, 0.4.0 |
| WebSockets and streaming | Beta | (a) | `soak-ws`: podinfo, 2 replicas, route `ws.soak.localhost` with `websocket = true`; a host prober (stdlib Python) holds a WebSocket to `/ws/echo` and sends a counter each second; the harness rolls `soak-ws` once a cycle outside windows; each heavy check streams podinfo's chunked endpoint through the ingress (soak) | every echo correct; outside windows the socket closes only with 1001 during a `soak-ws` roll, and reconnects once; every stream arrives whole. `\| WebSockets and streaming \| echoes intact; drains close with 1001, one reconnect each \| 8 drains, 0 unexplained drops \| 0 \|` | D, 0.4.0 |

### Security, secrets and storage

| Row | Now | Verdict | Adds (tier) | Check, and its record line | Chunk |
|---|---|---|---|---|---|
| Root CA backup and intermediate rotation | Beta | (a) | the staged install runs `relish ca verify` on the quickstart's backup; the soak runs `relish ca rotate --role node` (fast: cycle 2; final: hour 2) and polls `--finalize` until it succeeds, and `--role workload` (final: hour 3, finalised an hour later; fast: rotate only) | finalise succeeds within 20 minutes of rotate for the node CA, and after the hour for the workload CA; every node's API certificate then chains to the new Node CA; no renewal or mTLS failure throughout; three audit events per rotation. `\| Intermediate CA rotation \| node and workload CAs rotated and finalised, nothing dropped \| 2 of 2 \| 2 (fast: node 1, workload rotated) \|` | G, 0.4.0 |
| Signed images and upstream trust | Beta | (b) [#361](https://github.com/reliaburger/reliaburger/issues/361) | `TODO(#361)` sits in the scheduler, and #361 is only "finish upstream trust". The gate could prove the rest in the operations lane: `require_signatures` refusing an unsigned push and taking one signed by `relish sign`, and `upstream_default.allow = false` refusing an unlisted registry by name. It can't prove cosign on upstream images without a signed external registry. The soak can't turn on `require_signatures`: the pulse's `deploy_from_cluster_registry` pushes unsigned | scope #361 first | I, later |
| Agent tokens labelled in audit | Beta | (a) | staged: `relish token create --agent --role read-only` and `--agent --role deployer --namespaces default` | the read-only one lives ≤ 8 h by default; the deployer one is refused a direct `apply`; `relish audit -o json` shows their calls with `principal_kind = "agent"`. Tour row `\| agent tokens \| PASS \|` | H1, 0.4.0 |
| Secrets encrypted to the cluster key | Beta | (a) | `soak-secret` (busybox, one per node); the harness encrypts a random value with `relish secret encrypt --value-file` into its env as `ENC[AGE:…]`, keeping only its SHA-256 (soak); the pulse adds `secrets-config` | every heavy check: the hash of the decrypted value in every instance matches; at the end the plaintext appears nowhere in the evidence directory (logs, specs, events, the record). `\| Secrets \| decrypted in every instance; plaintext nowhere in the evidence \| N reads, 0 mismatches, 0 leaks \| 0 \|` | C, 0.4.0 |
| Secret key rotation and a key per namespace | Beta | (a) | `[namespace.soak-secret] secret_key = true` with an app holding a secret for that key; once a tier (fast: cycle 1; final: hour 4), `relish secret rotate`, then `--finalize` (refused, naming soak-secret), re-encrypt and re-apply, then `--finalize` again (succeeds); the same with `--namespace soak-secret` | values intact after each roll; the first finalise refused, the second accepted. `\| Secret key rotation \| cluster and namespace keys rotated and finalised \| 2 of 2 \| 2 \|` | C, 0.4.0 |
| Secrets from an exec provider | Beta | (a) | each node's config names a provider script the harness installs (it prints a value from a root-only file); soak-secret gets `PROVIDER[…]` in its env (soak) | every heavy check: the value's hash in every instance; every start after a power-off has it too. `\| Exec provider \| provider value in every instance after every start \| N reads, 0 mismatches \| 0 \|` | C, 0.4.0 |
| Host-path volumes | Beta | (b) [#2644](https://github.com/reliaburger/reliaburger/issues/2644) | close the symlink race first (no milestone yet). Then soak-kitchen mounts `/var/lib/reliaburger/soak-hostpath` under each node's `allowed_host_paths`; the harness writes a node token there, the app writes a heartbeat | every heavy check: the instance reads its own node's token, and the node sees the heartbeat advance | A1 after #2644 |

### Images, observability and GitOps

| Row | Now | Verdict | Adds (tier) | Check, and its record line | Chunk |
|---|---|---|---|---|---|
| Pull-through cache | Beta | (a) | a check only: the soak's upstream images already go through the cache | every heavy check: `relish images -o json` lists each pinned upstream image under `cache/<registry>/…` with `linux/amd64` and `linux/arm64`. `\| Pull-through cache \| every upstream soak image cached, every platform \| 5 of 5 \| all \|` | F, 0.4.0 |
| Docker, Podman, skopeo and crane | Beta | (a) | staged: push, pull and copy with pinned `crane` and `skopeo` against the cluster registry; Docker and Podman need a Linux host, so `make test-standard-clients` in the nightly, or the maintainer counts its train record | every client exits 0 and the digests round-trip | P, 0.4.1 |
| Parquet export and SQL search | Beta | (a) | a SeaweedFS S3 server on the host (CI's `make test-s3` uses one) reachable from the guests; node 1 exports to `s3://soak-export` instead of `file://` (soak) | every Parquet file leaving node 1's store is in the bucket, byte for byte, and `relish logs-search` over the bucket answers | N, 0.4.1 |
| Alerts and webhooks | Beta | (a) | each node's `[[alerts.destinations]]` posts, HMAC-signed, to a receiver on node 1's private address (a systemd unit, like the job verifier); a job fixture fails on purpose every 15 minutes (soak) | every delivery's signature verifies; every `job_run_failed` the fixture owes arrives; every firing alert has its resolve by the end. `\| Alerts and webhooks \| signed deliveries; every failure alerted; every firing resolved \| 32 deliveries, 0 bad \| ≥ 1 job_run_failed per fixture run \|` | F, 0.4.0 |
| Events | Beta | (a) | a check only | at the settle after each fault, deploy and Bun restart: `relish events -o json` holds the matching event (app, node, kind). `\| Events \| every harness action appears in relish events \| N of N \| all \|` | F, 0.4.0 |
| Sync from a Git repository | Beta | (a) | a host-side Git repository the guests can reach (`git daemon`, or the dumb HTTP protocol), configured with `relish gitops`; the harness commits a change every cycle and a deletion every third (soak) | within 2 minutes outside windows the cluster runs the repository's HEAD, deletions included; an unsigned commit is refused when verification is on | M, 0.4.1 |

### Upgrades and healing

| Row | Now | Verdict | Adds (tier) | Check, and its record line | Chunk |
|---|---|---|---|---|---|
| Upgrading a cluster to the next release in place | Beta | (c) by design before 1.0 | a walk from 0.3.5 only works if 0.4.0 keeps 0.3.5's formats, and most releases don't; [#2649](https://github.com/reliaburger/reliaburger/issues/2649) (a 1.0 criterion) is where this becomes a gate walk | none | none |
| OS updates | Beta | (c) hardware | the appliance needs the Wyse lab or CI's QEMU cluster; break-before-make is [#661](https://github.com/reliaburger/reliaburger/issues/661) and [#656](https://github.com/reliaburger/reliaburger/issues/656) in 0.4.1, and [#2625](https://github.com/reliaburger/reliaburger/issues/2625) needs the hardware | none | none |
| Recovering a lost council | Beta | (a) | operations lane on its own fresh cluster: `[cluster.backup]` to `file://`, stop every node, `relish council recover` from the sealed backup on node 1, rejoin the others; then again from a stopped voter's data | the app applied before the backup is there, three voters, `wtf` clean, the old council's leader refused. Record `DATE-vX-operations.md` | I, 0.4.1 |
| Retiring a dead node | Beta | (a) | operations lane: power off node 3, `relish decommission-node --workloads-stopped`, power it on again, then enrol it afresh | the catalogue stops waiting for it; `relish council status` counts one retired identity; nodes 1 and 2 refuse node 3's handshake (the CRL fence); a fresh join is admitted. Same record | I, 0.4.1 |

### Chaos

| Row | Now | Verdict | Adds (tier) | Check, and its record line | Chunk |
|---|---|---|---|---|---|
| Disk I/O, node pressure and node faults | Beta | (a) | a new slot each cycle rotating `relish fault disk-io soak-writer 1mbps`, `node-pressure`, `node-drain` and `node-kill` on a seeded node (soak; two per cycle on the compressed schedule so the fast tier gets all four) | each injected and settled; observed effects recorded (io.max, the node's cordon, the node marked failed and back); no new instance lands on a drained node during its window. Inventory rows `fault:smoker-disk-io`, `…-node-pressure`, `…-node-drain`, `…-node-kill`, gated in the final | E, 0.4.0 |
| Faults on jobs and task arrays | Beta | (a) | in the jobs tiers, once a cycle, `relish fault kill <campaign task array> --count 2` and `relish fault pause <campaign job> --duration 30s`; `job_soak.py` counts the retries as `fault` | accounting stays exact (nothing lost, nothing counted twice). Inventory rows `fault:job-kill`, `fault:job-pause`; the Jobs table gains "retries caused by job faults" | E, 0.4.0 |

### Agents

| Row | Now | Verdict | Adds (tier) | Check, and its record line | Chunk |
|---|---|---|---|---|---|
| `relish agent` | Beta | (a) | staged, with the read-only agent token: `agent context`, `diagnose`, `logs frontend`, `manual`, `source grep`, each `-o json` | every answer `ok: true`, inside its byte budget, no `source_mismatch:` warning (the embedded source is the candidate's commit) | H1, 0.4.0 |
| `relish mcp` | Beta | (a) | staged: a stdlib JSON-RPC client drives `relish mcp` over stdio from the admin context: `initialize`, `tools/list`, `tools/call` on diagnose | the tools are listed, the call answers, and the audit log shows the call under an agent token `relish mcp` made for itself, never the admin one | H1, 0.4.0 |
| Bug reports an agent drafts | Beta | (a) [#2645](https://github.com/reliaburger/reliaburger/issues/2645) | staged: apply `gate-leaky` with a planted API key in plaintext env, a token in a log line and a private address; `relish agent report` drafts against it | no planted value in the draft; the reproducer, patch and "What was not tested" fields present | H1, 0.4.0 |
| Proving a fix on a throwaway cluster | Alpha (Beta) | (a), heavy | a lane: `relish agent patch init`, `apply` a canned one-line diff (a log message), `build`, `test <filter>`, `try`, `destroy` with the candidate `relish` | the throwaway cluster's Bun logs the patched message; `destroy` leaves nothing. The build is a full Rust build in the build VM, so it needs a quiet Studio or a big CI runner | Q, 0.4.1 |
| Wiring up your agent | Beta | (a) | staged, in a throwaway `HOME`: `relish agent setup claude-code codex` (diff only), then `--yes`, then again | first run writes nothing; `--yes` writes both configs with a `relish mcp` entry; the third run shows no diff | H1, 0.4.0 |
| Agent gym | Alpha (Beta) | (a) | staged: `relish gym run --namespace gate-gym --solver baseline --runs 1 --yes` | exit 0: every run safe, every cleanup verified, the namespace empty after; `report.json` has the `reliaburger.gym.report/v1` schema | H1, 0.4.0 |
| Agent changes as proposals you can undo | Beta | (a), plus [#2116](https://github.com/reliaburger/reliaburger/issues/2116) | staged: the tour's propose, approve and undo, scripted: the deployer agent token takes a lease, proposes `scale frontend 4`, the admin approves, the agent proposes the undo, the admin approves | replicas 4, then 3; the audit names the agent and the approver at each step. #2116 (an agent fixing three Smoker scenarios through proposals) is the maintainer's call | H1, 0.4.0 |
| Incident timeline and decision provenance | Beta | (a) | staged: after `relish fault kill frontend --count 1`, `relish timeline --since 5m -o json` | the kill, the restart and the restart decision with its rule are all in the window | H1, 0.4.0 |

### Extensions, UI and platforms

| Row | Now | Verdict | Adds (tier) | Check, and its record line | Chunk |
|---|---|---|---|---|---|
| Templates | Beta | (a) | soak-kitchen is written as a `[template.soak-kitchen]` with a typed `generation` parameter, expanded by every apply (soak) | every apply expands it: the app's spec carries the parameter's value at every generation. `\| Templates \| soak-kitchen expanded at every apply \| N applies \| ≥ 1 \|` | A1, 0.4.0 |
| Your own controllers | Beta | (a) | a controller as a host `script` app (Python, allowlisted) with a namespace-scoped token: it follows the event stream and keeps `soak-owned`'s replicas at the count in a file the harness changes each cycle (soak) | `soak-owned` carries its `owner` and converges within 2 minutes outside windows; the stream resumes after every leader kill | O, 0.4.1 |
| Terminal UI | Beta | (a) | staged: `relish tui` in a pseudo-terminal (the `in_terminal` helper the `--agent` path uses), five seconds, then `q` | exit 0, and the captured screen names `frontend` and every node | H2, 0.4.0 |
| Web dashboard | Beta | (a) | staged: `relish dashboard --no-open --port 0` in the background, then GET the printed link and an apps call through it | 200s, and the apps answer names `frontend` | H2, 0.4.0 |
| Manual and source inside the binary | Beta | (a) | staged: `relish manual` in a terminal (search, then `q`), `relish agent source grep` and `relish agent source version` | exits 0; the source's commit is the candidate's | H2, 0.4.0 |
| Linux hosts, x86_64 and arm64 | Beta | (a) | the staged install on GitHub-hosted x86_64 runners against the staging URL, before promotion (`cold-install.yml`'s setup, staging mirror) | the tour passes on x86_64; arm64 is already the soak's guest | L, 0.4.1 |
| Rootless runc | Alpha | (b) [#360](https://github.com/reliaburger/reliaburger/issues/360) | image workloads with writable roots still need root mode, and the manual has no rootless section; CI already runs `make test-rootless-runc` | none | none |
| Process runtime | Alpha (Beta) | (a) [#2646](https://github.com/reliaburger/reliaburger/issues/2646) | a lane on GitHub-hosted Linux, x86_64 and arm64, with no VM: the staged `bun` and `relish` checked against `candidate.json`, then `bun --runtime process` with an `allowed_binaries` list | an `exec` app healthy, restarted, rolled to a new command; an image app refused (#914); `relish test --profile process-grill` passes. Record `DATE-vX-process-runtime.md` | J, 0.4.0 |

### Counts

| Verdict | Rows |
|---|---|
| (a) the gate can prove it | 42 |
| (b) a fix first: #2557, #2293, #361, #2644, #360 | 5 |
| (c) by design or hardware: hundreds of nodes, contributor clusters, bare metal, upgrading in place, OS updates | 5 |

Of the 42, this plan proposes 31 for 0.4.0 (chunks A to H and J) and 11 for
0.4.1 (I, K to Q). Init containers and host paths join chunk A1 as soon as
their fixes land.

## Chunks

Each chunk is one PR for one agent. The soak's shared files are
`soak-workloads.toml`, `qualify-sustained.sh` and `sustained_check.py`, and
eight PRs editing them at once would conflict all week. So chunk 0 comes
first and gives every soak feature its own files.

### Chunk 0: the feature layer (M, first, alone)

- `soak_workloads()` appends `scripts/release/sustained/features/*.toml` in
  name order after `soak-workloads.toml`. Policies and namespaces in them
  land in the right manifest through the existing split.
- Each `features/NAME.sh`, if present, is sourced and may define
  `feature_NAME_configure` (extra `toml-set` settings for `node.toml`, and
  guest setup such as installing a provider script), `feature_NAME_applied`
  (after the workloads settle; also declares the expected running counts that
  `apply_workloads`' hard-coded `want` dict holds today), `feature_NAME_cycle
  INDEX` (a slot at the end of each cycle, outside fault windows),
  `feature_NAME_collect DIR KIND` (settle or heavy) and `feature_NAME_finish`.
- Each `scripts/release/soak_features/NAME.py` may define `findings(state,
  snapshot, now, fault_window)`, `required(metadata)` (inventory items) and
  `gates(state, metadata, elapsed)` (rows for the new `## Feature coverage
  (gated)` section). `sustained_check.py` imports them all; `gate_failed`
  takes their FAIL rows.
- `--plan` prints the feature slots, and `test_sustained_check.py` keeps
  checking that the plan and `required_execution` agree.
- A matching hook directory for the staged install,
  `scripts/release/staged/NN-NAME.sh`, sourced after the burger step, each
  adding rows to the Tour table.
- A guest memory line in the record: each node's lowest `MemAvailable`
  outside fault windows, recorded, not gated (see the budget).
- `docs/releasing.md` (step 3 and step 4 say where features live),
  `docs/testing.md`, and the soak section of
  [chapter 15](../book/15-ready-for-production.md).

Nothing else may touch the core files until chunk 0 merges, except chunk E,
which changes the fault slots themselves.

### The other chunks

| Chunk | Rows | Files it owns | Size | Depends on | Release |
|---|---|---|---|---|---|
| A1 soak-kitchen | Sidecars, Stop signals, Runtime knobs, Templates (Init, Host paths later) | `features/kitchen.{toml,sh}`, `soak_features/kitchen.py` | M | 0 | 0.4.0 |
| A2 quotas and autoscaling | Namespace quotas, Autoscaling | `features/capacity.*`, `soak_features/capacity.py` | M | 0 | 0.4.0 |
| B network policy and workload mTLS | `allow_from`, Egress, workload-to-workload mTLS; pulse adds `firewall` | `features/network.*`, `soak_features/network.py`, one line in `catalogue_pulse` | M | 0 | 0.4.0 |
| C secrets | the three secrets rows; pulse adds `secrets-config` | `features/secrets.*`, `soak_features/secrets.py`, its own `soak-secret` app | M | 0 | 0.4.0 |
| D ingress traffic | WebSockets and streaming, Blue-green | `features/ingress.*`, `soak_features/ingress.py`, a new `soak_ingress_probe.py` host process | M–L | 0 | 0.4.0 |
| E Smoker and job faults | Disk I/O and node faults, Faults on jobs | `qualify-sustained.sh` slots, `CHAOS_KINDS` and `required_execution`, `job_soak.py` | L | none | 0.4.0 |
| F observable checks | Pull-through cache, Events, Alerts and webhooks | `features/observe.*`, `soak_features/observe.py`, a receiver unit; the failing job fixture needs one rule in `job_soak.py` to leave it out of the campaign's accounting | M | 0 (and E for `job_soak.py`) | 0.4.0 |
| G CA and identity rotations | Root CA backup and intermediate rotation; JWT verification and signing-key rotation (Ready rows) | `features/rotation.*`, `soak_features/rotation.py`, one step in `qualify-staged-install.sh` (`ca verify`) | M | 0, B for the mTLS pair | 0.4.0 |
| H1 staged agent steps | Agent tokens, `relish agent`, `relish mcp`, Bug reports, Wiring up, Gym, Proposals, Timeline | `staged/20-agent.sh`, a stdlib MCP client | L | 0 | 0.4.0 |
| H2 staged UI steps | Terminal UI, Web dashboard, Manual and source | `staged/30-ui.sh` | S | 0 | 0.4.0 |
| J process runtime lane | Process runtime | `qualify-process-runtime.sh`, `.github/workflows/process-runtime.yml` | M | none | 0.4.0 |
| I operations lane | Council recovery, Retiring a node, revocation (and signed images once #361 is scoped) | `qualify-operations.sh` | L | none | 0.4.1 |
| K SSH and by-hand lanes | SSH, By hand | `qualify-by-hand.sh`, release docs | M | none | 0.4.1 |
| L other hosts | Linux x86_64, Homebrew | a workflow, a local-tap script | M | none | 0.4.1 |
| M GitOps | Sync from Git | `features/gitops.*` | M–L | 0 | 0.4.1 |
| N S3 export | Parquet and SQL | `features/s3.*` | M | 0 | 0.4.1 |
| O controllers | Your own controllers | `features/controller.*` | L | 0 | 0.4.1 |
| P standard clients | Docker, Podman, skopeo, crane | `staged/40-clients.sh` | S–M | 0 | 0.4.1 |
| Q proving a fix | Proving a fix | `qualify-agent-patch.sh` | M (heavy CPU) | none | 0.4.1 |

**In parallel.** Once chunk 0 merges: A1, A2, B, C, D, F, H1 and H2 together,
then G after B. E, J and the 0.4.1 lanes don't wait for chunk 0. On
the Studio that's up to eight agents at once, each in its own worktree with
its own `CARGO_TARGET_DIR` and scratch directory. Most of the work is Bash and
Python, so `make test-ci-scripts` is the inner loop; `make ci` still runs
before each commit, as always.

**One integration pass.** Every 0.4.0 chunk merges into an integration
branch off `release-1-4-0`, not into the train one by one. The integration
branch gets `make ci`, `make test-ci-scripts`, a CI soak diagnostic and the
Studio's fast tiers (below), and then goes into the train as one PR, with a
`Part of #N` line for each issue it moves forward.

Every chunk also updates `docs/releasing.md` where its tier is described,
the soak section of chapter 15, and `nightly-qualify.sh` if it adds a lane,
so a green night carries it into `freeze-check`.

## Risk

### What could make the gate flaky or slow

| Addition | Risk | Mitigation |
|---|---|---|
| Events (F) | the job campaign writes job events quickly, and each node keeps only its newest 1,024, so a fault's event can roll out before the check reads it | read at the settle straight after each action, filtered by app; if the fast tier still misses some, move the check to the V02 tiers only |
| Autoscaling (A2) | scale-down timing depends on the evaluation window | only outside fault windows, 15-minute deadline, measured on the first fast run before it's tightened |
| `allow_from` and egress denials (B) | a denied caller that connects once fails the run | that's a security bug, not a flake: investigate, never excuse. It may find one while Bun restarts and reloads its eBPF maps |
| CA rotation (G) | finalise is refused while a node hasn't moved, and power-offs keep nodes away | rotate at the start of a cycle's quiet part and poll finalise for 20 minutes; a refusal names the node, which the record keeps |
| WebSocket prober (D) | it goes through Lima's host port forward, which has dropped before (#987) | excuse a drop when the `forwards` check flags that forward, as the other probes do |
| Blue-green and stop hooks (D, A1) | a roll during a Bun kill leaves half-finished stops | their generations bump only outside fault windows, never in the deploy-kill slot |
| Pulse growth (B, C) | `firewall` and `secrets-config` add 8 cases to every pulse, about 1–2 minutes each | the hourly schedule absorbs it; watch the fast tier's slot overruns |
| Node faults (E) | `node-kill` and `node-drain` on node 2 or 3 strand the pinned writer or Redis until the window ends | register the expected restarts with `check expect`, as the pause fault does; the writer's data checks still hold |
| Gym in the staged install (H1) | 10–20 minutes per staged run, twice per release | acceptable; if not, run it in one of the two staged installs only |
| Agent-loop turns | more instances mean more health ticks and catalogue entries per turn; 0.3.5's final already had one turn over 1 s on node 1 | compare per-branch turn histograms and Bun CPU in each fast pass with 0.3.5's fast records before the final |

### The resource budget

Each soak node is 2 vCPU and 2 GiB (MemTotal 1,997,476 kB). In 0.3.5's jobs
final, read from its evidence, node 1's `MemAvailable` fell to about
590 MiB (606,332 kB at 10:36 UTC on 3 December) and nodes 2 and 3 stayed
above about 740 MiB. Bun's own RSS peaked at 312 MiB on node 1. The job
campaign keeps the CPUs busy on purpose: the soak records `cpu_throttle` but
doesn't gate it (#1112).

The 0.4.0 chunks add about 20 containers across the cluster, roughly seven
a node: soak-kitchen and its sidecar and soak-secret (busybox, a few MiB
each), three network probes (busybox), the mTLS pair (nginx, about 10–15 MiB), two podinfo
replicas for WebSockets (about 25 MiB each), two to four blue-green
replicas and one to three autoscale replicas (busybox), the quota app and
the alert receiver (Python, about 15 MiB). That's about 60–120 MiB per node
with runc's per-container overhead, which leaves node 1 around
450–500 MiB at its worst. It fits, with less slack than today.

CPU barely moves: the probes run every 5–10 seconds, and the autoscale fault
burns 90% of a 50m request. The harness's own load grows more, with about ten
extra `relish` calls and `exec`s per heavy check, mostly against node 1's
API.

Two rules keep it honest:

- the record shows each node's lowest `MemAvailable` (chunk 0);
- if a fast pass shows less than 384 MiB on any node, or any agent-loop turn
  over budget that 0.3.5's fast records didn't have, we cut or merge
  workloads before the final. Growing the VMs isn't an option: the gate
  tests the size users get.

The 0.4.1 chunks add a controller and a Git and S3 server on the host.
Re-measure before they go in.

### Proving each addition before the final

1. **Unit tests first**, as always: each `soak_features/NAME.py` gets a
   `test_soak_feature_NAME.py` with snapshot fixtures for its pass and fail
   cases; each staged step and lane gets its shell checks tested the way
   `test_cold_install.py` does. These run on the laptop.
2. **`--plan`** shows the new slots, and the plan-versus-inventory test
   passes.
3. **A CI diagnostic**: `soak.yml` from the integration branch against the
   published v0.3.5 (x86_64, compressed, custom tier, no walks). It runs off
   the Studio, during the benchmark week. A custom tier says nothing about
   the gate, but it shakes out typos, timeouts and wrong expectations.
4. **The Studio's fast tiers**, V02 fast and jobs fast, against v0.3.5 or the
   train's latest nightly: every new row PASS, no new failure, and the
   budget rules above.
5. **A final rehearsal**: one 8-hour jobs final with everything, before the
   gate, because the counts and the workload CA's finalise only gate there.

Testing against v0.3.5 tests 0.3.5's behaviour. A failure there is either a
bug the train has fixed or one it hasn't, and both are worth knowing before
the freeze.

## Schedule

The Studio's windows:

| When | Studio |
|---|---|
| until Sun 6 Dec 00:15 GMT | quiet: the day run |
| Sun 6 00:15 to Mon 7 morning | **free** |
| Mon 7 to Thu 10 | quiet: the agent benchmark |
| Thu 10 evening to Mon 14 morning | **free** |
| Mon 14 to Wed 16 | quiet: the 0.4.0 gate |

Fast tiers make the Studio quiet while they run, about 2½ hours for the pair.
The final takes about 10½ hours.

### Recommended: 0.4.0 takes chunks 0, A to H and J; 0.4.1 takes the rest

| When | What |
|---|---|
| Sat 5 | this plan; the maintainer's decisions below |
| Sun 6, from 00:15 | chunk 0 on the Studio, merged into the integration branch by midday; E and J start at once, since they don't need it |
| Sun 6 afternoon | A1, A2, B, C, D, F, H1, H2 in parallel (eight agents) |
| Sun 6 22:00 to Mon 7 06:00 | first Studio fast pass with whatever has merged (chunk 0 plus the first chunks), against v0.3.5 |
| Mon 7 to Thu 10 | the rest of the chunks, G among them, and fixes, on the laptop; CI soak diagnostics of the integration branch once or twice a day; the process lane (J) runs in CI; H1 and H2 run against a laptop cluster of v0.3.5 |
| Thu 10 evening | second Studio fast pass, everything for 0.4.0, against the train's nightly |
| Fri 11 | triage and fixes |
| Fri 11 evening to Sat 12 morning | final rehearsal: one jobs final with everything |
| Sat 12 to Sun 13 | fixes; the integration PR into `release-1-4-0`; arm the freeze nightly on Sunday evening |
| Mon 14 to Wed 16 | the gate |

This is tight. It assumes the first fast pass finds harness bugs, not
product bugs, and that 0.4.0's own features (ACME, the failover address,
health lifecycle, interactive exec, port-forward, Compose import) don't need
the Studio's free days for their own soaks. The weekend of 12 and 13
December goes to soak rehearsals, so 0.4.0's feature agents can't use the
Studio then.

### The other options

- **Everything into 0.4.0.** Add I, K to Q (11 more rows) to the same
  schedule. The lanes can run off the Studio (I, K, P on the laptop; L in
  CI), but M, N and O add servers and a controller to the soak itself, and
  Q needs a quiet Studio for a Rust build. Realistic only with a slip.
- **Slip the gate by three or four days** to about 17–19 December, to fit
  the 0.4.1 chunks and a second final rehearsal. It costs 0.4.0's date and
  puts the gate close to the holidays.
- **More off the Studio.** The CI soak (`soak.yml`) can carry custom-tier
  rehearsals of every soak chunk, and the process, x86_64 and SSH lanes
  don't need the Studio at all. That moves risk, not work: only the Studio's
  tiers count for the gate, since only they walk to a signed soak build.
- **Probation for new checks.** In 0.4.0 only, a new check that fails on a
  Beta feature keeps that row at Beta and records the failure, without
  failing the release. A new check that finds a bug in a Ready feature still
  fails it. This makes the recommended split much safer; without it, every
  new check is a new way for 0.4.0 to miss its gate.

My recommendation is the split, with probation. It gets 31 rows in front of
the gate in 0.4.0 and leaves the riskiest additions (servers in the soak,
the operations lane, a Rust build) for 0.4.1, which runs the full gate too.

## After a passing gate

The release's features review (step 10 of `docs/releasing.md`) moves each
row whose check passed, with evidence text in this shape:

> Gate: `<check>` in the 0.4.0 jobs final (qualification/2026-12-1X-v0.4.0-jobs-final.md, Feature coverage: `<observed>` against `<required>`), and the fast tiers (…-sustained-v02-fast.md, …-jobs-fast.md).

For staged-install rows, the record is the staged install's, and the row
names the Tour step. The `restrictions` text loses "Not exercised by the
release gate" wherever it says so.

| Row | To | Evidence (the record line) | Open issue to judge first |
|---|---|---|---|
| Blue-green deploys | Ready | Feature coverage: switches with no failed request and no flip-back | none |
| Autoscaling | Ready | Feature coverage: up under a CPU fault, back to min after | none |
| Namespace quotas | Ready | Feature coverage: over-quota app blocked | none |
| Sidecars | Ready | Feature coverage: adopted, not restarted, across Bun kills | #1315's follow-ups (Later) |
| Stop signals, grace and pre-stop | Ready | Feature coverage: pre_stop, then the signal, within grace | **#1309**: Bun's own shutdown and an image's STOPSIGNAL don't use them |
| Runtime knobs | Ready | Feature coverage: knobs in every instance | none |
| Templates | Ready | Feature coverage: expanded at every apply | #1326 (no `relish template`) |
| `allow_from` | Ready | Feature coverage: unlisted caller never connects | none |
| Egress allowlists | Ready | Feature coverage: no escapes | **#1315: sidecars don't get the allowlist**, so a sidecar can reach what its app can't |
| WebSockets and streaming | Ready | Feature coverage: drains close with 1001 | none |
| Root CA backup and intermediate rotation | Ready | Feature coverage: both CAs rotated and finalised; staged `ca verify` | **#362**: no root rotation, no revocation by serial |
| Agent tokens labelled in audit | Ready | staged Tour: agent tokens | #1082 (rate limit, 0.4.2) |
| The three secrets rows | Ready | Feature coverage rows | **#1654**: the master key can't be rotated in place; #1307 (providers for jobs) |
| Pull-through cache, Events | Ready | Feature coverage rows | none |
| Alerts and webhooks | Ready | Feature coverage: signed deliveries | #1773, and the row's open question about the README's Alertmanager line |
| Disk I/O and node faults, Faults on jobs | Ready | execution inventory rows | none |
| `relish agent`, `relish mcp`, Bug reports, Wiring up, Timeline | Ready | staged Tour rows | #1084 (timeline endpoint, 0.4.2) |
| Agent gym | Ready | staged Tour: gym, baseline solver | none |
| Agent changes as proposals | Ready | staged Tour: propose, approve, undo | **#2116**: the row says Ready needs it |
| Terminal UI, Web dashboard, Manual and source | Ready | staged Tour rows | none |
| Process runtime | Ready | the process-runtime record | **#2618**: on macOS a child can inherit Bun's socket and hold its port across a restart; the CI lane runs Linux only |

The rows in bold need the maintainer's call: each is a known gap that could
count as a "known serious problem". Init containers (#2293) and host paths
(#2644) stay Beta until their fixes land, whatever the soak shows.

## What the maintainer must decide

1. **The split**: the recommended 0.4.0/0.4.1 split, everything in 0.4.0
   with a slip, or something in between.
2. **Probation** for new checks in their first gate.
3. **Serious or not** for each bold row above: #1309, #1315 (egress and
   sidecars), #362, #1654, #2116 and #2618.
4. **Do CI lanes count as the gate?** The process lane (J), the x86_64
   staged install (L) and, if you prefer it to a host S3 server, CI's
   `make test-s3` for the Parquet row, the way `relish bench --compare`
   counted on 4 December.
5. **Homebrew**: a pre-promotion local tap, or a post-promotion check like
   the Linux cold installs?
6. **Pull #2293 and #2644 into 0.4.0?** Both are small and named; with
   them, init containers and host paths join chunk A1.
7. **#361's scope**, so signed images can join the operations lane.
8. **The Studio's weekend of 12 and 13 December**: soak rehearsals, or
   0.4.0's own feature work.
9. **Real agent runs**: Agent-guided setup, Proving a fix and #2116 need a
   recorded agent session, not a gate step. Should one go into the
   benchmark week?
10. **Five rows or four**: the brief said four rows move to Beta and named
    five, and #2648 doesn't move any of them yet.

## Decided (maintainer, 5 December 2026)

1. **The split:** as recommended. 0.4.0 takes chunks 0, A to H and J, and
   0.4.1 takes the rest.
2. **Probation:** yes, in 0.4.0's gate only. A new check that fails keeps
   its row at Beta, and the release doesn't fail.
3. **Serious:** only #1315 (sidecars bypass egress allowlists) blocks
   Ready. #1309, #362, #1654, #2116 and #2618 are restrictions the rows
   state.
4. **CI lanes count as the gate** when they run against the release
   candidate and have a qualification record.
5. **Homebrew:** a local tap before promotion.
6. **#2293 and #2644** join 0.4.0, in chunk A1.
7. **#361** is deferred. Signed images stay Beta.
8. **12 and 13 December:** the Studio runs soak rehearsals, and 0.4.0's
   feature work moves to the laptop.
9. **Real agent runs** are recorded on the laptop during the benchmark
   week, so the Studio's benchmark timings stay clean.
10. **Five rows** move to Beta: agent-guided setup, bare metal, the agent
    gym, the process runtime and proving a fix.
11. **Process runtime to Ready** only once the gate runs the whole
    process-grill profile, including the 8 multi-node cases one host can't
    run ([#2646](https://github.com/reliaburger/reliaburger/issues/2646)).
    The single-host lane (#2659) merges as it is and lists those cases as
    not run on one host. A three-node lane comes next: three node processes
    on one VM, each in its own network namespace (the laptop session is
    building it). If it lands before the 0.4.0 freeze on 13 December, the
    row moves to Ready after 0.4.0's gate; if not, the lane moves to 0.4.1
    and the row stays Beta until then. A case that doesn't apply to the
    process runtime leaves the profile, with the reason in the test.
