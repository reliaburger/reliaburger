# Bun Agent & Grill Container Runtime -- Design Document

**Component:** Bun (per-node agent/daemon), Grill (container runtime interface)
**Scope:** Container lifecycle, process workload isolation, node configuration (`node.toml`), self-upgrade mechanism
**Status:** Partly shipped. The container runtime, health checks, node config and self-upgrade ship; the isolation stack for process workloads is planned.
**Reconciled against:** not reconciled (§4 and §6.1 checked against 0.3.4, #2506)
**Sketches:** §4.3, §5.2 steps 7–12, the OOM detection in §5.4, the process-workload boundary in §8.2, §8.3, §8.4
**Source:** Whitepaper sections 5 (Core Concepts), 17 (Process Workloads), 7 (Cluster Architecture), 9 (Networking), 11 (Security), 13 (Deployments), 18 (Fault Injection), 6 (Node Configuration), 20 (Self-Upgrades), 19 (Testing)

---

## 1. Overview

Bun is the per-node agent that runs on every node in a Reliaburger cluster. It is not a separate binary -- it is the single `reliaburger` binary operating in agent mode. Every node runs the same binary, and every node runs Bun. There is no distinction between control plane nodes and worker nodes at the binary level; nodes acquire additional responsibilities (leader, council member, metrics aggregator) dynamically at runtime.

Bun's responsibilities on every node:

- **Container management (Grill):** Start, stop, health-check, and monitor OCI containers via the Grill abstraction layer. Grill drives the runtimes directly (runc on Linux, Apple Container on macOS, and a `process` mode with no runtime at all); it does not shell through containerd.
- **Process workload management:** Start, stop, and health-check non-container workloads (host binaries and inline scripts), gated by a deny-by-default binary allowlist. (The namespace/cgroup isolation stack for these host processes is planned; see §5.2.)
- **Port allocation:** Allocate ephemeral host ports from a configurable range (default 10000 up to, not including, 32767: below Linux's ephemeral range) and map them to container-internal ports. Ports a host daemon already listens on are skipped.
- **eBPF service discovery (Onion):** Load and maintain the Onion eBPF programs and kernel maps for socket-level service discovery and firewall enforcement.
- **Log collection (Ketchup):** Capture stdout/stderr from all workloads and feed them into the structured log pipeline.
- **Metrics collection (Mayo):** Scrape per-workload metrics endpoints and feed them into the time-series store.
- **Image registry node (Pickle):** Participate in the distributed, content-addressed image registry.
- **Gossip participation (Mustard):** Participate in the cluster-wide gossip mesh for failure detection and metadata propagation.
- **Ingress proxy (Wrapper):** Serve external HTTP/HTTPS traffic with TLS termination, routing, and health-check-aware load balancing.
- **Web UI (Brioche):** Serve the compiled-in web dashboard.
- **Secret decryption:** Decrypt `ENC[AGE:...]` values in memory and inject them as environment variables.
- **Certificate management:** Auto-renew node certificates (1-year lifetime), issue workload identity certificates via CSR to council members (1-hour lifetime, rotated every 30 minutes).
- **Volume management:** Create, snapshot, and enforce size limits on local persistent volumes.
- **Fault injection (Smoker):** Execute fault injection commands by writing to eBPF maps and cgroup controls.
- **Self-upgrade:** Stage, verify, and apply rolling binary upgrades with automatic rollback.
- **nftables management:** Maintain perimeter firewall rules (cluster boundary, management access, egress allowlists).
- **GPU detection:** Detect NVIDIA GPUs at startup (probe `/dev/nvidia0`, parse `nvidia-smi`) and report them as schedulable resources.

Grill is Bun's container runtime interface -- the abstraction layer between Bun's workload management logic and the underlying runtime. Grill handles OCI image unpacking, container creation, network namespace setup, cgroup configuration, port mapping, and stdio stream attachment. The name follows the Reliaburger convention: Grill is where containers get cooked.

> **Decision log — Grill drives runtimes directly, not via containerd.** An earlier draft had Grill talk to `containerd` over its gRPC socket. The shipped Grill has three concrete backends and no containerd dependency: `runc` on Linux (Grill writes the OCI bundle and drives foreground `runc run` plus the state/exec commands itself), Apple Container on macOS, and a `process` backend that runs a host binary with no OCI runtime at all. We dropped containerd because it duplicated the exact state Bun already keeps (which container is where, in what state) and added a socket, a gRPC dependency, and a second thing to keep alive under memory pressure — for a single-binary orchestrator that already reconciles container state on restart, the shim earned its keep nowhere. Where the text below says "containerd," read "the Grill backend for this node's runtime." References to state surviving Bun restarts still hold: `runc`'s own `state` and the Apple VM outlive Bun, and Grill re-adopts them on startup.

**0.1.0 process-mode scope (20 September 2026):** Native process workloads must
run in the foreground and keep all children in the supervised process group.
Daemonising, detached sessions/groups and hand-off to external service managers
are unsupported. Use Linux containers for those workloads. This is a cooperative
lifecycle contract, not containment. Production process mode uses a durable
foreground owner: intent precedes execution, and startup reconciles every launch
before adopting workloads or allowing replacements. A missing owner whose
workload still runs is resolved through the workload's cgroup, only when it is
exactly the instance's own leaf: Bun sends the stop signal once the freezer
reports the cgroup frozen (grace capped at 3 s, none on a forced kill), kills what is left, waits until the process group is gone
(or its leader is a live process in another cgroup, a recycled ID), and retires
the launch with an unknown exit code, so the instance starts again (#3070,
#3086). The runtime notes each such kill or refusal, and the agent records it
as an `orphaned-workload` cluster event once a loop turn and after startup
adoption (#3102). Without a workload cgroup (macOS, rootless, cgroup v1), for runtime
commands, and for processes that left the cgroup, a missing owner still
retains uncertainty and refuses startup. Completed jobs preserve their exit code even without an
agent PID record. C34 still tracks remaining runtime/discovery recovery and qualification.
The broader process-isolation design below remains future work.

**Key design decisions:**

1. **Single binary, no sidecar model.** Bun is not a separate process from the orchestrator -- it IS the orchestrator on this node. All subsystems (Grill, Onion, Ketchup, Mayo, Pickle, Mustard, Wrapper, Brioche) run as async tasks within the same Tokio runtime. This eliminates IPC overhead and version compatibility concerns between components.

2. **Containers survive Bun restarts.** Containers run under runc (or the Apple VM), which is independent of Bun. When Bun restarts (including during self-upgrade), it reconnects to running containers by querying the container runtime. Applications are never interrupted by Bun lifecycle events.

3. **Process workloads are first-class.** Process workloads (host binaries and inline scripts) receive the same isolation primitives as containers (cgroups, PID namespace, network namespace, mount namespace) minus the filesystem image. From the cluster's perspective, they are indistinguishable from container workloads in terms of scheduling, health checking, service discovery, and metrics.

4. **Sub-millisecond per-app overhead.** At the design goal of 500 apps per node, Bun must have sub-millisecond per-app overhead. This drives the choice of Rust (no GC pauses), eBPF (kernel-space interception, not userspace proxying), and direct cgroup/namespace manipulation. There is one small process per workload, though: its *owner*, a re-run of the Bun binary that starts the workload, reaps it and outlives Bun. It sleeps until something happens (a client, a child exiting, output to drain, a cancellation) rather than polling, so an idle one costs memory but no CPU (#2447).

5. **Deny-by-default security.** Process workloads require an explicit binary allowlist in `node.toml`: an `Exec` binary runs only if its absolute path is listed, a `Script` runs only if its interpreter (`/bin/sh`) is listed, and an empty or absent allowlist refuses every host workload. This admission gate — allowlist plus honest refusal — is the enforcement that ships today. The deeper isolation stack (Linux namespaces, seccomp, capability restriction, a dedicated `burger` unprivileged user) is **planned — not yet implemented**; see the status note in §5.2. Where isolation a node cannot provide is requested (e.g. mount isolation on a non-Linux host), the deploy is refused rather than run unprotected.

### 1.1 runc rootfs ownership

One unpacked OCI image generation can back many workloads, but it is never a
shared writable root. `ImageStore` owns the content-addressed `gen-*` directory.
For a rootful workload whose OCI root is writable, Grill mounts this layout:

```text
bundles/{instance}/rootfs         OverlayFS mountpoint passed to runc
bundles/{instance}/rootfs-upper   this instance's persisted writes
bundles/{instance}/rootfs-work    OverlayFS work directory
bundles/{instance}/rootfs-lower   canonical generation marker
images/.../gen-{hash}             shared lower layer owned by ImageStore
```

Read-only OCI roots can point directly at the generation. Writable roots can't.
The private upper remains across a restart of the same instance and across Bun
replacement, so adoption sees the running workload's files. If the image
generation changes, Grill clears that instance's old upper before mounting the
new lower. It never carries modifications from one image into another.

Mount ownership follows the workload lifecycle. A guard unmounts if preparation
returns an error or unwinds before the bundle becomes live. Natural exit, stop
timeout escalation, explicit kill and rejected adoption all converge on the
same cleanup path. Cleanup deletes stale runc state and releases the overlay,
port map and network namespace, but does not delete the shared lower. It also
deletes the bundle's `config.json`, which carries decrypted secret env; Grill
writes that file 0600 inside a 0711 bundle directory (searchable, not listable: runc's init in a user namespace needs to traverse it). A real
rootful-runc suite covers two-replica isolation, restart persistence, failed
create rollback, process-death adoption and absence of leaked mountpoints.

### 1.2 Image config and the container user

Runc resolves each container's process against the image's verified config
blob, with Kubernetes rules: app `command` replaces `Entrypoint` (and drops
`Cmd`), app `args` replaces `Cmd`, image `Env` sits under the app's env (the
app wins), and image `WorkingDir` and `User` apply unless the app sets
`working_dir` or `run_as_user`/`run_as_group`. A named user or group is looked
up in the image's own `/etc/passwd` and `/etc/group`, following symlinks inside
the image only. The spec generator records the app's wishes in
`OciProcess::overrides`; runc consumes that field after the pull, so
`config.json` stays pure OCI. Process workloads and the Apple runtime ignore it
and run `command` followed by `args`.

Every rootful runc container runs in a user namespace (decision D1 of the
zero-to-cluster plan). Container ids `0..65536` map onto the node's range
`2000000000..2000065536`, so image root is an unprivileged host uid. The one
range is shared by every container on the node, like Docker's
`userns-remap`, which keeps the unpacked image cache shareable:

- `ImageStore::with_owner_shift` unpacks each layer entry with its uid and gid
  plus the base (restoring set-id bits `chown` clears), and gives directories
  the unpacker creates to container root. Shifted trees live in their own
  `gen-{hash}-owner-{base}` generation.
- The private overlay's upper directory copies the image root's owner and
  mode, since the overlay's `/` takes them from the upper.
- The container gets Docker's default capability set, which only acts on what
  the namespace owns.
- `/sys` is a read-only bind of the host's: a user namespace may not mount a
  fresh sysfs in a network namespace it doesn't own.
- The node-created network namespace sets
  `net.ipv4.ip_unprivileged_port_start=0` and an open `ping_group_range`, so
  container root can bind port 80 without `CAP_NET_BIND_SERVICE` over it.
- The workload identity directory is handed to the container user's host uid
  at create time, and Bun writes rotated identity files with the directory's
  owner.

Operators must keep `2000000000..2000065536` out of `/etc/subuid` and any
directory service. Rootless runc maps a single id, so every image user runs
as its container root there.

**Volume ownership.** A bind mount keeps host ownership, and a user-namespaced
process can only write what its mapped ids own. Before creating the container,
Bun resolves the process user (image `USER`, or `run_as_user`/`run_as_group`),
maps it into the node range and prepares every read-write volume:

- **Managed volumes** (the ones the spec builder records in
  `OciSpec::managed_volumes`, whatever the backend: plain directory,
  loop-mounted ext4 or Btrfs subvolume) are handed to that user. A file found
  beside a bind source never makes it managed. Before the hand-over, Bun walks
  the path from the volumes directory one component at a time and refuses a
  symlink, a non-directory, or a component that is itself a volume (or a
  restore copy of one); provisioning applies the same walk, so a new volume
  can't sit inside an older one or over one. The `*.volume.json` sidecar beside
  the volume is written durably (file and directory synced), and one that
  exists but can't be read stops the start rather than reading as "new
  volume". A loop image that already holds data is never formatted; a first
  provisioning that fails part-way unmounts and removes the image it made, so
  the next start can try again. The volumes directory and its ancestors are
  trusted as configured; only the path below it is checked. The sidecar
  records who the volume was last handed to, and the plan follows from it:

  | Recorded owner | Volume root owner | Action |
  |---|---|---|
  | none (first mount) | anything | `lchown` the whole tree to the user, root mode `0755` |
  | same user | inside the container range | nothing |
  | different user | inside the container range | move files owned by (or grouped to) the old user to the new one; leave the rest |
  | anything | outside the container range | whole tree again (a snapshot restored from before the first mount, a host-side `chown`) |

  The owner is recorded only after the walk finishes, so an interrupted
  hand-over repeats. "Same user, do nothing" is the important row: Redis's
  entrypoint starts as root, `chown`s `/data` to `redis` (999) and drops to
  it. Re-chowning to root on every start would fight that, and walking a
  populated volume on every restart costs time proportional to its size. An
  image `USER` change is the one case that rewrites a populated volume, and
  it moves only what the previous user owned, so files the container gave to
  other users stay theirs. Btrfs snapshots and restores carry ownership with
  the data; the sidecar sits beside the subvolume and survives a restore.
- **Host-path volumes** (`source = ...`) belong to the operator and are never
  chowned. The host directory must be owned by the container user's host id
  (container uid `u` is host uid `2000000000 + u`), group-writable by its
  host gid, or world-writable. When the mode bits say the process can't write,
  Bun logs a warning naming the directory, its owner and the host uid to
  `chown` it to, then starts the container anyway: a read-mostly mount is
  legitimate. Because every rootful container shares one id range, a host
  path is also a tenant boundary (#676). The supervisor admits a volume or
  `config_file` `source` only under a prefix in `[storage] allowed_host_paths`
  (empty by default, so every host path is refused), matched by path
  component after resolving symlinks, with `..` refused. It always refuses a
  source that is under, or contains, the node's `[storage]`, identity and
  script directories or the directories holding the master key and security
  bootstrap. At apply, any `source` counts as host access, so a token with a
  `[permission]` block needs `host-exec` as well as `deploy`. The check
  returns the resolved path as an `ApprovedHostPath`, and
  `WorkloadSupervisor::approve_host_paths` runs it again right before each
  OCI spec is built (fresh instances and rolling or blue-green
  replacements alike), so the bundle mounts the resolved path the policy
  approved, not the `source` as written (#797). runc mounts later, after
  the image pull and on every restart, so just before `runc run` rootful
  Bun opens each approved path one component at a time with `O_NOFOLLOW`
  (`grill::host_mounts`), bind-mounts `/proc/self/fd/<n>` onto
  `<bundle>/host-paths/<mount index>`, rewrites that mount's source in
  `config.json` to the staging point, and detaches it once runc reports the
  container running or gone. A directory replaced by a symlink in between
  fails the start; it is never followed (#2644). Forgetting a bundle
  detaches any staging point a crashed launch left, before removing it.
  Rootless Bun can't mount, so it only re-opens each path the same way just
  before `runc run`, and runc mounts it by name.
- **Removing a managed volume** (#2121). Stop and delete keep volumes, so
  `DELETE /v1/volumes/{namespace}/{app}?path=…&node=…` is the only way one
  goes. The receiving node forwards it, with the caller's credential, to the
  node named. That node refuses (409) while the desired state says an app
  still claims its copy (`bun::volume_retirement::volume_ownership`: placed
  there, waiting for room and returning there, or declared with no recorded
  home). A stopped app's copy (`VolumeOwnership::Stopped`, from the
  `stopped` flag in the desired-apps answer) may be removed, and the answer
  says the app starts on an empty volume next time. Its agent refuses
  while an instance of the app is on the node or another
  operation holds the app's volumes; it reserves them with a `Remove`
  `VolumeOperation`, which blocks starts like a restore. The removal itself
  (`VolumeManager::retire_managed_volume`) takes the mount path exactly as
  listed, walks to it with the provisioning walk in check mode, refuses
  anything without a record, inside another volume, behind a symlink or with
  a foreign mount inside it, sets `retiring` in the sidecar, deletes the
  storage by backend, then the record and any empty parents. A sidecar with
  `retiring` set is never provisioned over; running the removal again
  finishes it. `GET /v1/volumes` lists a node's volumes (scope-filtered);
  `relish volumes` and `relish wtf` (`volume-orphaned`) ask every node through
  the relay and classify each copy with the same function. A scale-down
  leaves the copies on the nodes it drops behind, and they're reported. A
  cold move (#657) clears its source copy through the same removal once its
  retention passes; until then, and while the target is filling, the move's
  record has to make `volume_ownership` count both copies as claimed. A
  drain (#656) changes no answer by itself: an app it waits for stays
  placed, and one a forced drain stops reads as stopped.
- **Runtime knobs** (#1122) are a second host-reaching field with the same
  double gate: `host-exec` at apply, and the node's `[runtime]` allowlist at
  admission (`WorkloadSupervisor::admit_runtime_knobs`, also run before each
  replacement). Rootful runc applies them after the user namespace: added
  capabilities join the default set, devices are bind-mounted with a cgroup
  allow rule, IPC sysctls go in `linux.sysctl`, and Bun writes the `net.*`
  ones into the instance's network namespace itself, because that namespace
  belongs to the node's user namespace. See deployments 5.10.
- **Rootless runc** skips all of this: the volume was created by the user
  whose id is the container's only mapped id (container root).

There is no `fs_group`. Kubernetes needs `fsGroup` because a pod's volume is
shared by containers running as different users; a Reliaburger app has one
process user, and images that switch users do so from root, which can
`chown` inside the namespace once the volume is its own. The Kubernetes
importer drops `securityContext.fsGroup` with a warning.

Rootless runc has no host privilege with which to mount OverlayFS, and the
project does not yet own a FUSE snapshotter. It therefore accepts a shared image
generation only when `root.readonly = true`. A writable rootless image fails
before pull. Quietly pointing it at the shared writable tree would turn a
missing capability into cross-workload filesystem access, which is worse than
an honest refusal.

Rootless networking is userspace state, not a durable nftables map. Grill
starts one `slirp4netns` process against the container init PID and owns its API
socket and optional host forward. Schema-v2 instance records persist those
recreation parameters plus a PID/start-time fingerprint. During adoption Grill
reclaims a matching live owner, or replaces a missing owner and reapplies the
forward before returning success. It never signals a PID whose start time no
longer matches. A helper that dies while supervision probes it (its owner can
still report it running until the next 10 ms reaping tick) is replaced, not
reported. Each supervision pass starts at most three helpers, with 100 ms
linear backoff; only when all of them exit before serving the API does
`state()` return "exited before readiness" with the last attempt's stderr.
Connection-level API failures (missing or refused socket, reset, EOF) are
retried within the 5 s readiness window; API refusals and conflicting
forwarding inventories fail immediately. A Bun that execs mid-replacement can
leave the new helper bound but never started; the next supervision pass
cancels it under the generation claim and starts another, and gives a helper
whose owner is starting it up to 5 s. Replacement likewise waits up to 5 s for
an earlier helper to retire, then refuses: a helper still running after that
is a live owner, never replaced alongside. Rootless cgroup limits remain an admission-time refusal: Bun
doesn't create a delegated user scope, so the OCI rewrite removes the rootful
cgroup path rather than fabricating a path runc cannot write.

### 1.3 Layer whiteouts

`unpack_layers` extracts ordinary entries with the `tar` crate's `unpack_in`,
which keeps each entry's parent inside the rootfs. Whiteouts (`.wh.<name>` and
the opaque `.wh..wh..opq`) are applied by `grill::whiteout`, under two rules:

- **No symlink is followed.** The whiteout's parent directory is opened from
  the rootfs one component at a time with `O_NOFOLLOW | O_DIRECTORY`, and
  everything below it goes through `fstatat`, `openat` and `unlinkat` relative
  to a directory descriptor. On Linux the walk uses `O_PATH`, which needs
  only search (`x`) permission on each directory, as a path lookup does; a
  directory is opened for reading only to list it. A whiteout whose parent is
  a symlink, a file or missing removes nothing. A symlink inside a removed
  tree is unlinked, never followed. A whiteout path with `..` is skipped, and
  a leading `/` is read relative to the rootfs, as `tar` reads ordinary
  entries.
- **A parent reached through an in-image symlink is a no-op.** containerd
  resolves symlinks that stay inside the root, so for an image with
  `lib -> usr/lib`, `lib/.wh.foo` removes `usr/lib/foo` there and nothing
  here. That errs on the safe side: builders write whiteouts at the real
  path (`usr/lib/.wh.foo`), because that is where the overlay snapshot saw
  the deletion.
- **Permission errors keep the entry.** Root removes anything. A rootless
  Bun unpacks as an ordinary user, and an image can make a lower directory
  read-only (`0555`) or unreadable. When removing or listing an entry fails
  with `EACCES` or `EPERM`, the entry stays in the rootfs, Bun logs a
  warning, and the pull carries on, as it did before whiteouts went through
  descriptors. The leftover is inside the rootfs, and failing would refuse an
  image other runtimes run. Any other error (a full disk, an I/O error)
  fails the unpack.
- **Only lower layers are hidden** ([OCI image spec, whiteouts](https://github.com/opencontainers/image-spec/blob/main/layer.md#whiteouts)).
  The unpacker records the paths the current layer has written, and a
  whiteout leaves those, and any directory holding one of them, in place.
  The result is the same whether the whiteout comes before or after its
  siblings in the tar.

---

## 2. Dependencies

| Component | Dependency Type | Why |
|-----------|----------------|-----|
| **runc** | Runtime (external binary, Linux) | Low-level OCI container execution (namespaces, cgroups, seccomp). Grill writes the OCI bundle and calls `runc` directly; its `state` persists container liveness across Bun restarts. No containerd. |
| **Apple Container** | Runtime (external, macOS) | OCI container lifecycle on macOS. Grill re-adopts a running workload via `container inspect` after a Bun exec. |
| **Linux kernel 5.8+** | Hard requirement | eBPF socket-level interception (`sock_ops`, `connect4`, `sk_msg`), cgroup v2, BPF CO-RE, the boot-time clock helper. Reusable job executors need `clone3(CLONE_INTO_CGROUP)` (5.7) and the cgroup v2 freezer (5.2), inside the same minimum; they use `cgroup.kill` (5.14) when present and otherwise freeze and kill each task. Bun turns the executor pools off on an older kernel, and the native host pool off without `CONFIG_PROC_CHILDREN` (`src/grill/kernel.rs`) |
| **Mustard (gossip)** | Internal subsystem | Failure detection, leader discovery, cluster membership, metadata propagation (protocol version, node labels) |
| **Meat (scheduler)** | Via leader node | Receives scheduling decisions (which workloads to run). On the leader node, Meat runs as a co-located async task. On other nodes, Bun polls the leader's `GET /v1/placements/{node}` for its assignments. |
| **Raft (council)** | Via council members | Committed state (app specs, secrets, config). Nodes outside the council read it from the leader over the HTTP API, not directly from Raft. |
| **Onion (eBPF)** | Internal subsystem | Bun loads and manages the Onion eBPF programs and kernel maps. Onion depends on Bun for map updates when workloads start/stop or health checks change state. |
| **Pickle (image registry)** | Internal subsystem | Image pull/push, binary distribution during self-upgrade. Bun participates as a Pickle storage node. |
| **Sesame (PKI)** | Via council members | Node certificate issuance (at join), workload certificate issuance (CSR model), CA trust chain distribution. |
| **`nvidia-smi`** | Optional runtime tool | GPU detection and enumeration. Bun probes `/dev/nvidia0` and shells out to `nvidia-smi` at startup (Linux only); no vendor library is linked into the binary. If either is absent, the node reports zero GPUs and GPU workloads are refused there. |
| **nftables** | Runtime (kernel + userspace) | Perimeter firewall rules. Bun manages a dedicated nftables table. |
| **Btrfs / ext4 / xfs** | Filesystem | Volume management. Btrfs preferred (subvolume quotas, instant CoW snapshots). ext4/xfs supported with loop-mount fallback. |

---

## 3. Architecture

### 3.1 Internal Structure

Bun runs as a single Tokio async runtime with multiple subsystem tasks. Each subsystem is a long-lived `tokio::task` that communicates with others via channels and shared state.

```
┌─────────────────────────────────────────────────────────────────┐
│  Bun Process (single reliaburger binary)                        │
│                                                                  │
│  ┌──────────────────┐  ┌──────────────────┐                    │
│  │  Grill           │  │  ProcessManager   │                    │
│  │  (container CRI) │  │  (process wklds)  │                    │
│  └────────┬─────────┘  └────────┬──────────┘                    │
│           │                     │                                │
│  ┌────────▼─────────────────────▼──────────┐                    │
│  │           WorkloadSupervisor            │                    │
│  │  (unified lifecycle, health, events)     │                    │
│  └────────┬───────────┬───────────┬────────┘                    │
│           │           │           │                              │
│  ┌────────▼───┐ ┌─────▼─────┐ ┌──▼────────┐                    │
│  │HealthChecker│ │PortAllocator│ │CgroupMgr │                    │
│  └────────────┘ └───────────┘ └───────────┘                    │
│                                                                  │
│  ┌────────────┐ ┌────────────┐ ┌────────────┐ ┌────────────┐  │
│  │   Onion    │ │  Ketchup   │ │    Mayo    │ │   Pickle   │  │
│  │  (eBPF)   │ │  (logs)    │ │ (metrics)  │ │  (images)  │  │
│  └────────────┘ └────────────┘ └────────────┘ └────────────┘  │
│                                                                  │
│  ┌────────────┐ ┌────────────┐ ┌────────────┐ ┌────────────┐  │
│  │  Mustard   │ │  Wrapper   │ │  Brioche   │ │  Smoker    │  │
│  │ (gossip)   │ │ (ingress)  │ │   (UI)     │ │ (faults)   │  │
│  └────────────┘ └────────────┘ └────────────┘ └────────────┘  │
│                                                                  │
│  ┌─────────────────────────────────────────────────────────┐    │
│  │  NodeConfig (parsed from /etc/reliaburger/node.toml)    │    │
│  └─────────────────────────────────────────────────────────┘    │
│                                                                  │
│  ┌─────────────────────────────────────────────────────────┐    │
│  │  UpgradeManager (staging, verification, exec, rollback) │    │
│  └─────────────────────────────────────────────────────────┘    │
└─────────────────────────────────────────────────────────────────┘
```

### 3.2 Data Flow

**Inbound (workload scheduling):**

```
Leader (Meat)
  → GET /v1/placements/{node} (this node polls the leader)
    → Bun on this node
      → WorkloadSupervisor
        → Grill (container) or ProcessManager (process workload)
          → runc / Apple `container` CLI, or clone()/exec() with namespaces
```

**Outbound (state reporting):**

```
Workload event (start, stop, health change, OOM, restart)
  → WorkloadSupervisor
    → Local event log
    → Report to the leader (every node reports straight to it)
      → Leader's aggregated view (for scheduling and cluster-wide queries)
    → Onion service map update (eBPF kernel map)
    → Ketchup log entry
    → Mayo metric update
```

**Health check loop:**

```
HealthChecker (periodic per workload)
  → spawned probe: HTTP GET / TCP connect (container's IP), or exec via Grill (≤ 4 per node)
  → DeployOp::HealthProbeResult → WorkloadSupervisor
    → If state changed: update Onion service map, emit event, include it in the next report to the leader
    → If not ready for restart_after: restart via Grill/ProcessManager
```

### 3.3 Key Abstractions

**Grill** abstracts the container runtime. It drives the runtime backend directly through its command-line interface — `runc run`/`runc state`/`runc exec` on Linux, the `container` CLI on macOS, and a `process` backend that spawns a host binary with no OCI runtime at all. There is no containerd daemon and no gRPC socket. Grill is responsible for:

- Translating `AppSpec` into OCI container configurations
- Creating and configuring network namespaces with port mappings
- Setting up cgroups (CPU, memory, GPU via device allow-listing)
- Mounting volumes, config files, workload identity certs, and secrets
- Attaching to container stdio streams for log capture
- Reconnecting to running containers after Bun restart

**ProcessManager** handles non-container workloads. Today (the `process` Grill backend, `src/grill/process.rs`) it validates the binary against the allowlist and then starts the host process through a durable owner and activation gate, in its own process group, with the spec's environment and stdout/stderr captured for Ketchup. Auxiliary exec commands have child owners, and application retirement waits for their confirmed cleanup too. A streaming exec (#710) uses the same child owner with the caller's stdio instead of captured files: Bun makes a pseudo-terminal (or three pipes), sends `{"nonce", "action": "attach", "command", "tty"}` on the workload owner's socket with the command's three descriptors as SCM_RIGHTS beside it, and keeps its own ends. The owner answers `{"started": true}` once the child owner is launched, and `{"exit_code": N}` (`null` for a signal) once the command has gone; the helper's record says `stdio: {terminal}`, it inherits the descriptors as 3, 4 and 5, and its gate hands them to the command as 0, 1 and 2, taking a terminal as its controlling terminal in a session of its own. There's no five-minute deadline: closing the socket (the session ending, or Bun dying) cancels the helper, which kills the command's group and, for `runc exec`, the command runc started in a session of its own inside the container. An inline script runs as `/bin/sh -c <script>`; no file is written. The namespace/seccomp/user-drop machinery below is the **planned** design, not current behaviour:

- Validating binaries against the allowlist in `node.toml` *(shipped)*
- Writing inline scripts to temporary files and marking them executable *(shipped)*
- Creating restricted mount namespaces (allow-listed paths only) *(planned)*
- Spawning processes with PID, network, UTS, and mount namespace isolation *(planned)*
- Applying the same cgroup limits and seccomp profiles as containers *(planned)*
- Running processes as the `burger` unprivileged user *(planned)*

**WorkloadSupervisor** is the unified control plane for both container and process workloads. It does not care whether a workload is a container or a process -- it manages the lifecycle state machine, health checking, restart policies, event emission, and service map updates identically for both types.

---

## 4. Data Structures

### 4.1 Core Types

A simplified listing, trimmed to fields that exist. The real types carry more
fields and serde attributes: `AppSpec` and its helpers are in
`src/config/app.rs` and `src/config/types.rs`, and `DeployStrategy` is in
`src/meat/deploy_types.rs`.

```rust
use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

/// Unique identifier for an app instance on this node.
/// Format: "{app_name}-{replica_index}" e.g. "web-3"
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct InstanceId(pub String);

/// Unique identifier for a workload across the cluster.
/// Combines namespace + app name + instance index.
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub struct WorkloadId {
    pub namespace: String,
    pub app_name: String,
    pub instance: u32,
}

/// The specification for an application, as received from the scheduler.
/// This is the deserialised form of the TOML app declaration after
/// scheduling decisions have been applied.
#[derive(Debug, Clone)]
pub struct AppSpec {
    pub name: String,
    pub namespace: String,
    pub image: Option<String>,               // a container workload
    pub exec: Option<PathBuf>,                // or a host binary
    pub script: Option<String>,               // or an inline script
    pub command: Vec<String>,
    pub port: Option<u16>,
    pub health: Option<HealthSpec>,
    pub cpu: Option<ResourceRange>,
    pub memory: Option<ResourceRange>,
    pub gpu: Option<u32>,
    pub env: BTreeMap<String, EnvValue>,
    pub config_file: Vec<ConfigFileSpec>,
    pub volumes: Vec<VolumeSpec>,
    pub init: Vec<InitContainerSpec>,
    pub sidecar: Vec<SidecarSpec>,           // #1120
    pub deploy: Option<DeploySpec>,
    pub firewall: Option<FirewallSpec>,
    pub egress: Option<EgressSpec>,
    pub autoscale: Option<AutoscaleSpec>,
    pub placement: Option<PlacementSpec>,
}

/// A resource range like "100m-500m" for CPU or "128Mi-512Mi" for memory.
/// `request` is the guaranteed minimum. `limit` is the hard ceiling.
#[derive(Debug, Clone, Copy)]
pub struct ResourceRange {
    pub request: u64, // millicores for CPU, bytes for memory
    pub limit: u64,
}

/// Health check specification.
#[derive(Debug, Clone)]
pub struct HealthSpec {
    pub path: String,                         // HTTP path, e.g. "/healthz"
    pub port: Option<u16>,                    // default: app's declared port
    pub protocol: HealthProtocol,             // default: Http
    pub interval: Duration,                   // default: 10s
    pub timeout: Duration,                    // default: 5s
    pub threshold_unhealthy: u32,             // default: 3
    pub threshold_healthy: u32,               // default: 1
    pub initial_delay: Duration,              // default: 0s
}

/// Protocol for health check probes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthProtocol {
    Http,
    Https,
}

/// Result of a single health check probe.
#[derive(Debug, Clone)]
pub struct HealthCheckResult {
    pub instance_id: InstanceId,
    pub timestamp: u64,                       // unix timestamp nanos
    pub status: HealthStatus,
    pub http_status: Option<u16>,
    pub latency: Duration,
    pub body_snippet: Option<String>,         // first 256 bytes on failure
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthStatus {
    Healthy,
    Unhealthy,
    Timeout,
    ConnectionRefused,
    Unknown,
}

/// An environment variable value, which may be encrypted.
#[derive(Debug, Clone)]
pub enum EnvValue {
    Plain(String),
    Encrypted(String), // ENC[AGE:...] -- decrypted at injection time
    Provider(SecretReference), // PROVIDER[name:path] -- resolved on the node
}

/// A config file to mount into the workload's filesystem.
#[derive(Debug, Clone)]
pub struct ConfigFileSpec {
    pub path: PathBuf,           // mount path inside the container
    pub content: Option<String>, // inline content
    pub source: Option<String>,  // or a source path
}

/// A local persistent volume, or a host path mounted into the workload.
#[derive(Debug, Clone)]
pub struct VolumeSpec {
    pub path: PathBuf,           // mount path inside the container
    pub source: Option<PathBuf>, // a host path; unset means a managed volume
    pub size: Option<String>,    // e.g. "10Gi"
}

/// Init container specification.
#[derive(Debug, Clone)]
pub struct InitContainerSpec {
    pub image: Option<String>,   // inherits parent app image if None
    pub command: Vec<String>,
    pub env: BTreeMap<String, EnvValue>,  // on top of the app's; no encrypted values
}

/// Deployment strategy.
#[derive(Debug, Clone)]
pub struct DeploySpec {
    pub strategy: DeployStrategy,
    pub max_surge: u32,
    pub drain_timeout: Duration,
    pub health_timeout: Duration,
    pub auto_rollback: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum DeployStrategy {
    Rolling,
    BlueGreen,
}

/// Firewall rules for this app.
#[derive(Debug, Clone)]
pub struct FirewallSpec {
    pub allow_from: Vec<String>,  // app names that may connect
}

/// Egress allowlist.
#[derive(Debug, Clone)]
pub struct EgressSpec {
    pub allow: Vec<String>,       // "host:port" entries
}

/// Autoscale configuration.
#[derive(Debug, Clone)]
pub struct AutoscaleSpec {
    pub metric: String,
    pub target: String,       // e.g. "70%"
    pub min: u32,
    pub max: u32,
    pub evaluation_window: Option<String>,
    pub cooldown: Option<String>,
    pub scale_down_threshold: Option<f64>,
}

/// Placement constraints.
#[derive(Debug, Clone)]
pub struct PlacementSpec {
    pub required: Vec<String>,  // "key=value" node labels
    pub preferred: Vec<String>,
}
```

### 4.2 Container State Machine

```rust
/// The lifecycle state of a workload instance (container or process).
/// This state machine is identical for both workload types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerState {
    /// Spec received from scheduler. Image pull or binary validation
    /// has not yet started.
    Pending,

    /// Image is being pulled (container) or binary is being validated
    /// against the allowlist (process workload).
    Preparing,

    /// Init containers are running sequentially. If any fails, the
    /// workload transitions to Failed.
    Initialising,

    /// The main process is starting. For containers: runc has
    /// created the container and is executing the entrypoint. For
    /// process workloads: clone() has been called and the process
    /// is executing.
    Starting,

    /// The main process is running but the initial health check
    /// has not yet passed. The workload is not added to the service
    /// map and does not receive traffic.
    HealthWait,

    /// The workload is running and healthy. It is registered in the
    /// Onion service map and receives traffic.
    Running,

    /// The health check has failed `threshold_unhealthy` consecutive
    /// times. The workload is removed from the Onion service map
    /// (no new traffic). Existing connections drain.
    Unhealthy,

    /// The workload is being stopped. For rolling deploys: the old
    /// instance is draining connections before termination. For
    /// scale-down: a graceful SIGTERM has been sent.
    Stopping,

    /// The workload has exited (process exit, container stop, or
    /// SIGKILL after drain timeout). Resources are being cleaned up
    /// (cgroup removal, port release, temp file deletion).
    Stopped,

    /// The workload failed to start, failed init containers, or
    /// crashed and exceeded the restart backoff limit.
    Failed,
}
```

**State machine diagram:**

```
                          ┌──────────────────────────────────────┐
                          │           Pending                     │
                          └──────────────┬───────────────────────┘
                                         │
                                         ▼
                          ┌──────────────────────────────────────┐
                          │          Preparing                    │
                          │  (image pull / binary validation)     │
                          └──────────┬───────────┬───────────────┘
                                     │           │
                              success│           │failure
                                     ▼           ▼
                          ┌─────────────────┐  ┌──────┐
                          │  Initialising    │  │Failed│
                          │ (init containers)│  └──────┘
                          └────┬────────┬───┘
                               │        │
                        success│        │failure
                               ▼        ▼
                          ┌──────────┐ ┌──────┐
                          │ Starting │ │Failed│
                          └────┬─────┘ └──────┘
                               │
                               ▼
                          ┌──────────────────────────────────────┐
                          │          HealthWait                   │
                          │  (initial delay + first health pass)  │
                          └──────────┬──────────┬────────────────┘
                                     │          │
                          health pass│          │timeout / crash
                                     ▼          ▼
                          ┌──────────┐    ┌──────────┐
                     ┌───▶│ Running  │    │  Failed  │
                     │    └────┬─────┘    └──────────┘
                     │         │
                     │         │ health fails N times
                     │         ▼
                     │    ┌──────────┐
                     │    │Unhealthy │
                     │    └────┬─────┘
                     │         │
                     │         ├── restart? ──▶ Stopping ──▶ Stopped ──▶ Pending
                     │         │                                         (restart)
                     │         │ health recovers
                     │         │
                     └─────────┘
                          │
               stop/scale-down/deploy
                          │
                          ▼
                    ┌──────────┐
                    │ Stopping │
                    │ (drain)  │
                    └────┬─────┘
                         │
                         ▼
                    ┌──────────┐
                    │ Stopped  │
                    └──────────┘
```

### 4.3 Process Workload Types

> **Status: planned, not implemented.** None of these types is in the tree:
> the namespace, seccomp and capability stack for host processes is the
> planned isolation work in §5.2 and §8.3. Today `ProcessGrill`
> (`src/grill/process.rs`) runs an allowlisted binary or script directly on
> the host, in its own process group. `[process_workloads] mount_isolation`
> isn't built yet (#360): a node that sets it refuses host workloads rather
> than run them without it.

```rust
/// A process workload -- either a long-running app or a job.
#[derive(Debug, Clone)]
pub struct ProcessWorkload {
    pub id: WorkloadId,
    pub source: ProcessSource,
    pub isolation: IsolationConfig,
    pub state: ContainerState,  // same state machine as containers
    pub pid: Option<u32>,       // host PID of the spawned process
    pub cgroup_path: Option<PathBuf>,
    pub network_namespace: Option<PathBuf>,
    pub host_port: Option<u16>,
    pub started_at: Option<u64>,
    pub restart_count: u32,
}

#[derive(Debug, Clone)]
pub enum ProcessSource {
    Binary {
        path: PathBuf,
        args: Vec<String>,
    },
    Script {
        temp_path: PathBuf,  // where Bun wrote the script
        content_hash: [u8; 32], // SHA-256 of the script content
    },
}

/// Isolation primitives applied to a process workload.
#[derive(Debug, Clone)]
pub struct IsolationConfig {
    pub cpu: ResourceRange,
    pub memory: ResourceRange,
    pub gpu_devices: Vec<GpuDevice>,
    pub pid_namespace: bool,
    pub network_namespace: bool,
    pub mount_namespace: bool,
    pub uts_namespace: bool,
    pub user_namespace: bool,
    pub seccomp_profile: SeccompProfile,
    pub capabilities: Vec<LinuxCapability>,
    pub run_as_user: String,       // "burger" (never root)

    /// Paths visible to the workload. Combines the default set
    /// with any `allow_paths` from the app spec.
    pub visible_mounts: Vec<MountEntry>,
}

/// A single mount in the process workload's mount namespace.
#[derive(Debug, Clone)]
pub struct MountEntry {
    pub source: PathBuf,
    pub target: PathBuf,
    pub read_only: bool,
    pub mount_type: MountType,
}

#[derive(Debug, Clone, Copy)]
pub enum MountType {
    Bind,   // bind mount from host
    Tmpfs,  // per-workload /tmp
    Device, // GPU device passthrough
}

#[derive(Debug, Clone)]
pub struct GpuDevice {
    pub index: u32,
    pub model: String,
    pub vram_bytes: u64,
    pub device_path: PathBuf,    // e.g. /dev/nvidia0
}

#[derive(Debug, Clone)]
pub enum SeccompProfile {
    Default, // blocks mount, reboot, kexec_load, init_module, etc.
    Custom(PathBuf),
}

#[derive(Debug, Clone, Copy)]
pub enum LinuxCapability {
    SysPtrace,
    DacOverride,
    Chown,
    SetUid,
    SetGid,
    // NET_ADMIN and NET_RAW are explicitly NOT available
}
```

### 4.4 Node Configuration

`NodeConfig` (`src/config/node.rs`) is the parsed `node.toml`: one
`*Section` struct per table, each with `deny_unknown_fields`, so a key Bun
doesn't know stops it at startup. §6.1 lists every key with its default, and
the manual's "Node config sections" reference is the operator's copy. We
don't keep a third listing here, because the first one drifted.

### 4.5 On-Disk Formats

**Binary versioning layout** (`src/upgrade/store.rs`), in `[upgrades]
binary_dir`, which defaults to the directory of the running binary:

```
{binary_dir}/
  bun                          -> bun-v0.4.0  (symlink)
  bun-v0.3.4                   (previous version, kept for rollback)
  bun-v0.4.0                   (current version)
  bun-v0.4.0.sig               (signature envelope)
```

**Volume snapshots (Btrfs only)** (`src/grill/snapshot.rs`), next to the
volumes they capture:

```
{volumes_dir}/.snapshots/{namespace}/{app}/{volume-slug}/
  {name}                       (read-only Btrfs subvolume)
  {name}.meta.json             (metadata)
  {name}.pending               (intent file, only while a snapshot is made)
```

On any other filesystem the snapshot commands fail with an error: there's
no directory-copy fallback, because a slow copy pretending to be a snapshot
would be worse than an honest refusal.

**Workload identity mount** (per instance, read-only bind mount):

```
/run/reliaburger/identity/
  cert.pem                      (X.509 certificate, SPIFFE SAN)
  key.pem                       (private key)
  ca.pem                        (CA trust chain)
  bundle.pem                    (certificate and CA chain together)
  token                         (JWT with workload claims)
```

### 4.6 Wire Protocols

**Bun <-> container runtime:** no daemon and no gRPC. Grill spawns the runtime CLI directly — `runc run`/`runc state`/`runc kill`/`runc delete` against an OCI bundle on Linux, and the Apple `container` CLI on macOS. The `process` backend spawns the host binary itself. State survives Bun restarts because runc's own on-disk state and the Apple VM outlive the agent; Grill re-adopts them on startup.

**Bun -> leader (reporting):** framed messages over an mTLS TCP connection to the leader's reporting port. Every node reports straight to the leader; a hierarchical tree with council members aggregating is planned (#364). The connection is upstream-only (`ReportingMessage` in `src/reporting/types.rs`):

- `Report` -- periodic state report (workload states, health, resource usage, events)
- `MetricsRollup` -- the node's pre-aggregated metrics
- `CapabilityReport` -- live scheduling capabilities and per-workload security evidence
- `NodeReadinessReport` -- an independently expiring lease carrying
  the live `Starting`, `Ready`, `Degraded` or `Stopped` state of every critical
  long-lived subsystem, with transition and last-error times

The leader acknowledges with `Ack`. Nothing travels down this connection: placements come from `GET /v1/placements/{node}`, and a node reports a failed rollout step with `POST /v1/rollouts/failed`, both on the HTTP API.

**Bun <-> eBPF kernel maps:** the `aya` crate loads the programs and holds the map file descriptors. Map updates are atomic `bpf_map_update_elem()` calls. No serialisation protocol -- the map keys and values are C-compatible structs (`#[repr(C)]`).

**Bun <-> nftables:** Bun runs the `nft` command, one `nft -f` transaction per change, so each rule set is committed atomically.

### 4.7 Liveness, Readiness and Task Ownership

`GET /v1/health` answers one narrow question: is the HTTP process alive? It is
public because upgrade supervisors and local process managers need a cheap
liveness probe. It does not claim that Bun can schedule safely.

`GET /v1/readiness`, `GET /v1/capabilities` and
`GET /v1/capabilities/cluster` require an authenticated caller. The first
returns 200 only when every registered critical owner is `Ready`; it returns
503 with the complete state evidence otherwise. The local capability endpoint
combines that decision with live DNS, egress and registry state, build/runtime
fingerprints, topology and server-owned test policy. Every capability is
`available`, `unavailable` or `unknown`, and the snapshot expires after 15
seconds. Merely wiring a metrics, logs or events store produces `unknown`
freshness, not a green claim.

The cluster endpoint calls the local endpoint concurrently on every current
member with one five-second deadline. Peer calls use the cluster HTTP client
(mTLS when configured) and internal service token. A missing token refuses the
call rather than retrying anonymously. The collector checks the schema,
expected node identity, expiry and a 1 MiB response bound, then retains failed
or timed-out peers as explicit `unknown` results.

Readiness and local capability inputs are direct reads from a process-wide
evidence tracker, so a dead agent command loop cannot make the endpoint hang or
fabricate a healthy answer.

The reporting worker sends readiness in its own frame. The leader
leases it by aggregator receive time and leadership epoch, independently of
ordinary state and capability frames. A missing or stale readiness lease makes
the scheduler mark the node unready. One healthy heartbeat cannot keep another
dead subsystem looking alive.

Task ownership decides restart policy. Unique socket listeners and one-consumer
channels are non-reconstructible owners: Bun records an unexpected exit as
`Degraded` and never starts a second claimant. A task may restart only when a
factory can recreate everything it owns. That path has an explicit retry count,
recovery deadline, delay and shutdown deadline. The security-state/CRL refresh
loop uses it; the agent, API, registry, DNS, ingress, gossip, Raft and reporting
owners do not.

### 4.8 Phase 15 resource leases

Phase 15-created apps live under a server-owned lease, not the lifetime of a
Relish process. `POST /v1/test/leases` creates a random 128-bit lease id and a
dedicated `rbtest-*` namespace. `POST /v1/test/leases/{id}/renew` extends an
active lease and `DELETE /v1/test/leases/{id}` starts cleanup. The owner may
read, renew and release it; an Admin may inspect or release it. Creation and
renewal also require the server's `provision_isolated_workloads` permission.
The cluster safety class and protected-cluster gate still apply.

The server accepts at most 64 live lease records, at most 128 resources per
lease, and a lifetime from one second up to the configured maximum (which has
an absolute 86,400-second ceiling). An ordinary apply may never use an
`rbtest-*` namespace. A leased apply carries
`X-Reliaburger-Test-Lease: <id>` and may contain apps plus the lease's matching
namespace quota declaration. Bun fills an omitted app namespace with the
lease's namespace and rejects a different one.

Standalone Bun writes `test-leases.json` under `[storage].data`, flushes it
before asking the agent to deploy, and retains a `cleaning` record until the
agent confirms every app stopped. A per-lease operation guard also prevents
expiry cleanup overtaking a deploy which the agent accepted but hasn't
finished; unrelated leases still proceed concurrently. Cluster Bun stores
leases in `DesiredState`; one Raft entry adds both the app spec and its
ownership, so a client cannot die between those actions. Lease mutations sent
to a follower reach the leader with the original user's bearer/cookie
credentials. The leader repeats normal authentication and policy checks. It
never substitutes the internal service principal.

A one-second reaper resumes expired or interrupted cleanup. Every agent or
consensus step has a ten-second bound. Failure leaves the record in `cleaning`
with its resource list and bounded last error intact; restart and leadership
transfer therefore retry instead of forgetting ownership. Standalone release confirms the runtime stop.
Cluster release removes apps and their owned namespace declaration from
replicated desired state, after which ordinary reconciliation removes any
remaining runtime instance. The runner separately polls every node for runtime
absence before it calls cleanup confirmed.

Version one owns apps and their namespace quota declaration. Jobs, faults,
credentials, images, mounts and node state need their own resource variants
before their Phase 15 cases can use this contract.

---

## 5. Operations

### 5.1 Container Lifecycle

**Start a container workload (full sequence):**

1. Receive `AppSpec` from WorkloadSupervisor (originally from the scheduler, through the node's placements poll of the leader).
2. Transition state to `Pending`.
3. **Prepare image:** A digest-pinned image this node has already verified and unpacked resolves locally, with no registry or peer request (see §7.11). Otherwise, check Pickle local cache. If missing, fetch from Pickle peers (content-addressed, mTLS). If not in any Pickle node, pull from the external registry configured in `node.toml`. Transition to `Preparing`.
4. **Allocate port:** Request a host port from PortAllocator. The allocator picks a random available port from the configured range (default 10000..32767), skips any port a TCP bind on the host shows is already taken, and marks it as in-use.
5. **Create cgroup:** CgroupMgr creates a cgroup v2 hierarchy: `/sys/fs/cgroup/reliaburger/{namespace}/{app_name}/{instance}/`. The OCI spec carries the hard limits — `cpu.max` (from `cpu.limit`) and `memory.max` (from `memory.limit`) — and, when a workload declares a CPU request, the request-derived `cpu.weight` in the `linux.resources.unified` map (see §5.4). A memory request sets no cgroup file (#1955). GPU device allow-listing via the cgroup `devices` controller is a follow-up (see §5.4 GPU note).
6. **Prepare network namespace:** Create a new network namespace. Configure the veth pair and port mapping (host port -> container internal port). Attach Onion eBPF programs to the namespace's sockets.
7. **Decrypt secrets:** For any `EnvValue::Encrypted` in the env map, decrypt using the cluster's age private key in memory. Plaintext is never written to disk.
8. **Prepare workload identity:** Generate a keypair, send CSR to the nearest council member, receive the signed X.509 certificate. Write cert, key, CA chain, and JWT to a tmpfs mount.
9. **Mount volumes and config files:** Bind-mount declared volumes from the host filesystem (a host-path `source` was checked against `[storage] allowed_host_paths` at admission and again when the OCI spec was built, which mounts the resolved path that check approved). Write `ConfigFileSpec` contents to temp files and bind-mount them read-only at the declared paths.
10. **Run init containers (Initialising):** For each init container in declaration order, create a container from its own image (the app's when it names none, trust-checked and digest-pinned like the app's) with the app's environment, decrypted secrets, cgroup and volume and config-file mounts, built from the app's finished OCI spec (`generate_init_oci_spec`, #701). It gets its own network namespace and leaves the volumes owned by the app's user. An `exec` or `script` app's init that names no image runs its command on the host instead: its spec carries `host_process` like the app's, so the mixed runtime routes it to the host backend and a switch from `--runtime process` to `mixed` mid-run adopts it there, and admission refuses it unless `[process_workloads] allowed_binaries` names the first word of its command (#935). Wait for exit code 0. If any fails, or none finishes within 300 s, transition to `Failed` and emit event.
10a. **Start sidecars (#1120):** Register the instance's sidecar identities (`<id>__sidecar-<name>`) with the loop, then create and start each in declaration order from `generate_sidecar_oci_spec`: its own image or the app's, the app's env with its own on top (secret references resolved by `create_with_secrets` like any launch), the app's mounts, its own cgroup beside the app's (`<cgroup>-sidecar-<name>`, with its own limits, since two runc containers can't share one), and the instance's network namespace by path (`/var/run/netns/rb-<id>`) instead of one of its own. Rootful runc sees that path (`OciSpec::joined_network`), reserves no address and sets up no network for it. Apple Container, rootless runc and the process runtime can't share a namespace (`Grill::shares_network_namespaces` is false), so admission refuses an app with sidecars there and the node reports `shared_network: false`, which keeps the scheduler away. A sidecar that fails to start fails the instance, and any already started are killed.
11. **Create and start the main container (Starting):** Write the OCI bundle (rootfs, namespaces, cgroups, mounts, env, and on rootful runc the confinement in §8.4: seccomp filter, `noNewPrivileges`, masked and read-only paths, cgroup namespace) and start it with the runtime's own CLI: `runc run` on Linux, the `container` CLI on macOS. There's no daemon in between. Capture stdout/stderr and pipe them to Ketchup.
12. **Health wait (HealthWait): starting.** After `initial_delay`, begin probing the instance the way its `health.protocol` says: an HTTP or HTTPS `GET` of `path` or a TCP connect, at the container's network namespace IP and declared port, or an exec of `command` inside the instance through `Grill::exec`, with the workload's environment, passing on exit 0 (#634). Exec probes are spawned off the loop like the others, run at most four at once per node (`exec_probe_slots`, a `tokio::sync::Semaphore`; the wait for a slot isn't counted), at an interval of at least 5 s, and a timeout drops the `exec` future, which closes the owner socket so the exec helper kills the command and, for `runc exec`, the process it left in the container. A command that couldn't start fails the probe; a runtime that couldn't run it is a local `ProbeError::Exec`, never counted. The first 4 KiB of the command's output go into the decisions as `probe_output`, which `relish` shows as untrusted text. On a process workload the probe's program must pass `allowed_binaries` (`host_health_binary`, checked by placement and by `admit_host_inits`). Continue at `interval` until `threshold_healthy` consecutive successes make it ready (`Running`). Failures meanwhile change nothing: the instance gets no traffic and isn't restarted. The startup clock (`HealthCounters::starting_since`) starts when the instance enters `HealthWait`. The state sweep reads a `HealthWait` instance's runtime state as it does a `Running` one's, so a process that exits before its first passing probe is restarted with backoff and records a `restart` event. When `startup_timeout` (default 300 s) has run out at a probe that doesn't make it ready, the instance goes to `Stopping` with cleanup owed; once the kill is confirmed it is marked `Failed`, not restarted, and a `restart.never_healthy` decision records why (#1999). The window is a time, not a probe count, so it doesn't depend on the interval or on how long each probe takes. The exception is an instance that still has no workload identity on a cluster that issues them: the app may be waiting for its certificate, so it is restarted under its restart policy with cause `IdentityMissing` and a `restart.identity_missing` decision, while the rotation tick keeps retrying the CSR (#2756). The first identity to land on an instance still in `HealthWait` starts its startup window again, so it gets a fresh window to open its port. When the cluster can never sign, the loop is paced by the window, one restart per `startup_timeout`, not by the back-off. A long-running app keeps going (its budget is unlimited); a job stops at its `max_restarts` and is marked `Failed` with `restart.budget_exhausted`.
13. **Running:** Register the instance in the Onion service map (eBPF kernel map). The workload now receives traffic via DNS resolution and connect() rewriting. Emit a `WorkloadRunning` event, which goes to the leader in the node's next report.
14. **Ongoing health checking: ready and not ready.** HealthChecker continues probing at `interval`. If `threshold_unhealthy` consecutive failures: transition to `Unhealthy` (not ready), withdraw it from the Onion service map (so the catalogue and Wrapper drop it too), record a `health.not_ready` decision. Its process keeps running. If the workload recovers (`threshold_healthy` consecutive passes), transition back to `Running` and re-add to service map, with no restart, recording `health.ready`. `HealthCounters::withdrawals` keeps the last hour's withdrawals: the first three of an hour and their returns are recorded, the fourth records `health.flapping`, the rest nothing (#634). Each instance's status carries `health` (`InstanceHealth`: `phase` `starting`/`ready`/`not-ready`, `for_seconds` against `limit_seconds`, `probe`, `last_failure` in the node's words, `withdrawals_last_hour`), which `relish apps`, `apply --wait`, the dashboard and `wtf` (`never-ready`, `health-flapping`) read.
15. **Restart late (#634):** The not-ready clock (`HealthCounters::not_ready_since`) starts when the instance is withdrawn (`Unhealthy`), and only a return to ready (`threshold_healthy` passes in a row) clears it; a single pass short of that doesn't (maintainer, 13 Dec 2026), so a hung app that answers now and then is still restarted. Once the withdrawal is published and the clock has run for `restart_after` (default 60 s, or one interval if longer), `restart_published_unhealthy` restarts the instance through `maybe_restart` (backoff, `max_restarts`) and records `restart.health_failed` with the probe, `not_ready_seconds` and `restart_after_seconds`. `restart = false` never restarts on health. The state sweep watches `Unhealthy` instances for an exit too, since they can stay up for a while.

**Stop a container workload:**

1. Transition to `Stopping`. Remove from Onion service map.
2. Wrapper stops routing new connections. Existing connections drain for `drain_timeout`.
3. Run the app's `pre_stop` command inside it, if it has one, within `pre_stop_timeout`. Its failure is logged and ignored (#1121).
4. Send the app's `stop_signal` to the container's PID 1. Without one, runc sends the image's `STOPSIGNAL`, recorded in the runtime intent when the image was pulled, then SIGTERM (#1309).
5. Wait up to `stop_grace` for the container to exit (`drain_timeout` in a deploy without one, 10 s for any other stop).
6. If still running, send SIGKILL.
6a. Once its exit is confirmed, stop each sidecar the same way: SIGTERM, the same grace, SIGKILL (#1120). This is best effort; retirement kills every registered sidecar and confirms its exit before it forgets the instance, so none outlives it.
7. Transition to `Stopped`. Release the host port back to PortAllocator. Remove the cgroup. Clean up the network namespace. Emit event.

**Sidecar crashes (#1120):** The health tick's state sweep reads each sidecar of a started instance under the instance's incarnation. One that has exited restarts alone from a follow-up task (kill what's left, create, start), immediately the first time and then after 1 s, 2 s, 4 s and so on up to a minute; the app is not touched. A sidecar that has run for ten minutes since its last restart starts its count again, so its next crash restarts it at once (#1442). Every restart, alone or with the instance, builds the sidecar from the `SidecarSpec` the instance registered it with, never from the app's current spec, which a rollout replaces while old instances still run (#1434). When the app itself exits, its sidecars restart with it: the restart's Clear step kills them after the app, and its Start step creates and starts them before the app, because on runc the instance's network namespace goes with the app's launch. A sidecar restart in flight holds off the instance's own restart and retirement until it ends. Sidecars have no adoption records, so a Bun restart retires them with every other unrecorded launch and registers them as due on each adopted instance; the next tick starts them again.

**Sidecar source ownership (#2693):** A sidecar's cgroup is bound to its app's namespace and `allow_from` grants by `reconcile_namespace_firewall` (#1426). Its kernel entries are owned by its instance's egress owner: `EgressBinding::sidecar_cgroups` records each live sidecar cgroup, checkpointed before the entry is written, and keeps a departed one until the reconcile has deleted its entries (`sidecar_cgroups_to_record`). Startup adoption counts them as owned sources (`owned_sources`, `account_kernel_sources`), so a Bun restart with the pinned maps kept adopts the instance, and `clear_egress` deletes the sidecars' entries with the instance's own. The reconcile doesn't ask the runtime for a running sidecar's cgroup on every sync (#2727): on runc that's a `runc state` through the generation's claim, which until 0.4.1 was a journalled owned command with 13 fsyncs and is now an unjournalled query (#2628). `sidecar_cgroup` asks once and remembers the answer on the sidecar's `SidecarRun` until its runtime changes. The state sweep seeing it exit, a restart alone (begin and finish), its instance restarting it (`started_with`) or stopping (`cancel_relaunches`), a node-gate refusal (`park`) and a new registration each forget it, and nothing is remembered for a sidecar that is down, restarting or parked. A restarted Bun remembers nothing, so it reads each adopted sidecar's cgroup once.

**Reconnect after Bun restart:**

1. On startup, Bun reads the instance records it wrote for each launch (`adopt_recorded_instances` in `src/bun/agent/records.rs`) and the runtime's durable launch inventory (the runc intent journal, the process records).
2. For each record, the runtime backend adopts the instance only on positive evidence that it's still the same live launch (`runc state`, the Apple `container inspect`, or the process's pid, start time and boot id). A launch it can't prove is retired, never guessed at. An adoption that doesn't answer within 10 s is fenced: Bun kills the instance, and once the runtime confirms it has exited, retires it like a refused one, so reconciliation starts it again and the rest of the node starts as usual. Only a kill that isn't confirmed refuses startup (#2541). runc runs the adoption in a task of its own under the instance's lifecycle lock, so the kill waits for it to finish and nothing it started is left behind; the kill gets the adoption's 10 s on top of its own bound for that reason.
3. Re-attach log capture (Ketchup resumes).
4. Resume health checking.
5. Re-populate the Onion service map from the adopted instances.
6. Compare what's running with the placements the leader assigns this node and reconcile (start missing workloads, stop unexpected ones).

### 5.2 Process Workload Lifecycle

> **Status: the isolation stack (steps 7-12) is planned — not yet implemented.** What ships today is the admission gate in step 3 (deny-by-default binary allowlist plus honest refusal of isolation a node can't provide) followed by a direct host `spawn` of the binary, in its own process group, with the spec's environment and stdout/stderr captured (`src/grill/process.rs`). The mount/PID/network/UTS namespaces, the seccomp profile, and dropping to the `burger` user (steps 7-12 below) describe the target design; a process workload currently runs as a child of its durable foreground owner, without that isolation stack. Treat steps 7-12 as the roadmap, not a description of the running binary.

**Start a process workload:**

1. Receive `AppSpec` from WorkloadSupervisor. Verify it sets `exec` or `script`, not `image`.
2. Transition to `Pending`.
3. **Admission (deny-by-default):** Before anything is allocated, the WorkloadSupervisor refuses a workload this node can't honour. Host execution is **deny-by-default**: an `Exec` binary runs only if its absolute path appears in `node.toml`'s `[process_workloads] allowed_binaries`, and a `Script` runs only if the interpreter (`/bin/sh`) is allowlisted too — a script is just host execution of the shell, so an empty allowlist refuses it exactly like an un-listed binary. An empty or absent allowlist therefore denies every host workload, not allows it. (Container workloads via runc/apple are unaffected; the allowlist gates only ProcessGrill host execution.) The refusal is a `DeployFailed` error surfaced to the caller, not a silent drop. Mount isolation is enforced here too: if the config asks for it on a node that can't provide it (a non-Linux host), the deploy is refused rather than run with a host process that can see every workload's volumes.
4. **Write inline script (Script only):** Write the script content to a temporary file in a Bun-managed temp directory (outside any workload's mount namespace). Mark it executable (`chmod 0755`). Compute and record the SHA-256 hash for the event log.
5. **Allocate port:** Same as container workloads -- request from PortAllocator if the workload declares a port.
6. **Create cgroup:** Identical to container workloads (step 5 of 5.1).
7. **Create namespaces:** Use `clone()` with `CLONE_NEWPID | CLONE_NEWNET | CLONE_NEWNS | CLONE_NEWUTS` to create a child process in isolated namespaces.
8. **Set up mount namespace:** In the child, create a restricted filesystem view:
   - **Default read-only mounts:** `/usr/bin`, `/usr/local/bin`, `/usr/lib`, `/usr/local/lib`, `/lib`, `/lib64`, `/etc/resolv.conf`, `/etc/hosts`, `/etc/ssl`
   - **Default read-write mounts:** A per-workload tmpfs at `/tmp`; the volume path if declared
   - **Blocked (not mounted):** `/etc/shadow`, `/etc/sudoers`, `/var/lib/reliaburger`, other workloads' paths, `/root`, `/home`, `/dev` (except granted GPU devices)
   - **Explicitly granted:** Each `allow_paths` entry is bind-mounted (read-only by default, read-write if `:rw` suffix)
9. **Set up network namespace:** Same as container workloads -- veth pair, port mapping, Onion eBPF attachment.
10. **Decrypt secrets and prepare identity:** Identical to container workloads (steps 7-8 of 5.1).
11. **Apply seccomp profile:** Load the default seccomp profile (blocks `mount`, `reboot`, `kexec_load`, `init_module`, etc.). Identical to the container seccomp profile.
12. **Drop privileges:** Switch to the `burger` user. Apply granted capabilities (if any) via `prctl(PR_CAP_AMBIENT)`.
13. **Exec the binary (Starting):** `execve()` the binary with args (for Exec), or the temp script file (for Script). Capture stdout/stderr and pipe to Ketchup. Before any launch generation exists, `ProcessGrill::create` resolves the program the way `execvp` would (a path directly, a bare name on the workload's `PATH`). A missing file, a directory or a file with no execute bit returns `GrillError::LaunchRefused` (`binary not found: <path>` or `binary not executable: <path>`). The deploy fails at once, the instance moves to `Failed` with that reason, and `/v1/status` reports it as the row's `reason` for `relish status` and `relish wtf` (#881). The same check refuses a spec that isn't a host workload: an image app, or an init container with its own image, fails with `needs a container runtime to run image <image>, and this node's runtime is process` (`LaunchProblem::NeedsContainerRuntime`, #914). The process runtime used to run an image app's `command` on the host, bypassing the allowlist, and `sleep 86400` for an app with no command, so the app looked as though it ran. A spec with no command at all is refused as `no command to run`; nothing stands in for it. Evidence that can't be read for another reason doesn't refuse; the launch reports what it finds. A binary deleted after that check is caught at `exec`: the execution gate holds a close-on-exec copy of its activation socket, so a successful `exec` closes it silently and a failed one writes a `GateReport` (with its `errno`) back to the owner, which records it as `gate` in its durable record. `ProcessGrill::start` waits for that record and turns ENOENT into the same `LaunchRefused` (EACCES into `binary not executable`), and any other gate failure into `StartFailed` with the gate's reason (#905). A restart whose create or start is refused goes straight to `Failed` with the reason, without spending its restart budget.
14. **Health wait, running, health checking:** Identical to container workloads (steps 12-15 of 5.1).

**GPU and rootless admission.** The same admission gate rejects two more silent lies the review flagged. A workload requesting a GPU (`gpu = N`, N above 0) is refused on every node, whatever `[resources] gpu_enabled` and detection say: nothing passes a device into the container or counts which card a workload holds, so admitting one would start it without its GPU (D41, #701). `relish apply` refuses it first; this gate is the second line. GPU detection is real: Bun probes `/dev/nvidia0` and, when present, parses `nvidia-smi --query-gpu` to count cards, falling back cleanly to "no GPUs" on any node without the hardware or the tool. (OCI `/dev/nvidia*` device passthrough into the container spec is a follow-up; this pass makes placement honest rather than passing an ungoverned device set.) On a **rootless** node, a workload declaring cpu/memory limits is refused rather than run silently unlimited: rootless runc can't set cgroup limits without a systemd user scope Bun doesn't yet wire, so the honest answer is to fail the deploy and tell the operator to run as root or drop the limits.

**Stop a process workload:**

1. Identical to stopping a container, but signals are sent directly to the process PID rather than through runc.
2. Cleanup includes: removing the cgroup, removing the network namespace, deleting the temp script file (if Script), releasing the host port.

### 5.3 Health Checking

Bun's HealthChecker runs as a dedicated async task that manages a priority queue of upcoming health checks across all workloads on the node.

**Algorithm:**

```
loop {
    next_check = priority_queue.peek() // earliest deadline
    sleep_until(next_check.deadline)

    instance = next_check.instance
    spec = next_check.health_spec

    // Probe via the workload's network namespace
    result = http_get(
        addr: instance.container_ip,
        port: instance.internal_port,
        path: spec.path,
        timeout: spec.timeout,
        namespace_fd: instance.network_namespace_fd,
    )

    health_result = match result {
        Ok(status) if status.is_success() => HealthStatus::Healthy,
        Ok(status) => HealthStatus::Unhealthy,
        Err(Timeout) => HealthStatus::Timeout,
        Err(ConnectionRefused) => HealthStatus::ConnectionRefused,
        Err(_) => HealthStatus::Unknown,
    }

    // Update consecutive counters
    match health_result {
        Healthy => {
            instance.consecutive_healthy += 1;
            instance.consecutive_unhealthy = 0;
        }
        _ => {
            instance.consecutive_unhealthy += 1;
            instance.consecutive_healthy = 0;
        }
    }

    // Evaluate state transitions
    if instance.state == HealthWait
       && instance.consecutive_healthy >= spec.threshold_healthy {
        transition(instance, Running)
        onion_service_map.add(instance)
    }

    if instance.state == Running
       && instance.consecutive_unhealthy >= spec.threshold_unhealthy {
        transition(instance, Unhealthy)
        onion_service_map.remove(instance)
    }

    if instance.state == Unhealthy
       && instance.consecutive_healthy >= spec.threshold_healthy {
        transition(instance, Running)
        onion_service_map.add(instance)
    }

    // Schedule the next check
    priority_queue.push(instance, now + spec.interval)

    // Emit result
    event_log.append(HealthCheckResult { ... })
}
```

**Health checks for workloads without a `health` field:** an app that declares a `port` gets an implicit TCP check on it (#634, decision 6; `HealthCheckConfig::implicit_tcp` in `src/bun/health.rs`): a connect at the default timings (every 10 s, a 5 s timeout, a 300 s `startup_timeout`, `threshold_unhealthy = 3`, `threshold_healthy = 1`). It decides readiness only: the instance is routed once the port accepts, withdrawn when it stops accepting, and never restarted on health (`restart_after` is `None`, as with `restart = false`). An instance whose port never opens is given up at the end of its startup window with `restart.never_healthy`, as with any check. An app with no `port` has nothing to probe, so Bun uses process liveness as the health signal: running means ready. Either way, if the main process exits, the workload is restarted per the restart policy. Before 0.4.0 an app with a `port` and no `health` was also ready as soon as its process ran, so its first clients could be refused while it opened the port. A check is registered before the instance's process starts; one that falls due while the instance is still `Pending`, `Preparing`, `Initialising` or `Starting` is looked at again at the next health tick (1 s) rather than a whole `interval` later, so a fresh instance is probed as soon as it runs.

### 5.4 Cgroup Management

Bun uses cgroup v2 exclusively. The cgroup hierarchy is:

```
/sys/fs/cgroup/reliaburger/
  {namespace}/
    {app_name}/
      {instance}/
        cpu.max          = "{limit_us} {period_us}"   // from cpu.limit
        memory.max       = {limit_bytes}              // from memory.limit
        io.max           = {blkio_limits}             // for fault injection disk-io throttle
        cgroup.procs     = {pid}
```

**CPU accounting:**

- `cpu.max` is set from the `cpu.limit` field. For "500m" (500 millicores), this becomes `50000 100000` (50ms of CPU time per 100ms period). This is what the generated OCI spec carries (`OciCpuResources { quota, period }` in `src/grill/oci.rs`).

**Memory accounting:**

- `memory.max` is the hard limit. When exceeded, the OOM killer activates. This maps to `memory.limit`. It is the only memory field written to the OCI spec (`OciMemoryResources { limit }`).

> **Requests (`cpu.weight`) — implemented.** When a workload declares a CPU
> request, Grill emits a `cpu.weight` (from `cpu.request`, via
> `cpu_weight_from_millicores`) into the OCI `linux.resources.unified` map, so
> runc writes it to the container's cgroup v2. This gives proportional CPU
> sharing under contention. A memory request is a scheduling reservation only
> and sets no cgroup file. It used to become `memory.high`, which throttled
> `runc init` itself (about 10 MiB of anonymous memory with runc 1.4) inside
> the cgroup before the workload ran: with no swap the kernel can't reclaim
> it, so an 8 MiB request held the start past Bun's 10 s deadline (#1955).
> `memory.low` isn't used either, because our parent cgroups carry no
> protection for it to draw on. A reusable executor's `task` cgroup, which
> Bun writes itself rather than through runc, follows the same rule: its
> `memory.high` is `max` and its limit is the only ceiling.

**Process accounting (jobs, #741):**

- A job's `pids` (1 to 32768, `PidsLimit` in `src/config/types.rs`) is the most processes and threads one command may hold. Deserialisation refuses anything else, so TOML, the JSON API and Raft all carry a value in range.
- A reused executor (`shared-runc` or a native host executor) writes it to the command's `task/pids.max`, 256 when the job omits it (`DEFAULT_COMMAND_PIDS`). It's part of the `ExecutorProfile` and the compatibility key, with an omitted limit and an explicit 256 keying the same. The helper's sibling `helper/pids.max` stays 16 (`HELPER_PIDS`); the helper's OCI resources drop the job's `pids` so runc can't overwrite it.
- A fresh `runc` job carries it as the OCI `linux.resources.pids.limit` (`OciPidsResources`), and has no limit without it, as with an omitted `cpu` or `memory`.
- It's a limit, not a request: the reservation doesn't change. A node that can't enforce host limits refuses a host job that sets it, the same verdict it gives CPU and memory ranges (`capability_refusal`). Apps don't take the field.

**Node-wide OOM order (#984):** a cgroup's `memory.max` decides a cgroup OOM,
but when the whole node runs out the kernel's global OOM killer picks by
`oom_score_adj`. The systemd units we ship run Bun at `OOMScoreAdjust=-900`,
and every workload spec Grill generates (apps, init containers, jobs, executor
helpers and fresh-container tasks) carries `process.oomScoreAdj` of
`WORKLOAD_OOM_SCORE_ADJ` (+500, `src/grill/oci.rs`). runc applies it to
containers; the process owner's execution gate raises a host workload to it
before `exec`, and never lowers a score. Without it every workload inherited
Bun's -900. A node-wide OOM therefore takes a workload or a task before Bun,
the node's daemons and Lima's guest agent (-500).

> **OOM detection via `memory.events` inotify — planned, not yet implemented.** There is no inotify watch on `memory.events` today, so an OOM kill is observed only through the workload's exit and the ordinary restart path, not as a distinct structured OOM event with the cgroup's memory state.

**GPU device isolation:**

- Bun detects NVIDIA GPUs at startup by probing `/dev/nvidia0` and parsing `nvidia-smi --query-gpu` (Linux only, no vendor library linked in), and admission refuses every GPU workload until device passthrough lands (#359; see the admission gate in §5.3.1).
- Writing `devices.allow` for the specific `/dev/nvidia{N}` device, and setting `NVIDIA_VISIBLE_DEVICES`/`CUDA_VISIBLE_DEVICES` in the workload's environment, is the OCI passthrough follow-up: placement is honest today, but the allocated device is not yet plumbed into the container spec. **TODO(Phase-follow-up):** OCI `/dev/nvidia*` device passthrough.

### 5.5 Self-Upgrade Sequence

The self-upgrade mechanism replaces the Bun binary on every node in a rolling fashion. Bun is the orchestrator for its own upgrade. This section describes the shipped implementation (Phase 14, `src/upgrade/`); the design rationale for the choices below lives in `docs/plans/archive/2026-07-06-plan-self-upgrade.md`.

Three decisions shape everything that follows, and each earns its keep against the alternatives an earlier draft assumed:

1. **Directives travel over the node HTTP API, not the reporting tree.** The reporting tree is upstream-only (reports and acks flow towards the leader). Adding a downstream command path would have changed its positional binary wire format mid-phase, and mixed-version wire formats are exactly what an upgrade creates. So the leader POSTs to each node's token-authenticated `/v1/upgrade/apply` instead.
2. **Version discovery polls `GET /v1/version`, not gossip.** Adding a version field to the gossip `MembershipUpdate` would break positional binary decoding for the old nodes still running during the mixed-version window. Polling an HTTP endpoint carries no such wire-format risk. Rejoin is confirmed separately (see the orchestrator's completion gate below): a node is only "done" once it is back in the gossip mesh *and* HTTP-healthy at the target version.
3. **The leader upgrades in place; there is no leadership transfer.** openraft 0.9 has no graceful transfer, and a naive `raft.trigger().elect()` on a follower can't win against a live leader's heartbeats (anti-disruption / leader-stickiness). So the leader execs itself LAST: exec is sub-second, a council of ≥3 keeps quorum through the bounce, and the returning node re-establishes leadership and finishes the run via the orchestrator's poll-first idempotency. (`POST /v1/cluster/elect` stays a manual admin tool for moving leadership before maintenance; the upgrade path does not use it. Since 0.2.1 it holds the old leader's elections before campaigning, so the move sticks: see `gossip-mustard.md` §5.2, "Moving leadership off a voter".)

**Node-level upgrade sequence (executed on each node that receives a directive):**

```
1. Receive the upgrade directive at POST /v1/upgrade/apply (leader → node,
   bearer-token authenticated). Directive (UpgradeDirective) contains:
     - upgrade_id           idempotency key
     - target_version       e.g. "v1.4.0"
     - binary_sha256        content address in Pickle
     - embedded_signature   Ed25519, from the release key set
     - external_signature   Ed25519, from the operator's external key
                            (mandatory for network upgrades; None air-gapped)
     - source               Pickle { registry_address } or LocalFile { path }

   Re-delivering the same upgrade_id while it is in flight is a no-op; a
   node that already REVERTED this id refuses to re-attempt it (the
   crash-loop guard). A retry via `relish upgrade resume` is issued under a
   fresh id so it looks like a new run.

2. Fetch the binary from Pickle, content-addressed by binary_sha256 (the
   leader stored it there before starting the run). Air-gapped upgrades read
   the local file instead. An unavailable registry (connection error,
   cut-off body, 5xx/408/429, or a timeout: 5 s for headers, 60 s per
   attempt, 75 s ceiling for the whole fetch) is retried for 10 s; if it is still down the
   node answers 503, which the leader treats as transient and re-sends with
   backoff (3 s doubling to 30 s) for up to 2 minutes before pausing. Any
   other refusal (409: a 4xx from the registry, a failed verification, a
   version the policy refuses) pauses the run at once.

   The binary is never held in memory (#892). The body goes to a private
   candidate file in the binary directory (`.candidate-*`, owner-only) as
   it arrives; a local file is copied into one. A failed or timed-out
   attempt deletes its file, and startup removes candidate files nobody
   has touched for ten minutes (a killed Bun's leftovers). Pickle serves
   the blob by streaming the file in 64 KiB pieces, and `relish upgrade
   start` pushes it the same way, so no step on any node costs a copy of
   the binary.

3. Verify integrity, in this order:
   a. SHA-256 of the received bytes matches binary_sha256. The checks read
      the candidate through a read-only memory map: Ed25519 needs the whole
      message as one slice, and mapped pages are file-backed, reclaimable
      memory rather than heap.
   b. embedded_signature verifies against the key set compiled into the
      CURRENT running binary.
   c. external_signature verifies against external_signing_key in node.toml
      (required for network upgrades).
   d. the verified candidate file itself (made `0700`) answers
      `--compatibility` with this node's protocol and state pair. The
      candidate has 60 s from launch to answer; the bound is a hang guard,
      wide because macOS assesses the first exec of every new executable
      one file at a time across the host (about a second for a release
      `bun`, longer behind other new executables), and the copy is always
      new. A timeout names how far the candidate got (pid, first output,
      exit). The probe that passed is the file staged in 4, renamed into
      place, so the bytes that run are the bytes that were checked.
   e. the version in that answer is target_version (#2403). Signatures
      cover bytes, not the label (a file name, a metadata key), so a
      genuine older release under a newer label would otherwise pass the
      downgrade gate. A candidate that prints no version predates 0.3.4
      and is accepted only with allow_downgrade. After the swap, a binary
      that is neither the marker's target nor its previous version reverts
      (RevertAndExecPrevious) instead of archiving the marker as stale.
   Any failure aborts before staging: the node reports failure and does NOT
   swap.

4. Stage the binary and its detached signature under the version store,
   then flip the current symlink atomically to the new version.

   The hashing and signature checks in 3 and the staging in 4 read, hash
   and write the whole binary: seconds for a large build. They run on
   Tokio's blocking pool (`spawn_blocking`), never on a runtime worker.
   Done in place they starved the node's Raft core, which missed the
   leader's heartbeats and called an election just before the exec,
   deposing a healthy leader on every voter swap (#783). So do the other
   steps whose cost grows with the binary or the disk: copying a local file
   into its candidate and deleting an unstaged probe in 3, and syncing the
   `Staged` marker. On a busy
   disk each of those alone held a worker for 0.2 to 0.6 s (#794). The
   worker only launches the probe and waits for its answer.

5. Exec the new binary in place (execve). The PID does not change; running
   containers keep serving. On startup the new Bun ADOPTS its still-running
   workloads from on-disk instance records (see 5.1 reconnect / grill
   adopt) rather than restarting them, re-attaches log capture, resumes
   health checking, re-populates the Onion service map and rejoins gossip.

6. Automatic rollback on a failed swap: if the new binary crashes or fails
   its boot checks, the node reverts the symlink to the previous version,
   execs it, and records the reverted upgrade_id so the leader observes the
   revert on its next version poll and pauses the run.

   The new binary counts each boot before it reads its config (#2415).
   Before the swap in 5, the old binary writes a pointer beside the entry
   symlink, `{binary_dir}/.{stem}.upgrade-pending`, naming the marker's
   absolute path and `max_boot_attempts`. The first thing an agent boot does
   (after `--compatibility`, `testapp` and the appliance commands, which
   are not boots, and also when its command line fails to parse) is find
   the pointer from the executable path, load the marker and run
   `decide_startup`. A counted boot is persisted at once; one past the
   budget flips the symlink back and execs the previous version. Startup
   recovery, after config load, takes that count as it is. The pointer is
   removed with the marker: on commit, a completed revert, a stale-marker
   archive and a failed exec. It is node-local, not cluster state. A node
   whose `[upgrades] binary_dir` is not the directory the executable runs
   from counts in startup recovery only.

   The marker and the pointer each carry a `schema` number, read as a
   floor (`src/schema_floor.rs`): a reader refuses a number below the
   oldest it reads and reads any higher one whose known fields decode, so
   both files only ever gain fields. The pointer also carries the
   upgrade's id and its previous and target versions. A marker that is
   there and can't be read (a read error, a `schema` below the floor, a
   shape that doesn't decode) is never archived, deleted or taken for "no
   upgrade" (#3491). What the pointer says decides: a version other than
   the pointer's previous one reverts to it at once; the previous version
   records the revert in the history from the pointer and boots, with the
   marker left in place so that a new upgrade is refused by name; no
   pointer means no swap happened, and the running version boots the same
   way; a pointer that can't be read either makes `bun` refuse to start,
   naming both files. `bun` treats every error from startup recovery as a
   refusal (`startup_step`), never as a warning. A marker that reads and
   can't be rewritten (a full disk) is no such error: a boot that can't be
   counted reverts to the marker's previous version, and only a revert
   that fails is a refusal. `GET /v1/upgrade/status` names a marker it
   can't read in `in_flight_unreadable` (`{"file", "reason"}`, else
   `null`), beside an `in_flight` that is then `null`. A field of either
   file never changes its meaning under the same name: an older reader
   would misread it with no refusal. `POST /v1/upgrade/marker/set-aside`
   (unscoped admin, audited as `upgrade.marker_set_aside`; `relish upgrade
   set-aside --node <node>`) moves a marker the node can't read to
   `marker.json.set-aside-<UTC time>` beside it and answers
   `{"outcome":"moved", "file", "moved_to", "reason"}`; the node then takes upgrades again. It takes no
   path, refuses a marker that reads (or none), leaves the pointer to the
   next start, and is only ever an admin's request: bun archiving a marker
   by itself was the bug. It can't help when bun refuses to start.
```

**Cluster-level upgrade orchestration (leader-side, `src/upgrade/orchestrator.rs`).**

The whole rolling walk lives in Raft under `DesiredState.active_upgrade`, so a leader change mid-run is a *resume*, not a restart: whichever node holds leadership drives the loop from the replicated state. Each tick polls reality first (`GET /v1/version` per node) and takes at most one round of actions, which makes every directive idempotent by observation.

```
1. Start: relish asks every node its platform (`platform` in
   GET /v1/version, through the connected node's relay), downloads one
   release build per platform present, checks each against the metadata's
   SHA-256, adds the operator's signature (--external-key, or a countersigned
   --sig) and pushes each to the connected node's Pickle. The start request
   carries `binaries`, one PlatformBinary { platform, sha256, signatures }
   per platform. The leader records the plan in Raft with each node's
   platform; the orchestrator directs every node to its own platform's build
   and refuses a node whose platform has none. The plan's per-node ROLE and
   ADDRESS are derived server-side from gossip membership and the Raft voter
   set — a client can't upgrade a node under a false identity (a spoofed
   address or a mislabelled leader is rejected).

   relish takes the single-node path only on the node's explicit 503
   "no council on this node" from GET /v1/upgrade/cluster; any other error
   stops the command. Until 1.0 a rolling upgrade works only between builds
   with the same protocol and state pair; `metadata.json` names each
   release's pair, and relish refuses a release with another one.

2. Workers, in batches of --parallel (default 1):
   direct each, then wait until it polls back healthy at the target AND
   gossip reports it Alive again. Any failure pauses the run.

3. Council members, strictly one at a time, and only while quorum has
   headroom. Headroom counts LIVE voters (configured voters cross-referenced
   against gossip Alive), not just configured ones: with a voter already
   down, upgrading another that would drop live voters below quorum is
   refused.

4. Leader last, in place (see decision 3 above): the current leader directs
   its own /v1/upgrade/apply, execs, and the returning process finishes the
   run. No leadership handoff.

A node reaches "Healthy" only when it is on the target version, HTTP-healthy,
AND back in the gossip mesh. A node that comes up HTTP-healthy but never
rejoins gossip is held (and eventually times out and pauses the run) — it is
isolated, not done.

Every call a tick makes is bounded, in `step` itself, so one silent node can't
stall the walk (#2416). A group's probes run concurrently, each within
PROBE_TIMEOUT (5 s); one that runs out counts as unreachable, and the 300 s
stuck-node timeout runs as usual. A directive gets DIRECTIVE_TIMEOUT (150 s:
the node answers only after its fetch, up to 75 s, and its compatibility
query, up to 60 s); one with no answer is a transient failure, retried with
backoff. Both cluster HTTP clients connect within 5 s.
```

**Rollback:**

```
$ relish upgrade rollback [version]
```

- Runs the SAME order as an upgrade (workers → council → leader last), not the reverse. Leader-last is the invariant that keeps the orchestrator coordinated, and it holds in both directions.
- The previous binary is already on every node's disk, so there is no download or Pickle distribution step — rollback is faster than the initial upgrade.
- The leader rolls back last, in place, exactly as it upgrades last.

### 5.6 `node.toml` Parsing

Bun reads a node config only when you pass `--config PATH`. Without it, every field takes its default (suitable for a first node or a laptop). There's no default path that Bun looks in: `/etc/reliaburger/node.toml` is just where the quickstart and the systemd units we ship put the file, and they pass it with `--config`.

1. Deserialize the TOML with `serde`. Every section has `#[serde(default, deny_unknown_fields)]`, so a missing key takes its default and a misspelt or unknown key stops Bun at startup.
2. **Validate** (`NodeConfig::validate`, `src/config/validate.rs`). Among other checks:
   - `storage.*` paths and `storage.allowed_host_paths` entries must be absolute.
   - `resources.reserved_cpu` and `resources.reserved_memory` must be valid resource strings (e.g. "500m", "512Mi").
   - `network.port_range` must have `start < end`.
   - `upgrades.external_signing_key`, if present, must parse as a key.
   Bun doesn't check the form of `cluster.join` addresses; a bad one fails when Bun tries to reach it.
3. **Fill in missing values:**
   - `node.name`: `node-<gossip_port>`. It isn't read from the hostname.
   - `network.advertise_address`: `127.0.0.1`. It isn't detected from the default route, so set it on every node another machine must reach.
   - GPUs: counted at startup when `resources.gpu_enabled` is true.
4. **Create storage directories** if they don't exist. When the configured data directory can't be created, Bun falls back to a per-user data directory.
5. **No hot reload.** Bun doesn't watch `node.toml`. Every change takes effect at the next Bun restart.

---

## 6. Configuration

Node configuration is the TOML file passed with `bun --config` (conventionally `/etc/reliaburger/node.toml`). Every field has a default; the minimal configuration for joining a cluster is:

```toml
[cluster]
name = "default"
join = ["10.0.1.5:9443"]
```

### 6.1 Full Reference

The table below covers the common keys, not all of them. The [manual's node config sections](../manual/13_reference.md#node-config-sections) and `src/config/node.rs` are the authority: every section refuses keys it doesn't know, so a key that isn't in the code stops Bun at startup.

| Section | Key | Default | Valid Range / Type | Description |
|---------|-----|---------|--------------------|-------------|
| `[node]` | `name` | `node-<gossip_port>` | string | Human-readable node name. Must be unique in the cluster. |
| `[node.labels]` | (any key) | (none) | string key-value pairs | Arbitrary labels for placement constraints. `zone`, `rack`, `storage`, `role` are common. |
| `[cluster]` | `name` | `default` | DNS-style name | Stable cluster identity and SPIFFE trust domain. Must match on every node. |
| `[cluster]` | `join` | `[]` | list of `"host:port"` strings | Addresses of existing cluster members. Empty for first node. |
| `[storage]` | `data` | `/var/lib/reliaburger/data` | absolute path | Raft log, scheduling state. Small, critical. |
| `[storage]` | `images` | `/var/lib/reliaburger/images` | absolute path | OCI image layers (Pickle). Large, read-heavy. |
| `[storage]` | `logs` | `/var/lib/reliaburger/logs` | absolute path | Application logs (Ketchup). Append-heavy. |
| `[storage]` | `metrics` | `/var/lib/reliaburger/metrics` | absolute path | Time-series data (Mayo). Append-heavy, random reads. |
| `[storage]` | `volumes` | `/var/lib/reliaburger/volumes` | absolute path | Persistent app data. Must be reliable. |
| `[storage]` | `allowed_host_paths` | `[]` | list of absolute paths | Prefixes a volume or config-file `source` may mount from. Empty refuses every host path; the storage, identity, script and key directories are refused even under a listed prefix. |
| `[runtime]` | `allowed_capabilities`, `allowed_sysctls`, `allowed_devices` | `[]` | capability names; namespaced sysctl names or `net.`/`fs.mqueue.` prefixes ending in `.*`; device paths under `/dev` | The runtime knobs an app's `[app.x.runtime]` may use on this node (#1122). Advertised to the scheduler only on rootful runc. See deployments 5.10. |
| `[resources]` | `reserved_cpu` | `"500m"` | resource string (millicores) | CPU reserved for system + Bun. Not allocatable. |
| `[resources]` | `reserved_memory` | `"512Mi"` | resource string (bytes) | Memory reserved for system + Bun. Not allocatable. |
| `[resources]` | `gpu_enabled` | `true` | bool | Auto-detect NVIDIA GPUs (probe `/dev/nvidia0`, parse `nvidia-smi`) at startup. When false, GPU workloads are refused on this node. |
| `[network]` | `advertise_address` | `127.0.0.1` | IP address | IP address this node advertises to the cluster. Not auto-detected: set it on any node another machine must reach. |
| `[network]` | `port_range` | `{ start = 10000, end = 32767 }` | table of `start` and `end` (end exclusive); `start` must be below `end` | Ephemeral port range for container port mapping. |
| `[images]` | `max_storage` | `"0"` | resource string (bytes), `"0"` is unlimited | Maximum disk space for Pickle image layers. |
| `[images]` | `redundancy` | `2` | integer | Number of copies of each pushed layer, the pusher's included. |
| `[images]` | `gc_retain_days` | `7` | days | Expire an image this many days after its last tag moved or was deleted, unless an app or job pins it. |
| `[images]` | `external_registries` | `[]` | list of registry objects | External OCI registries for pulling images not in Pickle. |
| `[images]` | `mirrors` | `{}` | map of upstream host to mirror `host[:port]` | Registries tried first for digest-pinned images; the upstream is the fallback. |
| `[logs]` | `retention_days` | `7` | days | Days to keep log files. |
| `[logs]` | `max_storage_mb` | `2048` | megabytes, `0` is unlimited | Maximum disk space for logs. |
| `[metrics]` | `collection_interval_secs` | `10` | seconds, above 0 | How often Bun collects its node's metrics. |
| `[metrics]` | `retention_days` | `7` | days | Days to keep metrics files. |
| `[metrics]` | `max_storage_mb` | `1024` | megabytes, `0` is unlimited | Maximum disk space for metrics. |
| `[ingress]` | `enabled` | `false` | bool | Whether this node serves external ingress traffic. |
| `[ingress]` | `http_port` | `80` | 1-65535 | HTTP listen port for Wrapper. |
| `[ingress]` | `https_port` | `443` | 1-65535 | HTTPS listen port for Wrapper. |
| `[ingress]` | `tls_cert` | (none) | path | Operator-supplied TLS certificate chain. Set with `tls_key`. |
| `[ingress]` | `tls_key` | (none) | path | Operator-supplied TLS private key. Set with `tls_cert`. |
| `[process_workloads]` | `allowed_binaries` | `[]` | list of absolute path strings | Binaries permitted to run as process workloads. Empty = disabled. |
| `[testing]` | `safety_class` | `"unknown"` | `unknown`, `development`, `staging`, `production` | Typed safety boundary for Phase 15 operations. Unknown is protected. |
| `[testing]` | `allowed_operations` | `[]` | list of operation names | Server-owned permissions for diagnostics, isolated workloads, faults, node changes, capacity saturation and external probes. |
| `[testing]` | `allow_protected_mutation` | `false` | bool | Additional server-side gate for mutation on unknown/production clusters. A client flag cannot change it. |
| `[testing]` | `max_lease_seconds` | `3600` | positive integer seconds | Maximum lifetime of a server-owned test resource lease. |
| `[upgrades]` | `external_signing_key` | (none) | `"ed25519:..."` | External signing key for dual-signature verification. Required for network upgrades. |
| `[upgrades]` | `retain_versions` | `3` | at least 1 | Number of previous binary versions to keep on disk. |
| `[testing]` | `external_probe_allowlist` | `[]` | exact `host:port` strings | External destinations `relish path` may probe after its independent Admin, operation and protected-cluster checks; an empty list permits none. Wildcards and CIDRs do not match. |

---

## 7. Failure Modes

### 7.1 Bun Process Crash

**What happens:** Bun exits unexpectedly (panic, SIGSEGV, OOM-killed). A
node-wide OOM should take a workload first: Bun runs at -900 and every
workload at +500 (see "Node-wide OOM order").

**Detection:** systemd (or equivalent init system) detects the process exit. The Mustard gossip layer on peer nodes detects the heartbeat timeout (default 5 seconds).

**Impact:**

- Running containers are NOT affected. runc's containers (and the Apple VMs) don't depend on Bun's process.
- eBPF programs persist in the kernel. Onion service discovery and firewall rules continue functioning for existing connections.
- No new containers can be started or stopped.
- Health checking pauses. Unhealthy instances are not removed from the service map until Bun restarts and re-evaluates.
- Log capture (Ketchup) stops. Logs are buffered in the container's stdout pipe (Linux pipe buffer is 64KB per default; larger with `F_SETPIPE_SZ`).
- Metrics collection (Mayo) stops.
- The Onion service map becomes stale (no updates for new workloads or health changes).

**Recovery:** systemd restarts Bun. On startup, Bun reconnects to running containers (see 5.1 reconnect), resumes all operations, and reconciles state with the cluster: it polls the leader for its placements and reports to it.

A restart may also change the runtime flag. When a node moves from `--runtime runc` or `--runtime process` to `mixed` (or to `auto`, which selects `mixed` where runc exists), its running workloads have no `runtime-routes` entry, because only the mixed runtime writes routes. Before startup recovery reads the launch inventory, and after the runtime has its workload DNS resolver (each runc launch records the resolver, and the runc journal refuses a live launch recorded under a different one, #839), Bun routes each launch that exactly one backend's ownership journal lists, and that fits that backend, to it, and logs the instances it routed. Without this step every `runc` to `mixed` restart with running containers failed and systemd restarted Bun in a loop (#823). A launch both backends list stays unrouted and recovery refuses it. An image app that the process runtime ran as a host process couldn't be routed either (#827), but the process runtime now refuses image apps (#914), and 0.2.1 starts from fresh state, so no such launch exists to route.

### 7.2 Container Runtime Failure

**What happens:** A runtime command (`runc run`, `runc state`, `runc kill`, or the Apple `container` CLI) fails or hangs.

**Detection:** Grill runs each command as a child process with a deadline (a `runc` start gets 10 s) and reads its exit status. There's no runtime daemon to lose: no containerd and no gRPC socket.

**Impact:**

- Running containers continue: each is its own process tree, not a child of a daemon.
- The one operation fails. A start that fails marks the instance failed, and the supervisor's restart path tries again with back-off.
- Health checks that probe the workload's network endpoint still work.

**Recovery:** Nothing to restart. The next command runs a fresh runtime process.

### 7.3 Node Disk Full

**What happens:** A storage path runs out of space.

**Detection:** Bun monitors disk usage for each configured storage path. The one built-in disk alert, `disk_high`, fires as a warning when node disk usage stays above 80% for 5 minutes (`src/mayo/alert.rs`). `relish wtf` reports disk pressure.

**Impact:** Depends on which path is full:

- `data` full: Raft log cannot append. Node cannot commit state changes. If this node is a council member, it falls behind.
- `images` full: Image pulls fail. New container starts that require image layers fail.
- `logs` full: Log writes fail. Bun drops log lines and increments a dropped-logs counter (visible in metrics and `relish wtf`).
- `metrics` full: Metric writes fail. Downsampled data is retained; full-resolution data is dropped.
- `volumes` full: Application writes fail with EDQUOT (Btrfs) or ENOSPC (loop mount).

**Recovery:** Bun triggers garbage collection on the affected path. For images, unreferenced layers are removed. For logs and metrics, retention policies are enforced aggressively. For volumes, the operator must increase the volume size or delete data.

**Bounds that keep it from happening (#678):**

- `[logs]` and `[metrics]` default to `max_storage_mb = 2048` and `1024`. `0` is an explicit opt-out, and Bun refuses at startup a cap larger than the filesystem holding its data directory.
- Task data under `<data>/task-arrays/<id>/` is, while the run is active, a 22-byte-per-task ledger and a dense result index of 24-byte slots (a sparse file, so a worker pays only for the tasks it ran), plus kept failure output: one append-only segment per chunk grant, holding the head and tail of the first 16 failed tasks, written with one fsync per batch. A million tasks measure about 47 bytes per task while the run is active (`make bench-task-arrays` fails above 50). Once the run is terminal (the leader keeps it but no longer runs it) and the ledger writer has closed, the worker compacts it (#739): it rewrites the ledger's outcomes into `results`, one 14-byte slot per task (outcome, attempts, exit code, run time and a 32-bit grant attempt; the position is the index), fsyncs and renames it into place, then deletes the ledger, the live index and the launch fences. A finished run then measures 14.0 to 14.4 bytes per task, under the 16 MiB per million the plan asked for (`make bench-task-arrays` fails above 16). A compacted run is never opened to run again, and a grant attempt too large for 32 bits keeps the ledger instead. The index replaced a redb B-tree that measured 87 bytes per task, four times the ledger; ledger plus index, about 109 bytes per task, is the same order as the 82 bytes per accepted task the October qualification rig lost, and nothing else on the task path grows per task.
- Two fences guard a worker against delayed syncs, across restarts: `task-arrays/control.fence`, the newest control version (epoch, term, applied index) it has acted on (#745), and `task-arrays/<id>/grants.fence`, the highest attempt it has accepted per chunk (#902). Both change on nearly every busy tick, so both are two-slot files (`bun::fence_file`): each slot holds a magic number, a generation, the payload and a CRC32, and a change overwrites the slot that doesn't hold the newest generation, in place, with one `sync_data` before the node acts on it. A slot torn by a crash fails its CRC, and the other slot still holds the last change the node acted on; a file with no valid slot is refused, never read as empty. A payload that outgrows its slot (a grant fence with many chunks) moves to a new file with at least twice the room, written, flushed, renamed and its directory flushed, so that costs two flushes per doubling. Compaction deletes `grants.fence` with the launch markers.
- The leader prunes finished runs an hour after they finish with a replicated `Prune` write on its one-second tick, not only on the next registration, and each worker deletes a run's directory once the leader stops listing it. An idle cluster therefore returns to its baseline disk use.
- Task data counts toward disk pressure, and so does the audit log under `{data}/audit` (#798; `disk_pressure::node_data_bytes`). When they pass a quarter of the filesystem, or less than 1 GiB of it is free (absolute, since 5% of a large disk is tens of gigabytes), the worker keeps running and reporting the chunks it holds but advertises zero free slots, so the leader grants it nothing new until retention frees space. The free space is a `statvfs` on every sync; the byte count is a walk of every file, so it runs at most every 30 seconds (`TASK_DATA_REFRESH`) on the blocking pool, off the sync path, and syncs in between use the last measurement (#2446).
- Executor metadata is collected. Every reusable executor runs under a stable identity per namespace and slot, and each identity used to leave a runc intent record and lock, a bundle directory, a host owner directory and, on mixed nodes, a `runtime-routes/<id>.{json,lock}` pair behind for good, so metadata grew with every namespace that had ever run a job. Once retirement is proven (helper stopped, task cgroup empty, no published address), `Grill::forget_retired` deletes all of them. It refuses, and deletes nothing, while anything the identity owns might still be live, and lock files are unlinked only while held, so a failure can only leave metadata behind. Forgets of different identities run concurrently and share one garbage directory; a deletion another forget finished counts as done, so concurrent forgets never leave a route behind. Inventory snapshots list, then read: a host owner directory, a runc intent record or a mixed route that a concurrent forget removed in between has left, and the snapshot leaves it out. A mixed launch the backend still lists without its route is still refused (#924). At startup Bun sweeps this node's retired executor identities and any route file with no launch behind it. The same sweep removes this node's executor slot cgroups (`<namespace>/executor-<prefix>[-reuse|-host]/<slot>`) that no launch in a complete runtime inventory owns (#952). A slot's group belongs to the executor pool that ran it, and a killed Bun's pool dies with it: startup retirement removes the runtime's `helper` and `task` leaves, but nothing else removed the empty slot until a task needed that slot again, minutes later under a light load. Only empty groups can go, since the kernel refuses to remove a populated cgroup.
- App instance metadata is collected too (#738). App instances share none of the executor path: the agent asks the runtime to forget an instance once the supervisor has let it go, which happens when its app is deleted, when a scale-down or a rollout retires it (including a retirement that waited for remote release), and when startup retires a launch it doesn't adopt. A plain `relish stop` forgets nothing, because its stopped replicas stay owned until an apply rolls over them, and an adopted instance keeps everything. The deletion runs in a task, so no agent turn waits on its fsyncs, and the same refusal rules apply, including against a successor generation of a reused identity. Anything a refusal or a crash leaves behind is a retired launch with no adoption record, which the next start retires and forgets. Because the forget is spawned, it can rename a record away while an inventory read (startup adoption's, for one) is between listing the records and reading them; the inventory leaves out a record that vanished that way, since only a forget removes a published record and only a retired one, while a record directory that's still there without a readable intent still refuses (#877). The process runtime's single-instance status read follows the same rule: a journal lost because its whole directory was forgotten reads as not found, while a directory still there without its journal refuses (#2032). An instance's init containers (`<id>__init-<n>`) go with it (#850). The deploy worker reads each initialiser's runtime generation straight after creating it and hands it to the loop, and retirement asks the runtime to forget exactly that generation (`Grill::forget_retired_generation`). An immediate redeploy reuses the same initialiser identity, so the runtime refuses while any other generation owns it: a forget that lands after the redeploy's initialiser launched can't delete the journal holding that initialiser's exit code. An initialiser a live or pending parent has registered again is skipped outright. One whose generation the runtime couldn't report, or that an adopted instance ran before a restart, is a launch without an adoption record, which the next start forgets. The process runtime's `prepare` starts again from nothing if a forget removed the retired generation while it waited for the identity's locks, so a redeploy can't fail on a journal that vanished under it.
- Runtime command records flush only what a crash could lose (#2628). Every runc mutation (`ip`, `nft`, `sysctl`, `runc kill`, `runc delete`) is an owned command with a published directory in its generation's `mutations/commands`, and each one prunes the finished ones before it. The prune renames a finished command into `retired-commands` and deletes it with no flush: a crash that undoes the rename brings back a finished command, which is what the collection held before the prune, can't start again (IDs are never reused and `start` wants `Prepared`), and is pruned by the next command, whose publication flushes the collection anyway. `IntentClaim::forget` flushes `records` once, after renaming the retired generation to `.preparing-forgotten-<generation>`, and deletes that tree unflushed; each forget first deletes any such tree a crash left behind, and the inventory skips `.preparing-` names meanwhile. On Btrfs each of the dropped flushes was a full transaction commit, because the directory had just lost a subdirectory. Commands that only read (`runc state`, `nft -a list chain`, `nft -j list ruleset`) don't get a record at all: `RuntimeCommandExecutor::query` runs them as plain children of Bun under the generation's mutex, with an owned command's environment and output bound, admitted as a mutation would be and only after every earlier mutation has retired. A read Bun's crash cuts short has nothing to retire. The process runtime's `forget_retired` keeps its flush of the owners' directory, because the router deletes its route file durably right after, and drops only the flush of its garbage directory.
- Network setup runs five owned commands, not nineteen (#2621). Each owned command costs a fresh exec of Bun as its owner and about a dozen fsyncs, so rootful runc setup batches what it can: one `ip -batch` on the host (`netns add`, the veth pair with its peer made inside the namespace as `eth0`, the host end's address, link and `/32` route), one `ip -n rb-<id> -batch` inside the namespace (address, links, gateway and default routes), one `ip netns exec … sysctl -w` with both namespace sysctls, one nft invocation and `sysctl -w net.ipv4.ip_forward=1`. The batch file is a `tempfile` (O_EXCL, 0600) in the node's own `.ip-batch` directory beside its runc bundles (0700, refused if other users can open it), never fsynced, and lives until the command retires; commands never run again after a crash, so it needn't outlive the call, and Bun deletes the directory at startup, before recovery, so a file a killed Bun left doesn't stay. `ip -batch` stops at its first failing line, so a failure or a crash inside a batch leaves a prefix applied, which is a subset of the resources a prefix of single commands left: the namespace, the veth pair and what's attached to them. Teardown is one `ip -force -batch` (`link del <veth>`, `netns del rb-<id>`), which deletes both by name whatever ran, runs the second line when the first finds nothing, and is then checked: the namespace by its path, and the veth by `ip link show dev` through the executor's `query`, where only "does not exist" counts as gone (`/sys/class/net` shows the namespace that mounted sysfs, not Bun's, so it proved nothing under `unshare --net`). The same `ip` check (`netns::link_presence`) backs the refusals before an owned create and in cleanup, where a veth would conflict: only "does not exist" lets them go on, and an answer that proves nothing refuses like a link that's there. The nft invocation is one transaction (`add table`, both chains, `flush` and rewrite of each chain's single rule, `add map`), applied whole or not at all and idempotent without reading the chains first; it changes only node-wide state that is never retired. A port publication is the earlier element's deletion (which must retire first) and then that transaction plus `add element`. App network sysctls (#1122) still run one `sysctl -w` each.
- What the batching bought in time (#925, measured 20 December 2026). Before it, a runc deploy ran about forty `ip`, `nft` and `sysctl` calls, each under its own owner, at 0.5 to 1 s a step on a saturated host. A timing test called `setup_container_network_with_commands` and then `add_port_mapping_with_commands` through a real `ClaimedCommandExecutor` (a fresh owner exec of the debug `bun` per owned command), in the shared arm64 Lima VM on the Mac Studio, pinned with `taskset`, at the commit before the batching (`075f21dff^`, 19 owned setup commands plus 2 for the port) and at the 0.4.1 train (`50217c142`, 5 plus 2). Medians, setup plus the port, before → after: 2 CPUs idle 633 → 187 ms; 2 CPUs with six spinners 1,538 → 496 ms; 1 CPU idle 774 → 213 ms; 1 CPU with six spinners 3,750 → 1,479 ms (15 runs each on 2 CPUs, 9 on 1). Teardown took 65 to 476 ms both before and after. An owned command costs the same before and after (about 70 ms each with 2 CPUs and six spinners), so the time fell with the count, about threefold. What's left is seven owned commands of different programs; folding the namespace `sysctl -w` into the namespace batch as a `netns exec` line, or leaving out setup's nft transaction when a port publication repeats it, would save one each. The cost of each owner (a fresh exec of Bun and its record flushes) is #2621's.

### 7.4 Process Workload Binary Missing

**What happens:** The binary specified in `exec` does not exist at the declared path, or has been removed since the allowlist was configured.

**Detection:** Bun checks binary existence during the `Preparing` phase (step 3 of 5.2).

**Impact:** The workload transitions to `Failed`. An event is emitted with a clear error message: `"binary not found: /usr/local/bin/node_exporter"`.

**Recovery:** The operator installs the binary on the node and re-deploys, or removes the workload from the cluster configuration.

### 7.5 Health Check Endpoint Unreachable

**What happens:** The workload's health check endpoint does not respond, returns errors, or times out.

**Detection:** HealthChecker's `threshold_unhealthy` consecutive failure counter.

**Impact:** After `threshold_unhealthy` failures (default 3), the workload is marked `Unhealthy` and removed from the Onion service map. It stops receiving new traffic. If it goes on failing for `restart_after` (default 60 s) and the restart policy permits, Bun restarts the workload; if it passes again first, it returns to the service map with no restart (#634).

**Recovery:** Automatic. If the workload recovers (returns healthy responses), it is re-added to the service map after `threshold_healthy` consecutive passes (default 1).

### 7.6 Self-Upgrade Failure

**What happens:** The new binary fails to start after the upgrade exec.

**Detection:** The new Bun exits within 30 seconds (`boot_grace_secs`), or fails to rejoin gossip within 60 seconds (`gossip_rejoin_secs`). Rejoining needs a direct acknowledgement from a peer, unless gossip showed the node no live peer when its upgrade started: the marker records that before the swap, and such a node may show it leads its own council instead ([#2607](https://github.com/reliaburger/reliaburger/issues/2607)). Both clocks start once the new Bun can answer `/v1/version`, that is once its own binary hash is ready, and no later than one rejoin period after its upgrade task starts ([#771](https://github.com/reliaburger/reliaburger/issues/771)). Bun starts that hash at boot on a detached thread, not Tokio's blocking pool, because dropping the runtime waits for blocking-pool tasks: a start-up error exits at once rather than after the hash of a large binary finishes ([#816](https://github.com/reliaburger/reliaburger/issues/816)).

**Impact:** This node is temporarily unable to accept new work. Running containers are unaffected: they don't depend on Bun's process.

**Recovery:** Automatic rollback. Bun reverts the symlink to the previous version, execs the old binary, and reports the failure to the leader. The leader pauses the cluster-wide upgrade. The operator can fix the issue and resume, or roll back the entire cluster.

### 7.7 Gossip Partition

**What happens:** This node loses connectivity to the gossip mesh.

**Detection:** Mustard detects the absence of heartbeats from peers. The leader's aggregator marks the node's reports stale.

**Impact:**

- The node continues running its workloads normally.
- The cluster stops routing new traffic to this node's workloads (the service map on other nodes is updated by their own Bun agents from the leader's endpoint catalogue, not by this node).
- The node cannot receive new scheduling decisions.
- If the node was a council member, it may fall behind on Raft.

**Recovery:** When connectivity is restored, Mustard's gossip protocol converges within seconds. The node's reports to the leader resume. The node reconciles its state and resumes normal operation.

### 7.8 OOM Kill of a Workload

**What happens:** A workload exceeds its `memory.max` cgroup limit and the kernel's OOM killer terminates it.

**Detection:** the workload process is killed by the kernel; Bun observes the exit through the ordinary supervision path. A dedicated `memory.events` inotify watch that would surface the `oom_kill` increment as a distinct event is **planned — not yet implemented** (see §5.4).

**Impact:** The workload process is killed immediately. The workload transitions to `Stopped`, then restarts per the restart policy with exponential backoff.

**Recovery:** Automatic restart with backoff. Once the `memory.events` watch lands, the OOM event will be logged with full memory state (current usage, limit, peak) and surfaced via `relish wtf`; today an OOM kill looks like any other unexpected exit.

### 7.9 Reusable Executor Fails to Start

**What happens:** A cold reusable executor (shared-runc or native host) fails while starting, before its helper connects: a runtime command misses its five-second bound on a loaded host, an I/O call fails, or the helper never connects. The job's command hasn't been sent anywhere yet.

**Detection:** `ReusablePool::start` returns an error; `ExecutorError::is_transient` separates runtime, I/O, helper and slot-availability (`Unavailable`) failures from refusals about the job itself. A runtime error is a refusal only when `GrillError::refuses_spec` says so (see §7.13).

**Impact:** None on the command, unless it happens twice (#759). The pool retires the failed executor and starts one fresh one in the same slot, within the command's deadline, so the command runs at most once. A second transient failure ends the attempt as `LaunchFailed`, which the task pool retries within `max_attempts` (§7.13); a refusal ends it as `Refused`. Either way the reason is the attempt's output.

**Recovery:** Automatic. An executor that doesn't positively retire is never replaced: its slot and reservation stay quarantined and the eviction loop keeps retrying, as for any retirement past its deadline.

### 7.10 Task-Array Sync on a Stuck Disk

**What happens:** A worker's disk stops answering (a hung device, a dead network filesystem) while the leader's once-a-second task-array sync is reading or writing the worker's control fence, grant fences, ledgers or launch markers. Each of those calls runs on a tokio blocking thread, and a blocked `read` can't be interrupted, not even by a signal.

**Detection:** The leader's per-tick deadline and its 3-second `NODE_SYNC_TIMEOUT`. It drops the call and marks the node failing.

**Impact:** One blocking thread, not one per retry (#770). Dropping the HTTP request drops the worker's handler, but the stuck call keeps running and holds the worker's single sync claim (`SyncClaim` in `task_array_node.rs`, one `OwnedSemaphorePermit` shared by the sync and every blocking call it starts). While the claim is held, later syncs fail at once with `SyncBusy`, answered as `503 Service Unavailable`, without touching the disk. Before this, each sync the leader gave up on left one more thread blocked on the disk, until the blocking pool filled and stalled unrelated work in Bun. The leader counts a busy answer as a failed sync, exactly like a timeout. After 30 seconds of failed syncs (the silence timeout) the node stops counting towards a run's eligible nodes (#2371) and its held chunks move elsewhere. Chunks already running on the worker carry on as long as their own disk writes do.

**Recovery:** Automatic. When the stuck call returns, the claim frees itself and the next sync runs normally.

### 7.11 Registry Rate-Limits a Burst of Cold Starts

**What happens:** Dozens of reusable executors cold-start together, and each one prepares its image twice: once in the pool, to resolve the command against the image config, and once in runc's create, to build the bundle. An anonymous registry such as `public.ecr.aws` answers `TOOMANYREQUESTS`.

**Detection:** The registry client retries four times with backoff, then the pull fails with `ImageError::ManifestPull` and the attempt with `SpawnFailed`, its reason in the task's output.

**Impact:** None for a digest-pinned image this node has already pulled and unpacked (#790). `ImageStore::pull_and_unpack` first resolves a pin from local storage: the raw index, platform manifest and config it verified on the first pull, kept under `metadata/sha256/{digest}` and re-hashed against the digest that names them on every read, plus a rootfs generation with its `.complete` marker. Then neither pull sends a request. Only the first pull of an image on a node, a tag reference, or a pin whose local metadata or rootfs is missing or fails verification asks the registry.

**Recovery:** Automatic for a warm pin. For a cold one, the task fails after the client's retries and the task pool retries the attempt as usual. Configure `[images] mirrors` to keep a public registry's rate limit out of the path.

### 7.12 A Consumer-Sync Turn Over the Turn Budget

**What happens:** A leader answer that changes a node's consumer view runs through the agent loop as a sequence of steps, one a turn (#505, #603): `candidate` reads the runtime's launch inventory and builds the view, `journal` records the answer and journals its first change, then `withdraw`, `prove_receipts` and `publish` after a recovery, then `activate` and `compact`. Each step takes at most one fsync'd discovery-journal write or one inventory read. The two steps that install a view (`journal` for a node that's already active, and `publish`) also write every service's kernel entry under the shared eBPF handle's lock, rebuild the routing table and reconcile the namespace firewall, whose runtime cgroup reads stop at the turn's 500 ms deadline. In the 0.2.0 fast soak two nodes took one such turn of about 1.9 s each in the same second (#890).

**Detection:** The turn histogram `bun_agent_loop_turn_seconds{branch="follow_up"}`, which the V02 soak checks against the 1 s budget, and the slow-turn log line. The line names the step, and from 0.2.0 it also lists what the turn's timed parts took: the journal write, the inventory read, the wait for the eBPF lock (job tasks, fault injection and traces hold it too), the view install and the firewall sync. Parts can nest, so the lock wait also counts inside the install or the sync:

```
bun: agent loop turn took 1902 ms in follow_up (consumer_sync/journal): journal write 1400 ms, kernel lock wait 3 ms, view install 6 ms, firewall sync 480 ms
```

The 0.2.0 candidate soaks that carried the line named the journal write: 1,574 of a 1,575 ms `consumer_sync/journal` turn after a restart, and up to 6 s on a node whose disk the jobs tier throttles. So from 0.2.1 a step waits for its write only until the turn's 500 ms runtime budget runs out. A write still going then carries on in a task, the step's remainder (`consumer_sync/install`, or `consumer_sync/landed` when there is nothing to install) waits for it, and the loop serves other turns meanwhile. Such a write leaves its own line when it lands:

```
bun: a discovery journal write took 1574 ms; the agent loop went on meanwhile
```

**Impact:** Status, commands and deploy steps on that node no longer wait for a slow consumer write. A command that itself journals something waits for the write in flight first, as it would for its own. The view stays correct: the steps keep their order, the kernel sees a view only after the write that records it has landed, and readers meanwhile see the journal as it is on disk, plus the view under way for `own_view_names`. A write that fails off the loop fences discovery as an inline failure does (`discovery:journal` degraded, reopened on the next tick) and the leader hears the error.

**Recovery:** Automatic. The view's size isn't the cost: a thousand services, first published and then with every backend moved, use less than half the turn budget's worth of CPU in each turn (`a_large_consumer_view_change_takes_each_turn_well_within_the_budget`, which counts CPU time rather than wall clock so a busy machine can't fail it, #1140; a build instrumented for coverage gets the whole budget, #2955), and the soak runs a handful. Consumer steps, health probes and workload starts leave a write in flight, and from 0.2.3 so do deploys, restarts, releases, retirements and receipt confirmations (#1263, #1340, below). From 0.2.4 so do a rolling deploy's registration of its replacements, a consumer republication finished inline, and discovery recovery on the health tick (#1336). Only startup adoption, before the loop starts, still waits for a write inline.

**Health probes.** A probe result that changes an instance's health publishes it, and publishing journals discovery too. From 0.2.1 a probe that finds another write in flight publishes nothing and leaves it to the next probe, since journalling would wait for that write (#1100). From 0.2.2 a probe also waits for its own write only until the turn's 500 ms runtime budget runs out. The 0.2.1 candidate 9 jobs final had a host disk stall hold one `deploy_op (health_probe_result)` turn for 3,950 ms, all of it the probe's own journal write (#1255). A write still going then carries on off the loop. `service_map`, the kernel and readers keep the old health, and the instance doesn't restart, until the write lands. The loop's turn for the landing (`deploy_op (health_probe_result/landed)`) installs the publication and, for a withdrawal, restarts the instance as the probe would have. A write that fails fences discovery and installs nothing. When someone else's write settles the probe's write inline, that caller doesn't install it: `service_map` still differs from the instance's health, so the next probe journals and installs it. A write in flight doesn't change what other readers need from the journal. The probe changes one backend's health flag, and the only services it can add are ones the kernel has never seen, since every kernel publication journals the whole service map first (`a_health_probe_publication_leaves_its_own_slow_journal_write_in_flight`, `a_health_probe_write_that_fails_off_the_turn_installs_nothing_and_restarts_nothing`).

**Workload starts.** Before a workload that publishes an address starts, `apply_network_pre_start` journals its network reference. From 0.2.2 that write also waits only until the turn's runtime budget runs out, and a start that finds another write in flight doesn't wait for it. The 0.2.1 candidate 9 jobs final had a slow host disk hold one `deploy_op (apply_network_pre_start)` turn for 2,493 ms (#1266). The workload still never starts before its reference is on disk: while the write is in flight the op answers `StillRunning`, the instance stays as it is (not `Failed`), and the deploy worker asks again every 100 ms (`retry_while_still_running`). A restart does the same from its Create–Start turn, with a step that hands the Create result back after 100 ms. The next ask finds the journal holding exactly that reference and goes on without writing it again. The landing turn is named `deploy_op (apply_network_pre_start/landed)` and runs nothing else. A retirement that comes while the write is in flight answers `StillRunning` rather than read the journal before the write as not recording the hold. A write that fails fences discovery; the hold isn't handed back, and the next ask reopens the journal and records the reference again. The start's turn line names its parts: `journal write`, `egress owners write` and `kernel lock wait`. In 0.2.2 the egress owners checkpoint (`persist_egress_owners`, Linux with eBPF) was still written inline; 0.2.3 leaves it in flight too (#1263, below) (`a_workload_start_leaves_its_slow_network_reference_write_in_flight`, `a_workload_start_whose_reference_write_fails_off_the_turn_records_it_again`, `a_deploy_completes_when_its_network_reference_write_outlasts_the_turn`, `a_restart_waits_for_its_slow_network_reference_write_instead_of_refusing`).

**Every other writer.** The 0.2.2 candidate 4 V02 fast tier failed its settle check on one turn. A 5 s host disk stall hit all three VMs at once, and node 1 was in a restart: `agent loop turn took 5555 ms in restart_step: journal write 9 ms, egress owners write 5513 ms` (#1263). The other two nodes logged their discovery journal writes of about 5 s from off the loop and stayed in budget. So from 0.2.3 every writer the loop runs gets the same treatment as a workload start: its write waits only until the turn's 500 ms runtime budget runs out, a write already in flight isn't waited for at all inside a turn, and a write still going carries on off the loop while its writer answers `StillRunning` (or, for a restart, puts a step on its task set that looks again after 100 ms). The next ask finds what the write recorded and goes on without writing it again. Outside a turn (startup adoption, recovery, and tests that drive a handler directly) nothing else is waiting, so a write in flight is waited out, and a writer's own write gets the usual 10 s patience.

| Writer | Writes | While its write is in flight | The next ask |
|---|---|---|---|
| Deploy: service registration (`register_service_app`, `restore_stopped_routing`) | the service with no backends | `service_map` goes back to how it was | registers again and finds the entry journalled |
| Deploy: a fresh replica (`finish_fresh_instance`) | the replica's backend, before anything else about the start | the replica stays `Starting`, out of `service_map`, with no log forwarder and no adoption record | finds the backend journalled, then does the bookkeeping |
| Deploy: a rolling replacement (`publish_new_backend`) | the replacement's backend | nothing published | finds it journalled and publishes |
| Restart: the replacement's backend | as above | `Starting`, out of `service_map`; a `Publish` step comes back after 100 ms | finds it journalled and publishes |
| Release (`release_network_reference`) | the release permission, then forgetting it | the runtime keeps the address until the permission lands | a forgotten permission reads as unrecorded: hand the address back again (idempotent) and finish |
| Service retirement (`retire_discovery_service`) | `Withdrawn`, then removing the allocation | the allocation stays in the journal | skips `Withdrawn` once it's on disk; after the removal, `retired_discovery_services` says it went |
| Egress owners (`checkpoint_egress_owner`, Linux with eBPF) | one owner's binding: `Owned` before a start, its sidecars' cgroups before their entries are written (#2693), `Retired` on retirement, removed once forgotten | an `Owned` binding stays out of `egress_bindings`; a `Retired` one goes in at once, because the kernel no longer enforces it | finds the binding recorded (a start goes straight to the kernel programming) |
| Consumer receipt confirmation (`confirm_waiting_receipts`, #1340) | forgetting every receipt the leader acknowledged, in one write | the receipt stays on disk and in the answers to the leader, which acknowledges it again; the command's reply waits | nothing to ask: the landing turn answers each acknowledgement |
| Deploy: a rollout's registration (`finalise_rolling_deploy`, #1336) | the service registered afresh with only the replacements' backends, before anything else about the finalisation | nothing changes: the old instances' bookkeeping, the replacements' supervisor entries and `service_map` all wait | finds the service journalled, then does the bookkeeping and publishes |
| A consumer republication finished inline (`refresh_consumer_view`, from a cluster node's service retirement, #1336) | each step's consumer ownership | the rest of the synchronisation goes to the loop's consumer-sync turns; the retirement answers `StillRunning` | finds the view settled, or synchronises again to hear why it failed |
| Discovery recovery on the health tick (`finish_discovery_recovery`, #1336) | each service's adopted backends | the adopted instances keep their state and stay out of `service_map` | skips backends already published and finds the rest journalled |

The landing turns run nothing and are named after the writer: `deploy_op (finish_fresh_instance/landed)`, `deploy_op (finalise_rolling_deploy/landed)`, `health_tick (discovery_recovery/landed)`, `deploy_op (register_service_app/landed)`, `deploy_op (restore_stopped_routing/landed)`, `deploy_op (publish_new_backend/landed)`, `restart_step (restart_step/landed)`, `follow_up (discovery_release/landed)` and `follow_up (service_retirement/landed)`. A receipt confirmation's landing turn, `follow_up (consumer_receipt/landed)`, answers the acknowledgements it forgot and nothing else. An egress owners write has no `select!` branch: its writer's next ask, or the next health tick, collects it once it's finished, and logs `bun: an egress owners write took N ms; the agent loop went on meanwhile`.

None of this changes the ordering #351 relies on. The discovery journal still records a publication before the kernel or `service_map` has it, since each deferred writer installs nothing until its write has landed and the next ask has found it journalled. A workload still never starts before its network reference and its egress owner are on disk: both answers keep the start pending. The kernel still never enforces an egress owner the checkpoint doesn't record, because the owned binding reaches `egress_bindings`, and the kernel programming that follows, only after the write lands. Retirement keeps its order too: `Retired` is durable before the adoption record goes, and the release permission is durable before the runtime releases the address. Readers of the journal meanwhile see the inventory before the write, which still lists everything the kernel holds. A write that fails off the turn fences its store exactly as an inline failure does: `discovery:journal` degraded and reopened on the next tick, or `egress_store_uncertain` until a restart recovers the checkpoint.

**A rollout's registration.** 0.2.3 left one writer inline. The issue named it after `register_rolling_instance`, but that op writes only the replacement's adoption record; the discovery write came in `finalise_rolling_deploy`, the op a rolling or blue-green deploy sends once every old instance has retired. It retired the old instances' bookkeeping, put the replacements in the supervisor, registered the service afresh in `service_map` with only their backends, and only then journalled it, inline, so a write left in flight would have let readers route to backends the journal didn't record yet. From 0.2.4 (#1336) the op builds that rolled-out service map first (`rolled_out_services`, on a copy) and journals it within the turn's deadline before it changes anything. While the write is in flight it answers `StillRunning` with nothing changed, and the worker asks again every 100 ms. The ask that finds the service recorded does the bookkeeping and installs exactly the map the journal records: the bookkeeping changes only this service's entry, which the rolled-out map replaces whole. A registration the allocation refuses journals nothing and fails after the old bookkeeping, keeping the local reservation, as before. The old instances are `Stopping` and out of health checks from `begin_retire`, so the wait can't revive them, and #1355's wait for remote withdrawal happens before the stop, on the worker, untouched (`a_rolling_registration_leaves_its_slow_journal_write_in_flight`, `a_rolling_registration_whose_write_fails_off_the_turn_installs_nothing`, `a_rolling_deploy_completes_when_its_journal_writes_outlast_the_turn`).

**A republication finished inline.** A service retirement on a cluster node republishes the consumer view before it retires the allocation (`refresh_consumer_view`), and needs the view settled. It ran the synchronisation's steps back to back, and each step began by waiting for the previous step's write: one retirement turn took every write the view needed, 4.8 s in the scenario with three 1.6 s writes. The steps now stop at a write in flight inside a turn. The rest of the synchronisation is handed to the loop as a local republication, which its consumer-sync turns take once the write has landed, and the retirement answers `StillRunning`. A synchronisation that then fails marks the view stale again, so the retirement's next ask synchronises inline once more and hears why. A step itself no longer waits for anything: every driver settles first (outside a turn) or stops (inside one) (`a_service_retirement_leaves_its_republication_write_in_flight`).

**Discovery recovery.** Adoption runs `finish_discovery_recovery` before the loop and waits out its writes. On a cluster node with startup retirements, the health tick runs it again once the last retirement has gone, and there it waited for any write in flight and for its own. Now it answers `StillRunning` for a write in flight, journals each service's adopted backends within the turn's deadline, and changes an adopted instance's address and state only once its backend is recorded. A later pass leaves alone a backend already in `service_map`, so it neither rewrites it nor sets back a health a probe has changed since (`startup_discovery_recovery_waits_for_no_write_in_flight`, `startup_discovery_recovery_leaves_its_slow_journal_write_in_flight`). Adoption's whole-inventory egress checkpoint and the journal writes inside `recover_discovery` run before the loop and still wait.

**Consumer receipt confirmations.** Once the leader has acknowledged a receipt, the placement poll sends `ConfirmConsumerReceipt` and the node forgets the receipt. Until 0.2.3 that command settled any write in flight and then journalled inline, with no deadline. 0.2.2's gate saw it four times during host disk stalls, for 1.4 to 3.6 s a turn (`agent loop turn took 2842 ms in command (confirm_consumer_receipt): journal write 2842 ms`, #1340). The order the receipt relies on hasn't changed: a receipt is forgotten only after the leader's exact acknowledgement, only if it is locally proven (`Ready`), and only against the ownership as it is on disk, after any write in flight. What changed is where the waiting happens. An acknowledgement that finds a write in flight inside a turn waits in `receipt_confirmations`, and the loop's `follow_up (consumer_receipt/confirm)` branch takes every waiting one in a single write once the journal is free. That write waits only until the turn's deadline; one still going carries on off the loop, and its landing turn answers. The reply means what it always did: `Ok` once the receipt is gone from disk (or was already gone), an error for an unproven receipt or a failed write. Until the write lands the receipt is still on disk and still in the node's answers, so the leader acknowledges it again, exactly as after a crash; the poll's 1 s wait for the reply just times out meanwhile (`status_answers_while_a_receipt_confirmation_journals_to_a_stalled_disk`, `a_receipt_confirmation_leaves_its_slow_journal_write_in_flight`, `a_receipt_confirmation_waits_off_the_loop_for_a_write_already_in_flight`, `a_receipt_confirmation_whose_write_fails_off_the_turn_keeps_the_receipt`, `a_receipt_without_local_withdrawal_proof_is_refused`).

**An upgrade's commit.** Not a discovery writer, but the same treatment. After a self-upgrade the new binary's boot task sends `UpgradeVerify`, and the commit it triggers appends the upgrade history, prunes old Bun binaries (about 100 MB each) and removes the upgrade marker. Until 0.2.3 that ran inline with `std::fs`; 0.2.3 candidate 1's V02 fast tier saw `agent loop turn took 2260 ms in command (upgrade_verify)` (#1381). From 0.2.4 `commit_verified_upgrade` runs `UpgradeManager::commit` on a blocking thread and waits for it only until the turn's deadline. A commit still going lands in a `follow_up` turn, which answers the verification; nothing else waits for it, since the boot task ignores the answer and the orchestrator reads `upgrade_in_flight` from the marker. The order inside the commit holds: the history entry is fsync'd before anything else, retention GC runs next, and the marker goes last. While the marker is on disk, `prepare` and `prepare_rollback` refuse any other upgrade, so GC never races a newly staged binary (`status_answers_while_an_upgrade_verification_commits_to_a_stalled_disk`, `an_upgrade_verification_leaves_its_slow_commit_in_flight`, `an_upgrade_verification_commits_within_its_turn_on_a_healthy_disk`, `an_upgrade_commit_prunes_old_binaries_off_the_loop_and_refuses_the_next_upgrade_meanwhile`). The healthy-disk scenario gives its turn a 30 s deadline rather than racing the real fsyncs against the 500 ms one, a race a loaded CI runner under coverage lost (#3177): what it pins is what a turn does when the commit lands before its deadline, and the stalled scenarios pin what it does when it doesn't. A failed verification still writes `RevertPending` inline, then exits.

The scenarios count work rather than timing turns against the host's disk (#508, #939): each stalls one writer's persist for 1.6 s and checks that the write is still in flight when the turn has ended, which it can't be if the turn waited for it, that the next ask before the landing writes nothing, and that the ask after it finishes without writing again (`a_restart_publication_leaves_its_slow_journal_write_in_flight`, `a_fresh_start_publication_leaves_its_slow_journal_write_in_flight`, `a_service_registration_leaves_its_slow_journal_write_in_flight`, `a_rolling_replacement_publication_leaves_its_slow_journal_write_in_flight`, `a_network_reference_release_leaves_its_slow_journal_writes_in_flight`, `a_service_retirement_leaves_its_slow_journal_writes_in_flight`, `an_egress_owners_checkpoint_leaves_its_slow_write_in_flight`, `an_egress_owners_write_that_fails_off_the_turn_fences_egress`). Three run the whole loop with a 5 s stall and require a status queued once the stalled write has begun to be answered within 4 s, which a turn waiting for that write can't do (`status_answers_while_a_deploy_journals_to_a_stalled_disk`, `status_answers_while_a_restart_journals_to_a_stalled_disk`, `status_answers_while_a_stop_journals_to_a_stalled_disk`). The egress scenarios drive the checkpoint directly, since its callers only build on Linux with eBPF.

### 7.13 Task Attempt Fails to Launch

**What happens:** A task attempt fails before its command is authorised to run: an image pull fails (a registry answering 503 during a Pickle leader change, a rate limit, a reset connection), a runc call or network setup fails, the disk fills while unpacking or preparing capture, or a reusable slot's previous executor hasn't retired. The command never ran. Or the spec can't run here at all: an image reference that doesn't parse, an image whose config is invalid, a missing or unusable executable, a runtime or network policy the node can't provide, revoked namespace credentials.

**Detection:** The fresh path classifies its typed launch error (`LaunchError::outcome` in `src/bun/task_runtime.rs`); the reusable pools use `ExecutorError::is_transient`, and `helper_spawn_outcome` for the helper's `exec` errno. `GrillError::refuses_spec` is the one place that decides a runtime error is the spec's fault: `ImagePull` with `InvalidReference` or `InvalidConfig`, and any `LaunchRefused` (a missing or unexecutable binary, no command, or an image under `--runtime process`; #881, #905, #914). Errors that could be either (runc, disk, network setup) count as transient, because the command provably didn't run and the retry is bounded.

**Impact:** A transient failure is `AttemptOutcome::LaunchFailed`: the task pool retries it with the ordinary backoff, under cancellation, counted against `max_attempts` and as a `launch` retry cause. A singleton without `replay_unknown` retries it too, since nothing ran. A permanent one is `AttemptOutcome::Refused` and fails the task at once. The reason is the attempt's output, kept for a failed task, and Bun logs `batch B task I attempt A/M: …` on stderr, at most 20 lines per run per minute plus a count of the rest (#889).

**Recovery:** Automatic for transient failures, within the attempt budget. A refusal needs the spec fixed and the job resubmitted.

### 7.14 A Worker Blocked in File I/O Leaves Timers Undriven

**What happens:** Some task makes a synchronous file call on a tokio worker, and the disk is slow to answer: typically the last `close()` of a file that was unlinked while open, which frees the inode and waits for the ext4 journal (`ext4_orphan_del`). Tokio drives its timers only from a parked worker that holds the driver. If the blocked worker was that one and the others sleep on their condition variables, no timer in Bun fires until the call returns. In 0.3.4's jobs final this held a `consumer_sync/activate` turn for 1,073 ms against its 500 ms deadline: the deadline's timer fired 570 ms late, as the journal commit cleared (#2565, after #1857 and #1871).

**Detection:** The slow-turn line, and the loop watchdog's thread snapshot (`src/bun/loop_watchdog.rs`, #1707): no thread in `epoll_pwait`, and a runtime worker (`tokio-rt-worker`) in `D` in a file syscall. Bun names its blocking-pool threads `tokio-blocking` (`src/bun/runtime_threads.rs`, #2726). Tokio starts a worker by queueing its start task on the blocking pool, where any idle pool thread may take it, so Bun's runtime build waits for every worker's first park before it hands the runtime over: the threads named for workers are then the ones that took the workers' start tasks (#2771). One of those `tokio-blocking` threads in `fsync` is a `spawn_blocking` closure doing its job, not this failure; before that, tokio gave both kinds the same name, and a correct `spawn_blocking` fsync of a command collection's `retired-commands` directory was read as a blocked worker. For a thread in `D` whose syscall takes a descriptor (`read`, `close`, `fsync` and the rest of `FD_SYSCALLS`), the snapshot reads `/proc/self/task/<tid>/fd/<fd>` and prints the file, ` (deleted)` mark included. A thread blocked inside `close()` has already given its descriptor up and prints `not open: a close has already released it`; its kernel stack says why it waits.

**Impact:** Every deadline-bounded await in the process overruns by however long the call blocks, so #1707's hand-off at the turn deadline can't hold its bound.

**Prevention:** No file call blocks a worker. `src/blocking_rule.rs` flags, in async code: every `std::fs` call and blocking helper (#1857, #1860); a synchronous read on a held handle (`.read(buf)`, `.read_to_end`, `.read_exact`, `.read_line`, `std::io::copy`) in a file that imports `std::io::Read`, `BufRead` or `FileExt`; opening a `tokio::fs::File`, whose close runs wherever it's dropped; and owning a `std::fs::File` where the type says so: a by-value parameter of an async function, a trait's default `async fn` or an `async` closure (unless the body moves it into a closure handed off the runtime), a typed `let`, or a closure handed to the blocking pool that returns one, by its declared return type or because its last expression opens it. Async code opens through `crate::off_runtime_drop` (`open`, `create`, `open_with`, `from_std`), whose `DropOffRuntime<T>` drops its value on the blocking pool when dropped inside a runtime. Values that hold a file and come back from the blocking pool are wrapped by hand, since the rule has no types: the task-array result indexes that compaction and cleanup replace or forget, a ledger writer's returned ledger, and the snapshot export's spool file. A deliberate exception carries `// BLOCKING-OK: <why>`; the upgrade candidate's handle is one, because it must be closed before the candidate is executed. `a_close_stalled_on_another_task_does_not_hold_a_consumer_turn_past_its_deadline` (loop harness) drops a handle whose close takes 1.5 s from a timer-woken sibling task during a stalled consumer write, and every turn still ends at its deadline.

### 7.15 A Slow stderr Holds a Worker

**What happens:** Bun writes its diagnostics to stderr, and the odd line to stdout. Those are whatever the supervisor connected: a pipe to the journal, a file, a terminal. When that stream is slow (a file on a busy disk, a journal that's behind, a pipe nobody reads), each `write(2)` waits, and `eprintln!` waits with it on the thread that called it. In Bun that's usually a tokio worker, so the line holds the worker, the tasks queued on it and, if it was driving the timers, every deadline in the process, as in §7.14. stderr is unbuffered, so one line is several writes. Profiling #1412's hollow fleet on a loaded Mac Studio, with stderr redirected to a file, found each line blocking a worker for tens of milliseconds and whole-process stalls of up to 5 s (#2592).

**Detection:** Slow turns or late timers with no slow await to explain them, and worker threads in `write` on fd 2 or 1 in `sample` or the watchdog's snapshot.

**Impact:** The same as §7.14: deadline-bounded awaits overrun by however long the write blocks. A pipe nobody reads blocks for good.

**Prevention:** Bun's code prints through `crate::diag!` (stderr) and `crate::diag_stdout!` (stdout) in `src/diag.rs`. Once `bun` calls `diag::start()`, just before it builds the runtime, a line is formatted where it's printed and queued on a bounded channel (`QUEUE_LINES`, 8,192 lines) for one writer thread, which writes it. A full queue drops the line rather than wait, and counts it; the writer prints `bun: N diagnostic line(s) dropped here: the output stream was too slow` where the lines are missing. `bun` flushes the queue before `main` returns, before `execv` into an upgrade and in `diag::exit`, which replaces `std::process::exit`, each waiting at most `FLUSH_PATIENCE` (2 s). A panic flushes too, then prints its message directly as before. Before `start`, in `relish`, in the tests and in Bun's pre-runtime helper commands, and in a child forked without an exec, the macros are plain `eprintln!` and `println!`. `src/blocking_rule.rs` flags `eprintln!`, `eprint!`, `println!` and `print!` in async code, and in synchronous crate functions async code calls, everywhere outside `src/relish/`, `src/bin/relish.rs` and `src/bin/testapp.rs`. `diagnostics_to_a_stalled_stream_do_not_hold_a_consumer_turn_past_its_deadline` (loop harness) prints from a timer-woken sibling to a stream whose writes take 1.5 s during a stalled consumer write, and every turn still ends at its deadline. `printing_to_a_stderr_nobody_reads_holds_the_runtime_but_diag_does_not` (`src/diag.rs`) runs a one-worker runtime with a real pipe nobody reads as stderr: with `eprintln!` a 100 ms sleep never ends, with `diag!` it ends on time.

### 7.16 Bun's Own Code Paged Out Under Memory Pressure

**What happens:** Bun's machine code is a file mapping of its executable. The kernel reads each page in the first time it runs and, on a node short of memory, may evict it again, since it can always read it back. On a 2 GiB node with no swap that had just taken a failed node's singletons, Bun's file-backed memory fell from about 80 MiB to 45 MiB over four minutes. Both runtime workers then faulted on instruction fetches (`el0_ia` → `filemap_fault`, "not in a syscall"), each waiting for a page of Bun's code to come back from a disk queued behind journal commits. With no worker parked on the driver, no timer fired, and a turn bounded by `timeout_at(turn_deadline)` overran its 500 ms deadline by 270 to 560 ms (#2726, fast soak passes 6 and 7 of the 0.4.0 train). No syscall blocked, so `src/blocking_rule.rs` can't catch this.

**Detection:** The watchdog's snapshot. A worker in `D` with `wchan=folio_wait_bit_common`, `syscall=not in a syscall` and `filemap_fault` in its kernel stack is waiting for a page of code. Each thread line carries `majflt=N`, the thread's major faults so far, and the block opens with `/proc/pressure/memory` and `/proc/pressure/io` (`pressure memory: some avg10=… ; full …`), so the snapshot says in so many words that memory was short and the disk slow. The soak's inventories record `bun_rss_file_kb` falling.

**Impact:** As §7.14: every deadline in the process is late by however long the fault waits.

**Prevention:** At startup, before it builds the runtime, Bun starts a thread named `bun-code-lock` that locks its executable's code (`r-xp`) and read-only data (`r--p`) mappings, and the `r-xp` mappings of every other file mapped (the shared libraries: libc, libm, libgcc_s, the loader), all found in `/proc/self/maps`, with plain `mlock2(…, 0)` (`src/bun/resident_code.rs`). That reads every page in at once and keeps it, so no page of code is ever read from the disk after startup. The cost is the whole of those mappings, 122.7 MiB measured for an aarch64 release Bun on Ubuntu 24.04 (12 December 2026): its one `r-x` LOAD segment is 116.6 MiB (`.text` 87.8, `.rodata` 7.2, `.eh_frame` 9.5, `.gcc_except_table` 6.0, `.rela.dyn` 4.8, `.eh_frame_hdr` 1.2), its `r--p` RELRO 3.7 MiB, and the libraries' code 2.4 MiB (libc 1.6, libm 0.5, the loader 0.15, libgcc_s 0.12). That is about 38 MiB more than the 85 MiB the on-fault lock held at steady state. The thread keeps that read off the startup path; if it can't be spawned, the lock runs inline. The first version (#2732) used `MLOCK_ONFAULT`, which locks a page only once it has run, about 85 MiB at steady state. The 0.3.6 gate's jobs final showed what that leaves: 33 minutes after a restart, the first catalogue pulse of the new process ran code it had never run, and a runtime worker sat in `filemap_fault` → `ext4_read_bh` reading a page of Bun's executable from a disk saturated with fsyncs, so the turn's timer fired 274 ms late. Writable data, the heap and stacks aren't locked; anonymous memory can't be paged out on a node without swap anyway. Bun logs `bun: keeping its code resident: N mapping(s), M MiB, all read in and locked` once. Locking needs `CAP_IPC_LOCK` or enough `RLIMIT_MEMLOCK`; Bun runs as root with the full capability set in both its units (the quickstart's in `src/relish/quickstart/provision.rs` and the appliance's `reliaburger.service`), so `RLIMIT_MEMLOCK` doesn't apply and neither unit sets `LimitMEMLOCK=`. Run without the capability, the lock fails, Bun logs one warning and runs on with its code pageable. The lock pins memory the kernel can't reclaim, so `[node] lock_code_in_memory = false` turns it off (#2757; default true). `main` reads that one flag with `resident_code::wanted_by` before the runtime starts, falling back to on for a missing or unparseable config (which `run_agent` then refuses), and `resident_code::decide` never calls the lock when it's off; Bun logs `bun: not locking its code in memory: …` once instead. Locks aren't inherited across `fork` and end at `exec`, so owners, helpers and an upgrade's new binary start unlocked; the new Bun locks its own code. `every_page_of_the_code_is_locked_from_the_start` (`make test-linux`, as root) locks the test binary's code and expects its text mapping's and libc's `/proc/self/smaps` blocks to show `Rss:` equal to `Size:` (every page resident), `Locked:` equal to `Pss:` (every resident page locked; smaps reports `Locked:` proportionally, like `Pss:`, so a page shared with another process counts in part) and `lo` in `VmFlags`; the maps parser and the mapping selection have portable tests. The loop watchdog's stack lines keep the bottom three kernel frames as well as the top twelve, so a fault shows `el0_ia` (an instruction fetch) or `el0_da` (data) instead of `... 13 more`.

**A lock that compaction undoes (#3012):** the 0.4.0 gate's candidate 3 stalled the same way ten minutes after the lock had run, and the faults were inside Bun's locked text mapping, with `lo` still in its `VmFlags`. A throwaway Ubuntu 26.04 VM (kernel 7.0, 2 GiB, no swap) under a hog and page-cache churn reproduced it: Bun's text `Rss:` fell from 129,392 kB to 74,068 kB in 15 minutes with `vm.compact_unevictable_allowed = 1`, the kernel's default, and stayed flat with 0. ext4 caches the executable in large folios (64 KiB to 1 MiB); compaction isolates locked folios when that setting is 1, splits those it can't migrate whole, and the split unmaps the pieces with `TTU_IGNORE_MLOCK`, so they become reclaimable (`unevictable_pgs_stranded` rose). The fix is the setting: the appliance ships `/usr/lib/sysctl.d/60-reliaburger-memory.conf` and the quickstart's provisioning writes the same file to `/etc/sysctl.d/`; servers set up over SSH are told to in `docs/linux-servers.md`, since setup doesn't change their kernel settings. After locking, Bun reads `/proc/sys/vm/compact_unevictable_allowed` and warns when it's 1 (`resident_code::compaction_warning`). A second gap: with the linker's 64 KiB segment alignment a 1 MiB folio can straddle a 2 MiB boundary of the mapping, and the kernel doesn't mark such a folio mlocked; in one run half the text pages weren't. `build.rs` links `bun` with `-z max-page-size=0x200000` on Linux, and the release smoke test (`scripts/release/elf_alignment.py`) refuses a `bun` whose `PT_LOAD` alignment is lower. `scripts/release/qualify-resident-code.sh` checks the whole thing: in a throwaway VM, Bun under 15 minutes of memory pressure, its locked file mappings sampled every 30 s with `resident_code.py`. It fails on any major fault in Bun's threads while it presses, or on a locked mapping more than 512 kB short: the kernel counts a large folio as locked only when all of it is mapped in the locked range, so a folio running past a mapping's end, or a RELRO folio partly replaced by copy-on-write, is never locked. Measured over 15 minutes in a 2 GiB VM: the candidate at 1 lost 56 MB and took 611 major faults; at 0, 0.5 to 1 MB and 1 to 18 (two runs); a 2 MiB-aligned build at 0, 32 to 180 kB (the last 40 pages of the `r-x` segment, the end of `.gcc_except_table`, which only unwinding reads, and two RELRO pages) and none, in two runs. `--expect-loss` checks the same pressure does unmap code with the setting at 1. It isn't part of `make test-linux`, which runs on the shared VM whose sysctls nobody may change.

---

## 8. Security Considerations

### 8.1 Attack Surface

| Surface | Risk | Mitigation |
|---------|------|------------|
| **Process workloads access host binaries** | Larger attack surface than containers (host filesystem access) | **Shipped:** binary allowlist in `node.toml` (deny-by-default) plus admission refusal of isolation a node can't honour. **Planned (not yet implemented):** restricted mount namespace, seccomp profile, `burger` unprivileged user — a process workload currently runs as an ordinary child of the Bun process with no namespace, seccomp, or user isolation |
| **Self-upgrade replaces the Bun binary** | A compromised upgrade could replace the orchestrator | Dual-signature verification (embedded key set + external key), no auto-update, admin role required, binary verified twice (leader + each node) |
| **Secret decryption in Bun's memory** | Bun process memory contains plaintext secrets | Secrets are decrypted in memory only, never written to disk. `mlock()` the decryption buffer to prevent swapping. Zero the buffer after injection. |
| **eBPF programs run in kernel space** | A malicious eBPF program could compromise the kernel | eBPF programs are compiled into the Bun binary (not loaded from external files). The kernel's BPF verifier rejects unsafe programs. |
| **Runtime state access** | Write access to runc's state directory or Bun's OCI bundles allows arbitrary container operations | There is no runtime daemon or socket. runc's state and the bundles live under root-owned directories that only Bun uses, and none is mounted into any workload's namespace. |
| **Smoker fault injection** | Faults could disrupt production | Workload faults require Deployer plus the server's `inject_workload_faults` grant and acknowledgement; node/council and pressure faults require Admin plus their matching server grants. Duration limits, no persistence across restarts and blast-radius guards still apply. |
| **`node.toml` contains external signing key** | Compromise of `node.toml` reveals the external key | File permissions 0600, owned by root. The external key is a public-key-like verification key, not a signing private key -- it verifies signatures, it cannot create them. |
| **Inline script execution** | Arbitrary code execution via git push | Lettuce enforces `require_signed_commits` for any config containing `script` fields. Scripts must be signed by a trusted key. |

### 8.2 Trust Boundaries

> **Note: the "Process workloads" boundary below is the planned target, not the current state.** Process workloads today run under durable foreground owners without the PID/network/mount/UTS namespaces, seccomp filter, restricted filesystem view, or `burger` user shown in that box. The container-workload boundary is real; the process-workload isolation is the roadmap described in §5.2.

```
┌─────────────────────────────────────────────────────┐
│  Kernel space (fully trusted)                        │
│    eBPF programs (Onion, Smoker)                    │
│    cgroup controllers                                │
│    namespace isolation                               │
│    seccomp filters                                   │
│    nftables rules                                    │
└─────────────────────────────────────────────────────┘
                         │
                    syscall boundary
                         │
┌─────────────────────────────────────────────────────┐
│  Bun process (trusted, runs as reliaburger user)     │
│    Grill, ProcessManager, WorkloadSupervisor        │
│    Secret decryption, certificate management        │
│    eBPF map updates, cgroup management              │
│    Self-upgrade                                      │
└─────────────────────────────────────────────────────┘
                         │
              namespace + cgroup boundary
                         │
┌─────────────────────────────────────────────────────┐
│  Container workloads (untrusted)                     │
│    Isolated PID, network, mount, UTS, IPC, user and │
│    cgroup namespaces                                 │
│    Docker's default seccomp filter, no_new_privs     │
│    /proc and /sys masked, own cgroup at /sys/fs/cgroup│
│    Cgroup resource limits enforced, pids.max too     │
│    No access to runtime state, Bun state, or        │
│    other workloads' volumes/tmp                      │
└─────────────────────────────────────────────────────┘
                         │
              namespace + cgroup boundary (no user ns)
                         │
┌─────────────────────────────────────────────────────┐
│  Process workloads (partially untrusted)             │
│    Isolated PID, network, mount, UTS namespace      │
│    NO user namespace (intentional -- avoids UID      │
│    mapping issues with host binaries)                │
│    Same seccomp + cgroup as containers              │
│    Restricted filesystem view                        │
│    Runs as 'burger' unprivileged user               │
└─────────────────────────────────────────────────────┘
```

### 8.3 Restricted Capabilities

> **Status: planned — not yet implemented.** The capability model below describes the target isolation for process workloads. Today a process workload is a plain host `spawn` with no capability filtering, so this section is design intent, not current enforcement.

The following capabilities are explicitly NOT available to process workloads:

- `NET_ADMIN`: Cannot modify network configuration. Prevents interference with the cluster's networking layer.
- `NET_RAW`: Cannot craft arbitrary packets. Use `capture = true` for read-only packet capture scoped to the workload's own network namespace.

Available capabilities (require `admin` role, logged as security events):

- `SYS_PTRACE`, `DAC_OVERRIDE`, `CHOWN`, `SETUID`, `SETGID`

### 8.4 Container Confinement

Every rootful runc container (apps, init containers, sidecars, fresh job containers and shared-runc executors) gets the following on top of its user namespace (#2402). `userns::apply` in `src/grill/userns.rs` writes it into the spec just before `config.json`, so it never reaches the stored desired state.

- **Seccomp.** Docker's and containerd's default profile, an allow-list of about 370 system calls; everything else fails with `EPERM`. We ship Moby's `seccomp/v0.3.0` profile unchanged (`src/grill/seccomp_default.json`) rather than a list of our own: a deny-list, like the one this section used to sketch, misses every call added after it was written, and an allow-list of our own would break images that Docker runs. `src/grill/seccomp.rs` turns it into the OCI block for the node's architecture and the container's capabilities, as Docker does. Among what it refuses: `keyctl`, `add_key`, `userfaultfd`, `kexec_load`, `init_module`, `open_by_handle_at`, and, without `CAP_SYS_ADMIN`, `mount`, `unshare`, `setns`, `bpf` and namespace flags on `clone` (`clone3` gets `ENOSYS`, so the C library falls back to `clone`). A capability a runtime knob adds (§ runtime knobs, #1122) brings the calls it guards, as Docker's `--cap-add` does: `CAP_SYS_ADMIN` brings `mount`, `CAP_SYS_PTRACE` brings `process_vm_readv`. A shared-runc executor holds `CAP_SYS_ADMIN` on purpose, for its per-task mount namespace, so its filter has those calls too.
- **`noNewPrivileges`.** A set-uid binary or file capability in an image can't raise a process's privileges. An image that runs as a non-root user and calls `sudo` or `su` needs to run as root instead.
- **Masked paths.** `/proc/acpi`, `/proc/asound`, `/proc/interrupts`, `/proc/kcore`, `/proc/keys`, `/proc/latency_stats`, `/proc/sched_debug`, `/proc/scsi`, `/proc/timer_list`, `/proc/timer_stats`, `/sys/devices/virtual/powercap`, `/sys/firmware`, `/sys/fs/bpf` and `/sys/kernel/security` read as empty.
- **Read-only paths.** `/proc/bus`, `/proc/fs`, `/proc/irq`, `/proc/sys` and `/proc/sysrq-trigger`. runc writes a container's own sysctls (runtime knobs) before it makes `/proc/sys` read-only.
- **Cgroup namespace.** `/sys` is a read-only bind of the host's, because the kernel won't mount a fresh sysfs for a user namespace that doesn't own the network namespace. That bind would show the node's whole cgroup tree: every namespace, app and instance with its memory and CPU use. A cgroup namespace and a `cgroup` mount over `/sys/fs/cgroup` show the container its own cgroup instead. A shared-runc executor is the exception: it starts each task straight into a sibling of its own cgroup with `CLONE_INTO_CGROUP`, which the kernel refuses (`ENOENT`) for a target outside the caller's cgroup namespace. It gets no cgroup namespace, and `/sys/fs/cgroup` is masked instead; Bun hands it the task cgroup as a file descriptor, so it never needs the path.

Process workloads get none of this: they're host processes (#360, #714), and the planned isolation for them is §5.2.

---

## 9. Performance

### 9.1 Design Targets

| Metric | Target | Rationale |
|--------|--------|-----------|
| Apps per node | 500 | Design goal from Section 2 |
| Per-app overhead (Bun tracking) | < 1ms | Sub-millisecond at 500 apps |
| Memory per app (Bun tracking) | ~1.2 MB | Measured: 312 MB at 500 apps vs 48 MB idle = ~528 KB tracking + workload overhead |
| Memory per app (its owner process) | ~40 MB PSS, debug build | Measured in the Lima VM (#2447): `Pss` in `/proc/<owner>/smaps_rollup` of an idle owner, 39.7 MB in a debug build; a release build maps a smaller binary. Not counted in Bun's own memory |
| Bun agent memory (idle) | ~48 MB | Baseline: Tokio runtime, eBPF management, gossip and Raft, config |
| Bun agent memory (500 apps) | ~312 MB | Scales linearly with app count |
| eBPF service map entries | 500/node, 5M cluster-wide (10K nodes) | One entry per workload instance |
| eBPF map memory (kernel) | ~0.8 MB per node | Measured at ~5,800 entries |
| Health check latency (per probe) | < 5ms p99 (same node) | HTTP GET via network namespace; no proxy hop |
| Port allocation | O(1) | Bitmap-based allocator, random selection |
| Container start time (image cached) | < 1.2s to first healthy | Measured: bundle write + `runc run` + health pass |
| Self-upgrade per node | ~40s | Drain + stage + exec + reconnect + health verify |
| Self-upgrade full cluster (12 nodes) | ~8 min | Sequential workers + sequential council + leader |

### 9.2 Scaling Considerations

**500 apps per node:** At 500 apps, Bun manages 500 cgroups, 500 network namespaces, 500 health check loops, and 500 entries in the Onion service map. The HealthChecker processes ~50 health checks per second (500 apps / 10s interval). Each check is a non-blocking HTTP GET that completes in microseconds to milliseconds. The Tokio runtime handles this without thread-per-check overhead.

**10,000 nodes:** Bun's own work doesn't grow with cluster size, but today every Bun reports straight to the leader. Each Bun keeps one connection open to the leader and sends every report over it (#2605), so the leader holds about one connection per node (up to 4,096) instead of accepting several per node every report interval, with a separate budget for connections still handshaking (#1411, #2380); but one listener still carries the whole fleet. The planned reporting tree (#364) would have each Bun talk only to its parent council member. The Onion service map on each node contains entries for all workloads in the cluster (~5M at max density), which fits comfortably in kernel memory (~80 bytes per entry = ~400 MB, well within typical server memory).

**Port allocation at density:** The default port range of 10000..32767 provides about 22,700 ports, all below Linux's ephemeral range (32768-60999). At 500 apps with rolling deploys (briefly 2x ports during transitions), this is 1,000 ports maximum, about 4% utilisation. Port exhaustion is not a concern.

### 9.3 Memory Budget

```
Bun process:
  Tokio runtime + core:                 ~15 MB
  Grill (runtime state, records):       ~8 MB
  Onion (eBPF management, userspace):   ~5 MB
  Ketchup (log buffers):                ~5 MB
  Mayo (local metrics state):           ~5 MB
  Pickle (image index):                 ~3 MB
  Mustard (gossip state):               ~2 MB
  Wrapper (routing table, TLS):         ~3 MB
  Brioche (compiled UI assets):         ~2 MB
  ───────────────────────────────────────────
  Idle total:                           ~48 MB

  Per-workload overhead:
    State tracking + health:            ~0.5 KB
    Ketchup log buffer:                 ~4 KB
    Event ring buffer entry:            ~0.2 KB
    ────────────────────────────────────────
    Per-workload:                       ~5 KB
    500 workloads:                      ~2.5 MB

  Majority of the 312 MB at 500 apps is cached container metadata
  and Ketchup log buffers for active streams.
```

---

## 10. Testing Strategy

### 10.1 Unit Tests

Unit tests cover individual components in isolation using mocked dependencies.

**Grill unit tests:**

- OCI spec generation from `AppSpec` (correct namespace flags, cgroup params, mount entries, env vars)
- Port allocation and release (no leaks, no duplicates, correct range enforcement)
- Cgroup path construction and parameter calculation (millicores to `cpu.max` conversion, memory limit encoding)
- Container state machine transitions (all valid transitions, rejection of invalid transitions)
- Reconnect logic (a mock runtime adopting recorded instances, and refusing ones it can't prove live)

**ProcessManager unit tests:**

- Binary allowlist validation (exact absolute-path match; there are no glob patterns)
- Planned with the isolation stack (§4.3): mount namespace construction and isolation config derivation from `AppSpec`

**HealthChecker unit tests:**

- Priority queue scheduling (correct ordering by deadline)
- Consecutive counter logic (healthy threshold, unhealthy threshold, counter reset)
- State transition decisions (HealthWait -> Running, Running -> Unhealthy, Unhealthy -> Running)
- Timeout handling (probe timeout vs health_timeout)

**NodeConfig unit tests:**

- TOML parsing with all defaults
- TOML parsing with all fields specified
- Validation errors (invalid port range, non-absolute paths)
- Auto-detection fallbacks (hostname, advertise address)

**UpgradeManager unit tests:**

- Signature verification (valid signature, invalid signature, missing external key)
- Symlink management (create, update, rollback)
- Version retention (keep N versions, garbage collect older)

### 10.2 Integration Tests

Integration tests run against a real cluster using `relish test`. Bun-specific tests:

```
Process Workloads
  - process app runs, gets health checked, appears in service map
  - inline script job runs and completes
  - process workload has correct namespace/cgroup isolation
  - process workload binary not in allowlist is rejected
  - process workload cannot see /var/lib/reliaburger
  - process workload cannot see other workloads' volumes
  - allow_paths mounts are accessible with correct permissions

Health Checks
  - app returns 200, verify marked healthy
  - app returns 500 after 30s, verify marked unhealthy + rescheduled
  - app hangs (no response), verify timeout detection
  - health check recovery re-adds to service map

Container Lifecycle
  - deploy app with 3 replicas, verify placement
  - rolling deploy with zero downtime (continuous health probe)
  - deploy broken image, verify auto-rollback
  - volume write survives container restart
  - init container failure prevents main container start

Self-Upgrade (requires dedicated test cluster)
  - upgrade single node, verify containers survive
  - rollback single node, verify revert
  - full rolling upgrade across cluster
  - upgrade failure triggers automatic rollback on affected node
```

**Test apps:** A lightweight HTTP server (~200 lines of Rust) is compiled into the Bun binary. It supports configurable health check behaviour: return 200, return 500 after N seconds, hang indefinitely, or allocate memory until OOM. This enables integration tests to exercise failure modes without external dependencies.

### 10.3 Chaos Tests

Chaos tests use Smoker fault injection to verify resilience. Bun-relevant chaos tests:

```
Node Failure
  - kill node, verify replicas rescheduled to surviving nodes
  - drain node, verify zero-downtime migration
  - kill node running volume app, verify alert fires

Resource Exhaustion
  - OOM kill app instance, verify restart + health recovery
  - CPU stress to 95%, verify app continues serving (degraded)
  - fill disk to 90%, verify alert fires + gc triggers

Process Faults
  - SIGKILL a workload, verify restart and health recovery
  - SIGSTOP a workload, verify health checks fail and trigger restart
  - SIGCONT a frozen workload, verify health recovery

Bun Restart
  - kill Bun process, verify containers continue running
  - kill Bun process, verify Bun reconnects on restart
  - kill Bun during a rolling deploy, verify deploy resumes after restart
```

### 10.4 Benchmark Coverage

`relish bench` measures Bun-specific metrics:

- **Time to first healthy instance:** Container pull + create + start + health pass. Target: < 1.2s (image cached).
- **Memory overhead per app:** Bun memory at N apps minus Bun memory idle, divided by N. Target: ~1.2 MB.
- **Max concurrent apps sustained:** Ramp app count until Bun becomes unstable or per-app overhead exceeds 1ms. Target: 500.

---

## 11. Prior Art

### 11.1 Kubernetes kubelet

**What it does:** The kubelet is the per-node agent in Kubernetes. It watches the API server for Pod specs assigned to its node, manages container lifecycle via the Container Runtime Interface (CRI), performs health checks (liveness, readiness, startup probes), and reports node/pod status.

**Docs:** https://kubernetes.io/docs/reference/command-line-tools-reference/kubelet/ and https://github.com/kubernetes/kubernetes/tree/master/pkg/kubelet

**What we borrow:**

- The three-probe health check model (liveness/readiness/startup) inspired our health check state machine, though we keep a single `health` check. Kubernetes's three separate probe types with different consequences (liveness kills, readiness removes from service, startup gates both) adds operational complexity that most users get wrong: a liveness probe that checks the database restarts every replica when the database blips. Our one check drives three decisions with their own settings (#634): `startup_timeout` gates the start, `threshold_unhealthy` and `threshold_healthy` decide readiness (remove from the service map, re-add), and `restart_after` restarts only after a minute not ready, so an overload or a dependency outage withdraws replicas instead of restarting them all.
- The concept of node-level resource reservations (`reserved_cpu`, `reserved_memory`) for system overhead.
- The CRI abstraction (our Grill serves the same purpose).

**What we do differently:**

- kubelet communicates with the API server directly. So, today, does Bun: it reports to the leader. A hierarchical reporting tree is planned (#364).
- kubelet manages Pods (groups of containers with shared namespaces); Bun manages individual workloads (one process per isolation boundary). The Pod abstraction adds complexity that is rarely needed.
- kubelet has no concept of process workloads. Running host binaries under orchestrator control requires workarounds (hostPath volumes, privileged containers, or DaemonSets with host networking).
- kubelet does not manage its own upgrades. Cluster upgrades require external tooling (kubeadm, kops, EKS/GKE managed control plane).

### 11.2 HashiCorp Nomad Client

**What it does:** The Nomad client agent runs on every node, receives task allocations from the server, and manages task lifecycle via task drivers (Docker, exec, raw_exec, java, etc.).

**Docs:** https://developer.hashicorp.com/nomad/docs/concepts/architecture and https://developer.hashicorp.com/nomad/docs/drivers

**What we borrow:**

- The `exec` and `raw_exec` task drivers are the direct inspiration for our process workloads. Nomad proved that non-container workloads managed by an orchestrator is a valuable pattern.
- The concept of task drivers as pluggable runtime backends (our Grill + ProcessManager serve the same role, but compiled in rather than pluggable).

**What we do differently:**

- Nomad's `raw_exec` runs with no isolation by default (no namespaces, no cgroups). Our process workloads always get full isolation (PID, network, mount, UTS namespaces + cgroups + seccomp). There is no "raw" mode.
- Nomad's client does not include service discovery, metrics, or log collection. These are separate systems (Consul, Prometheus, external log aggregator). Bun includes all of them.
- Nomad does not include a built-in image registry or eBPF service mesh. These are external concerns.

### 11.3 Docker / Moby

**What it does:** Docker provides a container runtime and management daemon (dockerd) that handles image pull, container creation, lifecycle management, and networking.

**Docs:** https://docs.docker.com/engine/ and https://github.com/moby/moby

**What we borrow:**

- The UX model of declarative container specs with sensible defaults.
- The concept of port mapping (container port -> host port) for networking without overlays.

**What we do differently:**

- Docker is a general-purpose container runtime; Grill is purpose-built for Reliaburger's specific needs (eBPF integration, Onion service map updates, Ketchup log capture, Mayo metrics).
- Docker runs containers through the dockerd and containerd daemons; Grill calls runc (or the Apple `container` CLI) directly, with no daemon at all.
- Docker has no concept of cluster scheduling, health-check-aware service discovery, or process workloads.

### 11.4 containerd

**What it does:** containerd is a container runtime daemon that manages the complete container lifecycle: image transfer, container execution via runc, storage, and network namespace setup.

**Docs:** https://containerd.io/docs/ and https://github.com/containerd/containerd

**What we borrow:**

- Content-addressed storage for image layers (Pickle extends this pattern to cluster-wide distribution).
- The idea that containers outlive their manager. containerd gets it from shim processes; we get it from runc's own state, which survives Bun restarts, plus Bun's launch records.

**What we do differently:**

- We don't use containerd at all. An early draft of this doc did; the shipped Grill drives runc directly (see the decision log in §1). containerd would have kept a second copy of the state Bun already keeps, and added a socket and a daemon to keep alive.

### 11.5 systemd

**What it does:** systemd is the init system and service manager on most Linux distributions. It manages service lifecycle, cgroups, and logging (journald).

**Docs:** https://www.freedesktop.org/wiki/Software/systemd/ and https://systemd.io/

**Relevance:**

- Process workloads that Bun manages are similar in spirit to systemd units. The difference is that Bun integrates them into the cluster's scheduling, service discovery, health checking, and metrics pipeline -- things that systemd cannot provide.
- Bun itself runs as a systemd unit for process supervision (restart on crash).
- systemd's cgroup management model (one cgroup per unit) inspired our one-cgroup-per-workload model, though we manage cgroups directly rather than delegating to systemd.

---

## 12. Libraries & Dependencies

### 12.1 Rust Crates

| Crate | Purpose | Version | License | Maturity | Notes |
|-------|---------|---------|---------|----------|-------|
| `tokio` | Async runtime | 1.x | MIT | Mature, production-grade | The foundation for all async operations. Multi-threaded runtime with work-stealing scheduler. Pin Bun's critical tasks (health checker, report worker) to dedicated threads at high density. |
| `nix` | Safe Rust bindings for Unix APIs | 0.29+ | MIT | Mature | `clone()`, `unshare()`, `mount()`, `pivot_root()`, `setns()`, `prctl()`, signal handling. Essential for process workload namespace setup. |
| `toml` + `serde` | TOML parsing and serialisation | latest | MIT/Apache-2.0 | Mature | For `node.toml` parsing and all TOML-based configuration. `serde` provides `#[serde(default)]` for optional fields with defaults. |
| `age` | age encryption/decryption | 0.10+ | MIT/Apache-2.0 | Stable | For decrypting `ENC[AGE:...]` secrets. The `age` crate is the canonical Rust implementation of the age encryption format. |
| `sha2` | SHA-256 hashing | 0.11+ | MIT/Apache-2.0 | Mature | For binary integrity verification during self-upgrade. Also used for content addressing in Pickle. |
| `hyper` | HTTP client/server | 1.x | MIT | Mature | For health check probes (HTTP GET to workload endpoints), API server, and Wrapper ingress proxy. Used via Tokio. |
| `rustls` | TLS implementation | 0.23+ | MIT/Apache-2.0/ISC | Mature | For mTLS (inter-node, workload identity). Pure Rust, no OpenSSL dependency. Used by `tokio-rustls` for inter-node TLS and by `hyper` for HTTPS. |
| `rand` | Random number generation | 0.8+ | MIT/Apache-2.0 | Mature | For port allocation (random selection from available pool) and fault injection probability calculations. |

### 12.2 Evaluation Notes

**`libbpf-rs` vs `aya`:** Both provide eBPF support in Rust. `libbpf-rs` wraps the C `libbpf` library and provides CO-RE support, meaning eBPF programs compiled once run on different kernel versions without recompilation. `aya` is a pure Rust implementation that avoids the C dependency but is younger and has less battle-tested kernel compatibility. For a system that must run on kernel 5.8+ across diverse distributions, `libbpf-rs`'s maturity and CO-RE support are the safer choice. Revisit if `aya` matures to equivalent kernel coverage.

**`nftnl` GPL concern:** The `nftnl` crate has a GPL-2.0 license. If this is incompatible with the project's licensing, the alternative is to invoke the `nft` CLI as a subprocess for nftables management. This is slightly less performant (process spawn per rule change) but avoids the license issue. Atomic rule application is still possible via `nft -f <file>`.

**`containerd-client` vs raw gRPC:** Settled by not using containerd (see the §1 decision log). Grill runs the runtime CLIs as child processes.

---

## 13. Open Questions

1. **Cgroup delegation model:** Should Bun create cgroups directly under `/sys/fs/cgroup/reliaburger/`, or should it use systemd's `Delegate=yes` mechanism to receive a delegated cgroup subtree? Direct creation is simpler but may conflict with systemd's cgroup management on some distributions. Delegated cgroups are the "correct" approach on systemd systems but add complexity.

2. **Process workload user namespace:** The whitepaper explicitly excludes user namespaces from process workloads to avoid UID/GID mapping issues with host binaries. Should there be an opt-in `user_namespace = true` for process workloads that can tolerate it? This would provide stronger isolation at the cost of potential binary compatibility issues.

3. **HealthChecker concurrency model:** At 500 apps with 10-second intervals, the HealthChecker issues ~50 probes/second. This is easily handled by a single async task. But if health check timeouts are long (e.g., 30 seconds for a slow backend), many probes may be in-flight simultaneously. Should health checks have a per-node concurrency limit? Or should we rely on Tokio's task scheduling and the timeout mechanism?

4. **containerd version pinning:** Moot: Bun doesn't use containerd. The live version of this question is which runc versions Grill supports.

5. **Process workload restart backoff ceiling:** What should the maximum restart backoff be for a persistently failing process workload? Container orchestrators typically cap at 5 minutes. Should process workloads have a different ceiling, given that they are often system-level daemons that the operator expects to keep trying?

6. **Volume snapshot atomicity on ext4/xfs:** On Btrfs, snapshots are instantaneous and atomic (CoW). On ext4/xfs, the fallback is a directory copy, which is neither instantaneous nor atomic. Should we require Btrfs for volume snapshots, or should we implement a freeze/copy/thaw sequence for ext4/xfs (using `fsfreeze` or `FIFREEZE` ioctl)?

7. **`node.toml` hot reload scope:** Which configuration changes should be hot-reloadable vs require a Bun restart? Currently proposed: labels, image config, log retention, and metrics intervals are hot-reloadable. Storage paths, port range, and cluster join addresses require restart. Should `process_workloads.allowed_binaries` be hot-reloadable (allowing operators to add/remove permitted binaries without restarting Bun)?

8. **GPU multi-tenancy:** The current model is whole-device GPU allocation (`gpu = 1` allocates one entire GPU). Should Bun support GPU time-slicing or MIG (Multi-Instance GPU) partitioning for NVIDIA A100/H100? This would allow multiple workloads to share a GPU, improving utilisation but adding significant complexity to the Grill layer.

9. **Self-upgrade rollback detection timeout:** Currently, if the new Bun exits within 30 seconds or fails to rejoin gossip within 60 seconds, it auto-reverts. Are these timeouts appropriate for all environments? Should they be configurable in `node.toml`?

10. **nftables vs pure eBPF for perimeter rules:** The current design uses nftables for perimeter enforcement (cluster boundary, management access, egress allowlists) and eBPF for inter-app rules. Could perimeter rules also move to eBPF, eliminating the nftables dependency entirely? This would simplify the dependency tree but may lose nftables' mature logging and accounting features.

Release metadata lookup belongs to the CLI: use `relish upgrade check --url`
to override its compiled default. Node TOML rejects the obsolete `release_url`
key, which never controlled that lookup.
