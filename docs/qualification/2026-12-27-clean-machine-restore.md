# Restoring onto clean machines: the 0.4.2 group 7 record

27 December 2026, 15:51 to 16:01 UTC. The last bullet of
[#2115](https://github.com/reliaburger/reliaburger/issues/2115): "every node
of a cluster destroyed, a new cluster built from the council backup and the
volume archives, with the time it took and what was lost", which the 0.4.2
plan's group 7 turned into `scripts/release/qualify-clean-restore.sh` and a
gate lane on the Studio's Lima VMs.

**Verdict: PASS.** Three VMs running a PostgreSQL, a Redis, a tree of files
and a small app were powered off and deleted, disks and all. Three new VMs,
given only the release, the master key, the old configuration and node 1's
identity, recovered the council from its newest sealed backup, restored every
volume from its newest sealed archive and served the data as written: the file
tree identical byte for byte (contents, modes, owners, times, symlinks, a
hardlink and a sparse file), PostgreSQL's 20,000 rows and Redis's 2,000 keys
matching by checksum. What was written after the newest archive (a table, a
key, a file) and applied after the newest backup (an app) was gone, as it
should be. From the power cut to the last app's data checked took 203 s, with
no person in the loop. The drill's first full run found one bug, fixed in
`12b7d9150` before this run, and three things an operator needs to know,
under [Findings](#findings).

## What ran

- **The build.** `f687fef55`, the head of `0-4-2/g7-clean-machine-restore`,
  on `0-4-2/g2-restore` (restore onto any node, #3265) and so on
  `0-4-2/g1-readable-archives` (#3257); neither had merged into
  `release-0-4-2` yet. The Linux `bun` and `relish` are optimised
  `--profile hollow` builds from the shared `reliaburger-test` Lima VM
  (`cargo +1.98.0 build --locked -j4 --profile hollow --features ebpf --bin
  bun --bin relish`), passed as `--development-binaries`. The macOS `relish`
  is a debug build. All report `0.4.2 (f687fef)`.
- **The host.** The Mac Studio (M5 Max, 18 cores, 128 GB), macOS 27.3, while
  other agents' builds ran (load average 7 to 10).
- **The machines.** `relish setup --quickstart --nodes 3` in a
  `RELIABURGER_HOME` of its own, booting the 0.3.5 release's guest image
  (`reliaburger-guest-ubuntu-26.04-20260927-aarch64.qcow2`, SHA-256
  `8101dc6e…ffab6`, as that release's signed `guest-image-metadata.json` has
  it) through `RELIABURGER_DEV_GUEST_IMAGE`. Three VZ VMs, 2 vCPU and 2 GiB
  each, under the quickstart's Lima 2.2.1. The new machines are three more
  VMs from the same Lima templates.
- **The object store.** SeaweedFS 4.48 (`weed mini`, the build `make
  test-s3` pins) on the Mac's loopback, which the VMs reach as
  `host.lima.internal`. One bucket, `clean-restore`: council backups under
  `council/`, volume archives under `volumes/`, both every 300 s, the
  script's default.
- **The script.** `scripts/release/qualify-clean-restore.sh
  --development-binaries DIR --relish PATH`, as in
  [docs/releasing.md](../releasing.md). Its own record and every transcript
  are in [`2026-12-27-clean-machine-restore/`](2026-12-27-clean-machine-restore);
  its rows and timings are below.

What the script changes from a stock quickstart, all before any app runs:

- Every node gets a 4 GiB Btrfs file, loop-mounted, and `[storage] volumes`
  moves onto it, because scheduled snapshots need Btrfs and a quickstart
  VM's disk is ext4. The new machines keep that setting on their ext4 disks,
  where a sized volume is a loop-mounted ext4 image, so the restores also
  crossed from Btrfs to another backend (from the design; the script doesn't
  check the backend on the new machines).
- `[cluster.backup]` and `[storage.snapshots]` point at the bucket, and a
  systemd drop-in gives Bun the bucket's address and keys.
- Each node gets a `clean-restore` label (`c`, `a`, `b`) so the apps land
  where the drill wants them.

## The drill

| App | What it holds | Old home | Restored onto |
|---|---|---|---|
| `cr-one` | a 64-hex-digit random marker | node 1 | node 1's name, on the new first machine |
| `cr-files` | 16 MiB of random bytes, 200 small files, a symlink inside and one outside the volume, a hardlink, a 10 MiB file with one 4 KiB block, modes 0640, 4755 and 1777, an owner of 1234:5678 and a 2020 modification time | node 2 | new node 2 |
| `cr-redis` | 2,000 keys, AOF on, `SAVE` before the archive | node 2 | new node 2 |
| `cr-pg` | PostgreSQL 17, a 20,000-row table, `CHECKPOINT` before the archive, at its default `/var/lib/postgresql/data` | node 3 | new node 3 |

The order of events, from the script's log:

1. 15:53:19 the known data is written and listed: the files' tree
   ([`files-before.tsv`](2026-12-27-clean-machine-restore/files-before.tsv)),
   PostgreSQL's row count and the MD5 of every row in order, Redis's
   `DBSIZE` and the MD5 of every value, cr-one's marker.
2. 15:57:21 to 15:57:44 the sweeps archive every volume, and the leader
   writes one council backup
   ([`backups-at-loss.txt`](2026-12-27-clean-machine-restore/backups-at-loss.txt)).
3. 15:57:46 the late writes: `CREATE TABLE late`, `SET late 1`,
   `/data/late.txt`, and a new app, `cr-late`.
4. 15:57:49 `limactl stop --force` on all three VMs, then `limactl delete`.
5. 15:57:51 three new VMs; 15:58:16 all booted.
6. 15:58:28 the release, the master key, each node's old `node.toml` with
   the new addresses ([`node-b1.toml`](2026-12-27-clean-machine-restore/node-b1.toml)),
   and on the first machine node 1's identity from the quickstart's
   bootstrap directory.
7. 15:58:31 `relish council recover --from s3://clean-restore/council` on the
   first machine: five apps and one API token restored, epoch 0 to 1
   ([`council-recover.txt`](2026-12-27-clean-machine-restore/council-recover.txt)).
   It needed no `--force`: the old voters didn't answer.
8. 15:58:33 Bun on the first machine leads a one-voter council; 15:58:40 the
   other two have joined with single-use join tokens. `relish apps` lists
   the three apps whose homes died as waiting for them, and `cr-late` isn't
   there ([`apps-recovered.txt`](2026-12-27-clean-machine-restore/apps-recovered.txt)).
9. 15:58:41 to 16:01:11 the restores, one at a time:
   `cr-one` stopped, restored onto its own home and applied again; the other
   three with `--node-is-off` naming the old home.
10. 16:01:11 to 16:01:12 the data checks; then `relish decommission-node` for
    the two old nodes that won't return.

## The script's record

| Check | Result | Detail |
|---|---|---|
| first cluster | PASS | three quickstart nodes in 71 s |
| configure the first cluster | PASS | backups and archives every 300 s; volumes on Btrfs on all three |
| apps | PASS | cr-one on node 1, cr-files and cr-redis on node 2, cr-pg on node 3 |
| write data | PASS | cr-files: 210 entries; cr-pg: `20000 5fe1e74d…`; cr-redis: `2000 71a55306…` |
| archives and a backup after the writes | PASS | one council backup, an archive of every volume |
| late writes | PASS | a table, a key, a file and an app, 267 s after the known data |
| destroy | PASS | three VMs powered off and deleted 3 s after the late writes |
| new machines | PASS | three VMs, booted in 25 s |
| install | PASS | node 1 keeps its name and identity; nodes 2 and 3 are new |
| council recover | PASS | the new node 1 leads the recovered council on epoch 1 |
| enrol | PASS | nodes 2 and 3 joined with single-use tokens |
| the late app is gone | PASS | `cr-late`, applied after the newest backup, isn't in the recovered council |
| cr-one: its home came back empty | INFO | the new node 1 started `cr-one` on a new, empty volume (it wrote a new marker) |
| cr-one: restore, marker | PASS | completed in 23.8 s; the marker as written |
| cr-files: restore | PASS | completed in 42.0 s |
| cr-redis: restore | PASS | completed in 14.5 s |
| cr-pg: restore | PASS | completed in 56.9 s |
| cr-files: byte for byte | PASS | identical: 210 entries, 204 files, 27,268,769 bytes; `late.txt` absent |
| cr-pg: rows | PASS | `20000 5fe1e74db1d372b977d29493b1f68863`, as written |
| cr-pg: the late table is gone | PASS | |
| cr-redis: keys | PASS | `2000 71a55306145acef065c21bbdc6086d21`, as written |
| cr-redis: the late key is gone | PASS | |
| after the restore | INFO | `relish wtf`: 0 critical, 4 warning (cr-one's displaced empty volume, Pickle degraded on all three nodes); three voters, two identities retired |

The full table, with node names, is [`record.md`](2026-12-27-clean-machine-restore/record.md).

## Timings

The new cluster, from the power cut:

| Step | Took |
|---|---|
| create and boot three VMs | 25 s |
| install the release, the master key and the configuration | 12 s |
| `relish council backups --from` | under 1 s |
| `relish council recover --from` (download, unseal, write) | 3 s |
| start the recovered node until it leads | 2 s |
| enrol and start the two new nodes | 7 s |
| **from the power cut to the last app's data checked** | **203 s** |

Each app (`relish snapshot list --from` took under a second every time):

| App | Archive | Plain download by the target | Restore: requested to completed | Completed to running | Running to first good read |
|---|---|---|---|---|---|
| `cr-one` | 349 B | 1.4 ms | 23.8 s | 5 s | under 1 s |
| `cr-files` | 16.0 MiB | 41 ms | 42.0 s | under 1 s | under 1 s |
| `cr-redis` | 24 KiB | 2.0 ms | 14.5 s | under 1 s | under 1 s |
| `cr-pg` | 6.1 MiB | 22 ms | 56.9 s | under 1 s | under 1 s |

The phases, from a 1 s poll of `relish move status`
([`phases-*.json`](2026-12-27-clean-machine-restore/phases-cr-pg.json)),
show where a restore's time goes. For `cr-pg`: requested, then prepared at
+30.4 s, source-fenced +31.5 s, state-ready +35.7 s (the target had
downloaded, checked and unpacked the archive), activation-authorised +36.7 s,
active +52.7 s (PostgreSQL's image pulled and its container started on the
new node), completed +56.0 s. From source-fenced to state-ready, which
covers the download, the checks and the unpacking, took 2 to 4 s for every
archive; the bucket is on the same Mac, so the plain download is
milliseconds, and real object stores will be slower. The waits around them
are the cluster's own: up to 30 s before the target took the restore (the
first finding below), and the container start. "Completed to running" is
under a second for an app that was running when its home died: the replica
is already running when the move completes.

## Recovery point

What the cluster lost is what changed after the newest backup and archive.
Here that's the late writes, by design: the script waits for archives taken
after the known data, then writes once more and cuts the power within seconds.

| App | Newest archive taken | Power cut | Window |
|---|---|---|---|
| `cr-one` | 15:57:44Z | 15:57:49Z | 5 s |
| `cr-files` | 15:57:28Z | 15:57:49Z | 21 s |
| `cr-redis` | 15:57:28Z | 15:57:49Z | 21 s |
| `cr-pg` | 15:57:21Z | 15:57:49Z | 28 s |
| the council | 15:57:21Z | 15:57:49Z | 28 s |

In general the window is anything up to `interval_secs` plus the time a sweep
takes to upload, for each volume and for the council separately: a cluster
lost just before its next sweep loses nearly a whole interval. The archives
of one sweep are a few seconds apart, so different apps come back from
slightly different moments.

## Findings

1. **Archives of PostgreSQL's volume could never be restored.** The drill's
   first full run waited in vain for an archive of `cr-pg`: `relish snapshot
   list --from` listed every one as `manifest_mismatch`. A volume whose mount
   path has several segments is stored under one escaped key segment
   (`var%2Flib…`), which the object store library escapes again
   (`var%252Flib…`); the reader compared escaped key parts with the
   unescaped slug, and turned stored keys back into paths with `Path::from`,
   which escapes once more. Every test used `/data`, where both spellings
   agree. Fixed in `12b7d9150` (`Path::parse` for stored keys, escaped parts
   compared with escaped parts), with a test that exports, lists and
   restores `/var/lib/postgresql/data`. It never shipped: archives you can
   read back are new in 0.4.2.
2. **A new machine can't start the old cluster without a node identity.**
   Bun refuses to start with `require_mtls` and no identity, and only a
   running member issues one. The quickstart's bootstrap directory keeps
   node 1's identity, so the drill's first new machine took node 1's name.
   A cluster built with `relish init` keeps node 1's identity only on node
   1, so an operator who loses every machine and kept only the master key
   and the root CA backup has no way to start it: nothing in `relish` signs
   a node certificate offline from the root backup. The manual's new
   "Restoring onto a clean machine" section says to keep node 1's identity
   directory off the cluster. Whether `relish` should mint a recovery
   identity from the root backup is a question for the maintainer.
3. **A volume app whose home's name comes back starts on an empty volume.**
   The recovered council still names node 1 as `cr-one`'s home, the new
   first machine has that name, so the app starts there at once on a new,
   empty volume. Nothing is lost (the archive is in the bucket, and the empty
   volume is kept as `/data.move-displaced-m1`, which `relish volumes` and
   `relish wtf` report as orphaned), but until someone restores it the app
   runs on nothing. The manual says so and gives the stop, restore, apply
   sequence the drill ran. Apps whose homes' names don't return wait, as
   they should.
4. **A restore waits up to 30 s before its target takes it.** The first
   restore onto each node stayed `requested` for 30.4 s (`cr-files`,
   `cr-pg`) or 10.5 s (`cr-one`), the second onto node 2 for 2.1 s. Why
   the target takes that long to report `prepared` isn't clear yet; it
   doesn't affect correctness, but it's most of a small restore's time.
5. **`relish snapshot list --from` labels its errors "council recover
   failed".** It reuses `RelishError::Recovery`, so an unreachable bucket
   says `error: council recover failed: object store: ...` for a command that
   has nothing to do with the council. Cosmetic; not fixed here.

The script itself needed several runs to get right, none of which changed a
verdict about Reliaburger: macOS's Bash 3.2 has no associative arrays and
fails `set -u` on empty arrays; SeaweedFS's sockets overflow macOS's 104-byte
limit under `$TMPDIR`; a quickstart node's volumes directory already holds
the demo app's identity mount, so Btrfs goes beside it; `wait` with no
arguments waited for the object store's supervisor; the new VMs' address is
on `eth0`; and in one run a new VZ VM never printed to its console and was
restarted once, as quickstart's own watchdog does (the script now does that
after 60 s of silence).

## What wasn't tested

- **Hardware and the appliance.** Lima VMs on one Mac, not the QEMU
  appliance lab or the Wyses: the restore code isn't in any appliance image
  yet, and the plan asks for the Studio's Lima VMs.
- **A release candidate.** `--base-url` and `--qualified-digest` fetch and
  check a candidate's `relish` and pass `--release-mirror` to setup, as the
  SSH lane does; this run used development binaries, so that path waits for
  the first 0.4.2 candidate.
- **A server cluster.** Only a quickstart cluster; a cluster built with
  `relish init` would hit finding 2.
- **Real object stores and large volumes.** The bucket was on loopback and the
  largest archive 16 MiB; download time on S3 or GCS, and archives of
  gigabytes, aren't measured here.
- **A person's time.** The 203 s is the script's; an operator reading the
  manual, provisioning machines and typing commands takes longer.
- **Archives from another release** (the plan's question 10): both clusters
  ran the same build.
