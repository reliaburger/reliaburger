# Jobs on three Wyse 3040s: eight hours of the throughput benchmark

On 1 December 2026, 08:50–16:49 GMT, we ran `relish bench`'s four job
scenarios on the three-Wyse lab cluster, and logged each node's memory,
disk, writes, CPU, temperature and clock every minute. The aim was to see
how the same benchmark the homepage records on a Mac VM behaves on real,
very small hardware over hours, not one minute.

The run had **31,357,281 accepted jobs, 0 failures and 0 retries**. Every
window was balanced across the three nodes. Nothing ran out of memory or
disk, and no node swapped.

The lab is described in the [Wyse 3040 lab record](../2026-11-20-wyse-3040.md).
This run used Phase 4's cluster, left up after the 30 November lab.

## The hardware

Three Dell Wyse 3040 thin clients:
- an Intel Atom x5-Z8350 (4 cores, 1.44 GHz base, 1.92 GHz burst);
- 2 GB RAM (1,875 MiB usable);
- 16 GB eMMC (14.7 GiB) with btrfs and zstd, 12.2 GB of it the root file system;
- passive cooling.

They're on a gigabit switch, with the Mac as their router on `10.77.0.0/24`.
They run the appliance image 2026.49.389, a lab build of the 0.3.5 train at
`1cc46fa`, with Ubuntu 26.04 and Linux 7.0.0-44.

## Throughput

### Against the Mac VM

The Mac figures are the [0.3.3 recording](../2026-11-28-v0.3.3-job-throughput-recording/README.md).
It's one node, a Lima VM with 4 vCPUs and 8 GiB on a Mac Studio (Apple M5
Max), one 60-second run per scenario. The Wyse figures are for the whole
three-node cluster (27 slots per node). We also give them per node, since
each Wyse has the same 4 cores as the VM.

| Scenario | Wyse cluster | Wyse per node | Mac VM, one node | Mac ÷ Wyse per node |
|---|---:|---:|---:|---:|
| VM baseline (raw exits, one node, no Reliaburger) | n/a | 936/s | 15,774/s | 17× |
| Fresh containers (runc) | 2.0–2.1/s | 0.69/s | 10.4/s | 15× |
| Shared containers (shared runc) | 1,279–1,298/s | 426–433/s | 7,383/s | 17× |
| Host jobs (process) | 1,703–1,773/s | 568–591/s | 12,317/s | 21× |

The Wyse ranges are the hour-long windows below. The VM baseline is the
median of five 60-second rounds on wyse-3 (934–944/s). It runs BusyBox
`true` in a loop with no Reliaburger code, so it measures the machine.

The Atom is about 17 times slower than an M5 Max core-for-core on that
baseline, and Reliaburger's scenarios scale with it. Shared containers sit
right on 17×, and fresh containers do a little better. Host jobs are the
one scenario that falls further behind: at 21×, they lose about a quarter
more to the Atom than the raw baseline does.

### Hour by hour

After five rounds of 60 s per scenario (fresh containers 1.4/s, shared
containers 650–667/s, host jobs 1,667/s), the run cycled one-hour windows:

| Window | Started (GMT) | Scenario | Accepted | Rate | Failures | Retries |
|---|---|---|---:|---:|---:|---:|
| w1 | 09:12 | Host jobs | 6,382,000 | 1,772.8/s | 0 | 0 |
| w2 | 10:12 | Shared containers | 4,673,000 | 1,298.1/s | 0 | 0 |
| w3 | 11:13 | Fresh containers | 7,499 | 2.08/s | 0 | 0 |
| w4 | 12:13 | Host jobs | 6,129,000 | 1,702.5/s | 0 | 0 |
| w5 | 13:13 | Shared containers | 4,635,000 | 1,287.5/s | 0 | 0 |
| w6 | 14:13 | Fresh containers | 7,374 | 2.05/s | 0 | 0 |
| w7 | 15:13 | Host jobs | 6,131,000 | 1,703.1/s | 0 | 0 |
| w8 | 16:13 | Shared containers (35 min) | 2,694,000 | 1,279.2/s | 0 | 0 |

The rates held over the eight hours. Host jobs fell 4% from the first hour
to the second, then held flat. Shared containers drifted down 1.5% over
three windows. Fresh containers moved by 1.7%, within the run-to-run
spread. The 60-second rounds give a lower rate than the hour-long windows
for shared containers (667/s against 1,288/s), and slightly for fresh ones
(1.4/s against 2.1/s). That's because a short run spends a larger share of
its time starting up and draining.

## Resources

Every node, every minute ([`resources.csv`](resources.csv)). The ticks under each chart
mark where an hour-long window starts: host jobs, then shared containers,
then fresh containers, repeating.

