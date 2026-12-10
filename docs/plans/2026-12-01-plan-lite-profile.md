# Plan: a lite profile, to run a node in 1 GiB of RAM

[#2561](https://github.com/reliaburger/reliaburger/issues/2561), for 0.3.5.
Today the smallest node is a 2 GiB VM. An 8 GiB Mac with a browser open fails
the quickstart's preflight (it wants `2 * nodes + 2` GiB free), and setup over
SSH refuses anything under 2 GiB, which rules out Google's e2-micro, AWS's
t4g.micro and most of the free tiers people try first. This plan adds one
switch, `--profile lite`, on the same binary and the same cluster formats. It
says what the switch changes, what it gives up, and how we'll know it works.

## What a node spends its memory on

From the book and the issue, before any measurement of our own:

- the guest OS (kernel, systemd, journald, sshd): 150–200 MiB on Ubuntu;
- an idle Bun: about 200 MB RSS on a 2 GiB node; the node that serves the API
  reached 600–800 MB under the 0.2.0 soak's job load, at about 2.5 MB per
  open descriptor (#892);
- a Buildah build, while one runs, plus a 2 GiB base-image cache on disk;
- the metrics buffer: up to 50,000 rows (about 10 MB) before a flush, and up
  to 1,000,000 rows (about 200 MB) if flushes keep failing.

The upgrade binary used to be the biggest peak: #892 caught Bun holding the
114 MB release several times over, and the kernel killed it. That was fixed
in 0.2.0 (#910): the candidate streams to disk as it arrives, and every check
reads the file. So the lite profile doesn't need its own upgrade path; it needs
a measurement that shows the fix holds on 1 GiB.

## What the profile changes

One key in the node config, written by setup and read by Bun:

```toml
[resources]
profile = "lite"
```

`profile` is `"standard"` (the default, and what a missing key means) or
`"lite"`. It's per node: a cluster can mix them.

### Setup

| | standard | lite |
|---|---|---|
| Quickstart VM | 2 vCPU, 2 GiB | 2 vCPU, 1 GiB |
| Quickstart preflight | `2 * nodes + 2` GiB available | `nodes + 1` GiB available |
| SSH preflight | 1,900 MiB `MemTotal` | 900 MiB `MemTotal` (a "1 GB" VM reports 950–990 MiB) |
| Node config | as today | `[resources] profile = "lite"`, metrics sampled every 60 s |
| Buildah cache (disk) | 2 GiB | 2 GiB: it's disk, not memory |

Both setup paths take `--profile lite` (and `--profile standard`, the
default). The quickstart saves the profile with the cluster's other choices,
so a resume with a different profile is refused like a different node count.

When the standard preflight fails but lite would pass, it says so: `starting 1
VM(s) needs 4 GiB available memory, and 3.0 GiB is available; --profile lite
needs 2 GiB`. The same goes for SSH: `has 957 MiB of memory; 2 GiB is needed,
or 1 GiB with --profile lite`.

### Bun

- **In-cluster builds: decided by measurement.** The issue proposed turning
  them off, as the biggest peak a node has. But the five-minute tour's second
  command is `relish build`, and the 2 GiB "Buildah cache" is on disk, not in
  memory. Buildah runs as its own process, outside Bun, and Bun's unit has
  `OOMScoreAdjust=-900`, so if a build runs a 1 GiB node out of memory the
  kernel kills the build, not the node. So the default is to keep builds on
  and measure the tour's build on a 1 GiB node. If it can't finish, lite
  turns builds off: the node reports `has_buildah = false`, the existing
  delegation (D18) sends `relish build` to a standard node in a mixed
  cluster, and an all-lite cluster gets the "no builder available" error,
  naming the profile. **Measured:** the tour's two-platform build finished
  in 55 s on a one-node lite cluster, so builds stay on.
- **A bigger connection-tracking table on a lite quickstart VM.** Found by
  the measurement: the kernel gives a 1 GiB VM 7,680 entries, and the tour's
  apps on one node filled them, so the kernel dropped packets. A lite VM's
  provisioning sets `options nf_conntrack hashsize=65536` (and the `sysctl`,
  if the module is loaded). Setup over SSH leaves the machine's own setting
  alone, and the manual says how to raise it.
- **Coarse metrics.** Setup writes `collection_interval_secs = 60` and
  `app_scrape_interval_secs = 60` instead of 10: a sixth of the rows, a sixth
  of the scrapes. They're ordinary keys, so the operator can see and change
  them.
- **A smaller metrics buffer.** A flush comes at 10,000 rows rather than
  50,000, and at most 100,000 unflushed rows (about 20 MB) are kept rather
  than 1,000,000, so a disk that refuses writes can't grow Bun by 200 MB.
- **Reported.** `relish status`, `relish agent context` and the cluster
  summary list each node's profile and what lite turns off.

### What it leaves alone, and why

- **`reserved_memory` stays 512 MiB.** The issue suggested 192 MiB with zram
  behind it. But the budget is 200 MiB for the OS and up to 250 MiB for Bun at
  its peak, which is 450 MiB before any workload. Reserving less would let the
  scheduler promise workloads memory the node doesn't have. 512 MiB leaves
  about 450 MiB of a 1 GiB node schedulable, which is the issue's own budget.
- **No zram, no systemd memory limits.** Both change the host in ways an
  SSH-setup user didn't ask for, and `MemoryMax` on Bun's unit would turn a
  slow leak into a restart loop. Bun already runs with `OOMScoreAdjust=-900`,
  so the kernel kills a workload before it kills the node. We'll revisit both
  if the measurement says a 1 GiB node needs them.
- **No separate build or cargo feature.** The open question in the issue was
  whether a runtime profile is enough. That's what the measurement answers;
  a `bun-lite` build would double the release matrix for a few MB.
- **Tokio workers, the event ring, job tables.** A 2 vCPU machine already
  gets two Tokio workers. The event ring is 1,024 events of a few hundred
  bytes, under 1 MB. Job tables only grow when you run jobs. None of them is
  worth a second code path.
- **The registry and eBPF stay on.** Pickle is how images reach a node at
  all, and the eBPF maps are a few MB. Turning either off would make lite a
  different product, not a smaller one.

## What it gives up

The manual says these plainly:

- A build on a 1 GiB node is slow, and a big one may be killed for memory
  (or, if the measurement says so, builds are off and you build elsewhere and
  push).
- Metrics are sampled every minute: a sparkline has a sixth of the points,
  and an alert on a short spike may miss it.
- After a long failure to flush, older unflushed samples are shed sooner.
- A 1 GiB node has about 450 MiB for workloads. The tour's apps fit; a
  database won't.
- One node's worth of headroom: a lite node has no room to absorb a second
  node's workloads when its neighbour dies.

## How it's tested

Tests first, each failing before its change:

- **Preflight** (`preflight.rs`): the lite formula (`nodes + 1` GiB), and the
  hint when standard fails and lite would pass, but not when neither would.
- **VM config** (`provision.rs`): 1 GiB memory for lite, 2 GiB for standard.
- **Node config** (`provision.rs`): lite writes the profile and the 60 s
  intervals; standard writes neither, and round-trips through `NodeConfig`.
- **SSH facts** (`server.rs`): a 980 MiB machine passes with lite and fails
  without it, and the failure mentions `--profile lite`.
- **Cluster spec** (`state.rs`): the profile is saved; a resume with another
  one is refused, naming it; a state file from before has `standard`.
- **Config** (`config/node.rs`): `profile` parses as `standard` or `lite`,
  defaults to `standard`, and refuses anything else.
- **Connection tracking** (`provision.rs`): a lite VM's provisioning raises
  the table; a standard one's doesn't touch it.
- **Metrics buffer** (`mayo/store.rs`): the lite cap sheds the oldest rows.
- **Summary** (`summary.rs`, `verdict.rs`): profiles are counted per node,
  and `relish status` shows a `profile` line only when some node is lite.

Then a measurement on a 1 GiB Lima quickstart node, in a dated record under
`docs/qualification/`: idle Bun RSS, RSS under a small workload, the tour's
`relish build`, and a `relish upgrade` that isn't OOM-killed, with the VM's own `free` and the
kernel log. The acceptance criteria that need other hardware stay with the
maintainer: the 8 GiB Mac, the e2-micro, and the 12-hour soak.

The measurement is in
[2026-12-01-lite-profile-1gib-node.md](../qualification/2026-12-01-lite-profile-1gib-node.md):
Bun at 100–120 MiB idle and with the tour, 240 MiB at most during an
upgrade, no OOM kills. It found two things the plan hadn't: the
connection-tracking table above, and that a one-node cluster can't commit a
self-upgrade on any profile, because the new Bun waits for a gossip peer to
acknowledge it. That one needs its own issue.

## Order

1. This plan.
2. Config key and summary field, with tests.
3. Setup: flag, spec, VM size, preflight, node config, SSH check.
4. Bun: the metrics buffer.
5. Docs: manual (getting started, reference, the agent chapter), the book's
   setup chapter, the features row.
6. Build Linux binaries, run the 1 GiB measurement, write the record.

## Addendum, 8 December 2026: what's left for 0.4.0

A pass over the issue's "How it could work" list against what 0.3.5 shipped.
Most of what's not done above was declined here with a reason. One item
wasn't considered, and it's well defined:

- **Cap the API's open connections on a lite node.** Bun's API listener had
  no cap; only the ingress did (#2383). A flood of clients at about 32 KB
  each could take a 1 GiB node's memory. A lite node now holds at most 256
  (`NodeProfile::api_max_connections`); a connection over the cap is closed
  as soon as it's accepted, before its TLS handshake, as the ingress does.
  A standard node is unchanged. `relish status`'s `profile` line lists it.
  Tests: `a_lite_node_caps_its_api_connections_and_says_so` (`config/node.rs`)
  and `a_capped_tls_listener_closes_connections_over_the_cap`
  (`sesame/connection.rs`).

Still open, each needing the maintainer: closing versus answering 503 at the
cap; whether standard nodes get a cap too; whether #2726's code lock (about
80 MiB that the kernel can no longer reclaim, added after the measurement)
stays on for lite; the upgrade's mapped candidate pages against the "+50 MB"
criterion, which only a signature over a digest would let the check stream;
the connection-tracking table over SSH; Tokio workers on a many-core 1 GiB
machine; and the binary's size on disk. The e2-micro run, the 8 GiB Mac and
the 12-hour soak are still the maintainer's.
