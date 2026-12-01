# A lite node in 1 GiB, 1 December 2026

The first measurement of the lite profile
([#2561](https://github.com/reliaburger/reliaburger/issues/2561),
[plan](../plans/2026-12-01-plan-lite-profile.md)): how much memory Bun uses on
a 1 GiB quickstart VM when idle, running the five-minute tour's apps and
during `relish upgrade`. It's a development run on Lima, not the
qualification of a release.

**What this doesn't cover**, and who runs it:

- `relish setup --ssh --profile lite` on a Google Cloud `e2-micro` (1 GB),
  with the tour: the maintainer's run.
- The 12-hour soak on a 1 GiB node (steady Bun RSS at or below 120 MB, never
  above 250 MB, no OOM kills): not run.
- The 8 GiB Mac with about 35% free: this was the Mac Studio, with plenty
  free; the preflight formula is unit-tested instead.

## Binaries and machine

- Branch `0-3-5/lite-profile` on top of `release-1-3-5` at `2fd6b241`, the
  working tree of this change. Linux `bun` and `relish` built with
  `cargo build --locked --release --features ebpf` (the release profile, as
  `build.yml` builds them) in an Ubuntu 24.04 aarch64 Lima VM with Rust
  1.98.0. Host `relish` was a debug build of the same tree.
- **One measurement-only change**: both builds add a throwaway Ed25519 key
  to `EMBEDDED_RELEASE_KEYS`, so a locally built candidate could be signed
  for `relish upgrade`. Release builds ignore `release_keys_override`, so
  there was no other way to sign one. Nothing else differs.
- `bun` 0.3.5, SHA-256 `ea772cc4e9404db43a287cb5333ecb0bb4b16c2dd924ac7fa6c5d460a6689544`
  (126 MB). The upgrade candidate is the same tree with the package version
  set to `0.3.6-lite.1`, SHA-256
  `804fdf2cca8fb5db6ea07f6ff65f88b3001913c3ce019459ef4544cfd9ca5238`.
- Host: Mac Studio (M5 Max, 18 cores, 128 GiB), macOS 27.2. Other work ran
  on it at the same time (this branch's own builds and tests).
- Guests: `relish setup --quickstart --profile lite --development-binaries`,
  so the stock Ubuntu 26.04.1 cloud image (kernel 7.0.0-34), not the release
  guest image. 2 vCPUs and 1 GiB each; the kernel reports `MemTotal` 947 MiB.
  The stock image runs services the release image doesn't need
  (`packagekitd`, `ModemManager`, `udisksd`, about 80 MB between them), so
  a release-image node has a little more room than these.

## Method

No script in the repository: a shell loop on the host ran, inside each VM every 5 to 30
seconds, a sample of Bun's `VmRSS` and `VmHWM` from `/proc/<pid>/status`,
`MemAvailable` from `/proc/meminfo`, and a count of `Out of memory` lines in
the kernel log. `VmHWM` is the process's peak RSS since it last exec'd, so it
catches peaks between samples. RSS counts file-backed pages as well as
anonymous ones: Bun's own binary, and during an upgrade the candidate, which
the signature check reads through a read-only memory map. Those pages are
clean and the kernel can drop them under pressure, which is why Bun's RSS
fell to 54–60 MB at the tightest moments below without anything failing.

## Results

### One node, `--nodes 1`

Setup took 215 s, 181 of them booting the stock image (the boot watchdog
restarted the VM once, as development runs on 26.04 do). `relish status`
showed `profile    lite on 1 node: metrics buffer flushed at 10,000 rows and
capped at 100,000`, and `http://localhost:18080/` answered.

| Phase | Bun RSS (MiB) | Bun peak (`VmHWM`, MiB) | Lowest `MemAvailable` (MiB) | OOM kills |
|---|---|---|---|---|
| Idle, only `hello`: 30 samples over 15 min from boot | mean 118.5, 109.8–121.5 | 124 | 511 | 0 |
| The tour's `relish build burger/burger.toml` (55 s, both platforms) | 54–103 | 124 | 380 | 0 |
| The tour's `relish apply`: 9 apps, 12 instances, 10 min | mean 104, max 109 | 124 | 118 | 0 |
| `relish upgrade start --binary` to the candidate | 93–101 | **207** | 260 | 0 |

The build succeeded on the node in 55 s, so builds stay on in the lite
profile.

Two things went wrong, and neither was Bun's memory:

- **The connection-tracking table filled.** The kernel sizes it from memory:
  7,680 entries on a 1 GiB VM. With all the tour's apps on one node, the
  counter's calls to the layers left about 6,000 connections in `TIME_WAIT`
  (two minutes each) to port 8080, plus 600 DNS entries, and from 03:02 UTC
  the kernel logged `nf_conntrack: table full, dropping packet` 1,128 times.
  The lowest `MemAvailable` (118 MiB, at 03:05:33) fell in that window.
  The fix is in this change: a lite quickstart VM gets a 65,536-entry table
  (`options nf_conntrack hashsize=65536`, and the `sysctl` if the module is
  already loaded). The three-node run below had it, and logged no drops.
  Setup over SSH doesn't change it; the manual says how.
- **The upgrade reverted.** The candidate arrived, was verified and swapped in
  (03:17:19), and the new Bun came up. Sixty seconds later it reverted:
  `upgrade verification failed (gossip did not rejoin within 60 seconds)`.
  A replacement proves it rejoined by a gossip acknowledgement from a peer
  (`src/upgrade/rejoin.rs`), and a one-node cluster has no peer, so a
  `--nodes 1` cluster can never commit an upgrade. That's true of a standard
  one-node cluster too; it isn't the lite profile's doing, and it needs its
  own issue.

The 207 MiB peak during the upgrade is Bun's 101 MiB plus about 106 MiB, most
of it the candidate's file pages read through the signature check's memory
map. It's under the issue's 250 MiB peak budget, but over its "RSS rises by
no more than 50 MB" criterion as `VmHWM` counts it.

Twelve container instances also brought twelve `runc` processes, one per
container, at 117 MiB of proportional set size between them (about 10 MiB
each): more than Bun itself. On a 1 GiB node that's the biggest cost that
grows with the workload.

### Three nodes, `--nodes 3`

A fresh three-node lite cluster (setup took 290 s), each node with the 65,536
connection-tracking table and the external signing key in `[upgrades]`, then
the tour's build and apply, then `relish upgrade start --binary` to the
candidate. Samples every 5 s on each node, 753 in all.

| Phase | Node | Bun RSS mean / max (MiB) | Bun peak (MiB) | Lowest `MemAvailable` (MiB) |
|---|---|---|---|---|
| Build and apply (03:33:54–03:35) | 1 / 2 / 3 | 78 / 103 / 103, max 116 | 116 | 254 |
| Steady, 12 instances (03:36–03:44:30) | 1 | 106 / 108 | 108 | 374 |
| | 2 | 107 / 108 | 108 | 462 |
| | 3 (leader) | 118 / 118 | 118 | 520 |
| Upgrade (03:44:35–03:47) | 1 | 108 / 121 | 121 | 350 |
| | 2 | 105 / 116 | 116 | 284 |
| | 3 (leader) | 109 / 122 | **240** | 451 |
| After, on the candidate (03:47–03:56) | 1 / 2 / 3 | 121 / 117 / 99 | 122 | 340 |

The build took 30 s. The upgrade completed: node 1 committed at 03:45:16,
node 2 at 03:45:50, the leader at 03:46:28, and `relish status` showed `bun
v0.3.6-lite.1 on 3 nodes`, 12 of 12 instances running. No node logged an
OOM kill or a dropped packet. Node 1, which serves ingress, held 23,040
connection-tracking entries at the end: three times what the kernel's
default would have allowed.

## Against the issue's budget

| Budget | Measured |
|---|---|
| OS, at most 200 MiB | about 250–300 MiB on the stock image before Bun and containers; less on the release image |
| Bun steady, at most 120 MiB | 99–121 MiB mean per node, idle or with the tour |
| Bun peak (deploy, upgrade), at most 250 MiB | 124 MiB deploying; 207 and 240 MiB during upgrades, counting the candidate's mapped pages |
| Workloads, about 450 MiB | the tour's 12 instances fit on one node; `reserved_memory` keeps 512 MiB back |

## Follow-ups

- A one-node cluster can't commit a self-upgrade: the rejoin check needs a
  peer. Affects `--nodes 1` on any profile.
- `relish setup --ssh --profile lite` leaves the machine's
  connection-tracking table at the kernel's size.
- One `runc` process per container is about 10 MiB each.
- The e2-micro run and the 12-hour soak, above.