| Node | Memory available, lowest | Bun RSS | Root used | Swap | SoC temperature, highest | CPU 0 clock, median |
|---|---:|---:|---:|---:|---:|---:|
| wyse-1 | 1,083 MiB | 176–244 MiB | 699–827 MB | 0 | 75 °C | 1,680 MHz |
| wyse-2 | 988 MiB | 198–261 MiB | 730–860 MB | 0 | 81 °C | 1,360 MHz |
| wyse-3 | 1,121 MiB | 206–232 MiB | 698–821 MB | 0 | 71 °C | 1,680 MHz |

![Memory available per node](charts/memory-available.svg)

![Bun resident memory per node](charts/bun-rss.svg)

Bun stayed between 176 and 261 MiB, under the soak's targets (512 MiB
for the node serving the API, 384 MiB for the others), and didn't grow
across the run. More than half
of each node's 1,875 MiB was free throughout.

![Root file system used per node](charts/root-used.svg)

The root file system moved by about 130 MB and came back down as windows
ended, so there's no leak of bundles, logs or metrics over eight hours.

![eMMC writes per node](charts/emmc-writes.svg)

This chart is the run's main finding. Host jobs and shared containers wrote
about 130 MB a minute per node (7.9–8.4 GB an hour). Fresh containers wrote
540–650 MB a minute, 35.6 GB an hour, which is about 14 MB for each
container started. So an eMMC that runs fresh containers all day would take
about 850 GB of writes a day. The short spikes when a window ends are each
window's cleanup. The drop partway through each fresh-container hour, from
about 640 to 540 MB a minute, wasn't investigated.
[#2621](https://github.com/reliaburger/reliaburger/issues/2621) tracks it.
For comparison, the idle node's background writes are
[#2587](https://github.com/reliaburger/reliaburger/issues/2587).

![CPU busy per node](charts/cpu-busy.svg)

![I/O pressure per node](charts/io-pressure.svg)

CPU busy is user, nice, system, irq, softirq and steal time from
`/proc/stat`, not counting iowait. In every scenario it sat at 92–100%:
these runs are CPU-bound on the Atom. I/O pressure (the root cgroup's
`some` 60-second average) was 2.6–3.0% for host jobs and shared containers
and 8.2–8.8% for fresh containers. So even the fresh containers spend far
more time on the CPU than waiting on the disk.

![SoC temperature per node](charts/soc-temperature.svg)

![CPU 0 clock per node](charts/cpu0-clock.svg)

The units warmed from 51–61 °C to a plateau within the first hour.
wyse-2 ran about 6–10 °C hotter than the others and held a lower clock:
a median of 1,360 MHz, against 1,680 MHz on wyse-1 and wyse-3, and
1,280 MHz in the fresh-container hours. It took a slightly smaller share of
the jobs (30.8% of fresh containers in w3, against 34.6% on each of the
others) but stayed within the benchmark's ±20% balance. We didn't open it
up. It may simply sit where the airflow is worse. The temperature is
`thermal_zone4` (`soc_dts0`). The clock is `scaling_cur_freq` for CPU 0
at the moment of sampling.

## Where a fresh container's time goes

At 27 slots per node and 0.6–0.7 completions a second, each fresh
container is in flight for about 40 seconds. To see where that goes, we
sampled `ps` on wyse-1 every 0.2 s for 55 s during a 45-second
fresh-container run, which ran at 0.6/s per node
([`phases/`](phases/)). The average number of live processes in each role:

| Role | Average live |
|---|---:|
| `__process-owner` (Bun re-executed as `/proc/self/exe`, one per durable command) | 10.5 |
| `__process-exec-gate` | 1.4 |
| Network setup: `ip`, `nft`, `sysctl`, `ip netns exec` (live and exited) | about 1.7 |
| `runc … run`, the job itself | 0.38 |

The sample saw 940 distinct `__process-owner` processes, 913 of them
mutation commands, for about 54 executor instances. That's 17 to 27
durable commands per container that the sampling caught, and it misses the
shortest. Each command is its own fresh exec of the whole Bun binary, and
keeps its own intent records under
`instances/runc/bundles/.intents/records/<instance>/generations/<generation>/…/commands/`.
The BusyBox job itself is alive about 1% of the time. The rest is that
bookkeeping, which is what costs both the CPU and the 14 MB of writes per
container. [#2621](https://github.com/reliaburger/reliaburger/issues/2621)
tracks it for the train after 0.3.5.

The same 45 seconds' journal ([`phases/journal-wyse-1.txt.gz`](phases/journal-wyse-1.txt.gz))
also showed systemd-networkd configuring every container's veth with DHCP:
762 lines in 45 s, and `vtc-…: DHCP error: No such device` when a peer
moved into its namespace. The appliance's `80-wired.network` matches
`Type=ether`, which includes veths.
[#2620](https://github.com/reliaburger/reliaburger/issues/2620) fixes it in
0.3.5.

## The morning's drills

Before the jobs run, on the same cluster with six nginx replicas (three on
each of two nodes), with the maintainer's go-ahead:

- **Restart Bun on the leader, four times.** Each time another node took
  over as leader and the replicas came back. Two careful repeats measured
  31 s and 29 s to all six running, with status telling the truth
  throughout. The first try looked like a gap (wyse-1's replicas down for
  3½ minutes while status said healthy), and was filed as
  [#2608](https://github.com/reliaburger/reliaburger/issues/2608). wyse-2's
  journal then showed it had run those replicas within 20 s, so it wasn't a
  bug. A cluster test, `restarting_bun_on_the_leader_brings_its_replicas_back`,
  joins the 0.3.5 train as a guard. Events surviving a restart are
  [#1084](https://github.com/reliaburger/reliaburger/issues/1084).
- **Restart Bun on a follower.** Its replicas were placed again on another
  node in 2 s, and all six ran within 27 s.
- **Reboot a follower over SSH.** wyse-2's three replicas ran on wyse-3
  32 s later. wyse-2 was back and healthy at 128 s, and replicas didn't
  move back to it, as designed.
- **Fill the cluster.** Twelve replicas asking for a whole core each: nine
  were placed (three a node, the CPU limit), and the rest were refused
  with the node's free capacity in the reason. Nine replicas asking for
  450–500 MiB each: seven were placed, about 1,350 MiB allocatable per
  node. The partial scale-up was reported as `RolloutFailed … rolled
  back` though nothing was rolled back, which is
  [#2609](https://github.com/reliaburger/reliaburger/issues/2609).

## Binaries

- `relish` on the Mac, which ran the cluster scenarios: 0.3.5 (`1cc46fa`),
  built from the lab's commit, `651c43858f14b5e2b9d3774cca6a7d271a3dbd95089d7c18024e6c1baa739a7c`.
- `bun` on each node, from the image: 0.3.5 (`1cc46fa`),
  `37dfed47c244eeee81fcbb65b4134dce5b9b9a6c3b4255f0e9268b1cf961515d`.
- `relish` on wyse-3, which ran the VM baseline: the published v0.3.4
  `relish-linux-x86_64`, checked against the release's `SHA256SUMS`,
  `92db363cb42ee63f195b98154615cc018ca5b47853becf2ccbea6bab7efafcae`. The
  baseline runs no Reliaburger code, so its version doesn't matter.
- BusyBox, from the pinned image every scenario uses
  (`public.ecr.aws/docker/library/busybox@sha256:9532d8c3…`), copied for
  host jobs to `/var/lib/reliaburger/cast/busybox`:
  `786295804cdc6f04ce18325a96b2a7bf17ecc29d89fbb76d23b6f46370deb451`.

## Method

Changes to the nodes from the installed image, which the next reinstall
removes:

1. A systemd drop-in,
   `/etc/systemd/system/reliaburger.service.d/50-jobs-mixed.conf`, which
   starts Bun with `--runtime mixed` instead of the image's `--runtime
   runc`, so the host-jobs scenario has a process runtime.
2. `node.toml` `[process_workloads]` with
   `allowed_binaries = ["/var/lib/reliaburger/cast/busybox"]` and
   `mount_isolation = false`, as the manual's matched comparison asks.
3. nginx scaled down to one replica, so the benchmark had the nodes almost
   to itself.

From the Mac, a script ran:
- five rounds of 60 s per scenario: the VM baseline over SSH on wyse-3,
  the other three through the cluster;
- then hour-long windows cycling host jobs, shared containers and fresh
  containers until eight hours had passed.

Each run was `relish bench --scenario <scenario> --seconds <n> --report
<file>`, plus `--exec /var/lib/reliaburger/cast/busybox` for host jobs. The
reports and terminal output are in [`jobs/`](jobs/), and the script's log is
[`jobs.log`](jobs.log), with a memory, writes and disk snapshot of every node
between runs. It would have stopped if any root file system passed 85%.
Every report says `cleanup_verified: true`.

A second script took one sample per node every minute over SSH, from
`/proc/meminfo`, `/proc/diskstats`, `/proc/stat`, `df`, the thermal zone,
`cpufreq` and the root cgroup's pressure files. That's the
[`resources.csv`](resources.csv) the charts come from.
[`charts.py`](charts.py) redraws them:

```sh
python3 -I docs/qualification/2026-12-01-wyse-3040-jobs-throughput/charts.py
```

The Mac (the cluster's router and the benchmark's client) ran nothing else
heavy during the run.

## What this doesn't show

- **A comparison between releases.** The Mac numbers are 0.3.3 on a VM, and
  the Wyse numbers are a 0.3.5 lab build on bare metal. The table compares
  machines, not versions.
- **Per-file write attribution** for the fresh-container hours. The
  numbers are whole-device.
- **Whether the CPU in the fresh-container path is exec and start-up, or
  record writing and fsync.** The appliance doesn't ship `perf`.
- **Why wyse-2 runs hotter.**
