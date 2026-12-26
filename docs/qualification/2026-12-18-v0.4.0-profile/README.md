# Where the time goes in v0.4.0 (2026-12-18)

The release profile of v0.4.0, measured beside v0.3.3 in the same VM, in alternating rounds. It's evidence, not a gate: every rule below reports what it would flag, and each flagged line needs a sentence saying why (maintainer decision, 26 October 2026).

## Answer

**0.4.0 runs host jobs at 0.3.3's rate, and its idle Bun uses less CPU.** In the same VM, in alternating rounds, host jobs ran at 15,500 a second in both versions (ratio 1.000, interval 0.983–1.000), with the same start lag (p50 1 ms, p99 4 ms). Shared containers measured 7.2% lower (10,316.7 a second against 11,116.7, interval 0.913–0.971). But the raw-process calibration, which runs no Reliaburger code, fell 9.9% in the same rounds. Against its own raw rate, 0.4.0's shared-container scenario did slightly better (0.307 against 0.298), so the verdict is no clear change; the p99 start lag in that scenario went from 4 to 8 ms. No window failed a task. Under host jobs the time goes where it went in 0.3.3: the VM is about 60% busy, Bun's task-array leader tick and node sync take 10.6% of it and the async runtime 1.2%, and the helpers and BusyBox tasks take nearly all the rest. No host category moved more than 0.5 points. Idle, Bun used 1.33% of a core against 1.63%, switched context 288 times a second against 312, and held 15.3 MiB more (193.3 MiB against 178.0 MiB). The rules flag three lines, and none is a regression. All three come from the idle profile, where Bun had only about 120 samples in 0.3.3 and about 100 in 0.4.0, so each point is about one sample. They move a few samples between categories while Bun's idle CPU went down.

Release log: on the same VM, 0.4.0 runs host jobs at 0.3.3's rate and shared containers level against the VM's own baseline; an idle Bun uses 1.3% of a core, down from 1.6%, and 15 MiB more memory.

## Compared with v0.3.3

Both versions ran in the same VM, in alternating rounds. Ratios are v0.4.0 over v0.3.3, with a 95% bootstrap interval over the rounds. The "vs raw" columns divide each scenario by the same version's raw-process rate, so a slower rig doesn't read as a slower release.

| Scenario | v0.3.3, median (range) | v0.4.0, median (range) | Ratio (interval) | Steady, before / after | vs raw, before / after | Verdict |
|---|---:|---:|---:|---:|---:|---|
| Raw VM processes (calibration) | 37,301.2 (33,797.5-37,351.2)/s | 33,605.8 (33,118.9-37,515.7)/s | 0.901 (0.901-1.004) | - | 1.000 / 1.000 | no clear change |
| Host jobs, default cap | 15,500.0 (15,500.0-15,500.0)/s | 15,500.0 (15,233.3-15,500.0)/s | 1.000 (0.983-1.000) | 15,881 (15,881-15,881) / 15,842 (15,842-15,842) | 0.416 / 0.461 | no clear change |
| Shared containers | 11,116.7 (10,883.3-11,300.0)/s | 10,316.7 (10,166.7-10,566.7)/s | 0.928 (0.913-0.971) | 11,737 (11,538-12,109) / 11,117 (11,017-11,216) | 0.298 / 0.307 | no clear change |

Idle cluster, no work (absolute numbers):

| Measure | v0.3.3 | v0.4.0 |
|---|---:|---:|
| Bun's CPU, share of one core | 1.63 (1.57-1.63)% | 1.33 (1.30-1.37)% |
| Bun's context switches a second | 312 (312-319) | 288 (287-291) |
| Bun's RSS, KiB | 182,268 (178,976-186,852) | 197,916 (197,536-197,968) |

Category shifts, host jobs, share of the VM (`perfcpu-host`):

| Category | v0.3.3 | v0.4.0 | Points |
|---|---:|---:|---:|
| idle (no runnable work) | 39.9% | 40.2% | +0.3 |
| Bun: GitOps loop | 0.0% | 0.0% | -0.0 |
| Bun: task ledger (group commit, fsync) | 0.1% | 0.1% | +0.0 |
| Bun: task-array leader tick and node sync | 10.4% | 10.6% | +0.2 |
| Bun: pool path, rest of ReusablePool::run (slots lock, timers, logs) | 0.0% | 0.0% | +0.0 |
| Bun: Raft core and log | 0.0% | 0.0% | -0.0 |
| Bun: agent loop and supervisor | 0.0% | 0.0% | +0.0 |
| Bun: API server | 0.0% | 0.0% | +0.0 |
| Bun: metrics (Mayo) | 0.0% | 0.0% | +0.0 |
| Bun: gossip (Mustard) | 0.0% | 0.0% | -0.0 |
| Bun: containers (Grill) | 0.1% | 0.1% | -0.0 |
| Bun: other Reliaburger code | 0.0% | 0.0% | +0.0 |
| Bun: async runtime (scheduler, timers, parking) | 1.1% | 1.2% | +0.1 |
| Bun: uncategorised (extend the map) | 0.0% | 0.0% | +0.0 |
| helper/child: clone3 (process creation) | 3.6% | 3.5% | -0.2 |
| helper/child: execve | 7.1% | 7.1% | -0.1 |
| helper/child: exit and address-space teardown | 6.7% | 6.9% | +0.2 |
| helper/child: page faults | 6.5% | 6.5% | -0.1 |
| helper: wait, poll, pipes and socket syscalls | 10.7% | 10.5% | -0.3 |
| helper: user space and other kernel | 2.2% | 2.3% | +0.0 |
| busybox task: user space and other kernel | 7.9% | 8.1% | +0.1 |
| relish (raw scenario spawner and bench client) | 0.0% | 0.0% | -0.0 |
| other processes and kernel threads | 3.4% | 3.0% | -0.5 |

Category shifts, idle cluster, share of Bun (`perfcpu-idle`):

| Category | v0.3.3 | v0.4.0 | Points |
|---|---:|---:|---:|
| Bun: GitOps loop | 0.8% | 1.0% | +0.2 |
| Bun: pool path, rest of ReusablePool::run (slots lock, timers, logs) | 0.8% | 1.0% | +0.2 |
| Bun: Raft core and log | 11.5% | 2.9% | -8.6 |
| Bun: agent loop and supervisor | 8.2% | 11.7% | +3.5 |
| Bun: API server | 8.2% | 14.6% | +6.4 |
| Bun: metrics (Mayo) | 10.7% | 12.6% | +2.0 |
| Bun: gossip (Mustard) | 0.0% | 1.0% | +1.0 |
| Bun: service discovery (Onion) | 0.0% | 1.0% | +1.0 |
| Bun: containers (Grill) | 31.1% | 30.1% | -1.1 |
| Bun: other Reliaburger code | 14.8% | 6.8% | -8.0 |
| Bun: async runtime (scheduler, timers, parking) | 13.9% | 16.5% | +2.6 |
| Bun: uncategorised (extend the map) | 0.0% | 1.0% | +1.0 |

### Would flag

The rules don't gate a release yet (maintainer decision, 26 October 2026). Each line below needs a sentence saying why, in place of its *Explanation*.

- **explain**, category-move: Bun: Raft core and log (idle cluster, share of Bun). 11.5% to 2.9%, -8.6 points. *Explanation: about 14 samples to 3 in a profile of roughly 120 and 100. A single-node idle cluster has no Raft traffic beyond its own ticks, and Bun's idle CPU fell overall (1.63% to 1.33% of a core). This is sampling noise or less idle Raft work, not a cost anywhere else.*
- **explain**, category-move: Bun: API server (idle cluster, share of Bun). 8.2% to 14.6%, +6.4 points. *Explanation: about 10 samples to 15, which the profile can't tell from noise. In absolute terms it's under 0.2% of one core: Bun's whole idle CPU went down.*
- **explain**, category-move: Bun: other Reliaburger code (idle cluster, share of Bun). 14.8% to 6.8%, -8.0 points. *Explanation: about 18 samples to 7. This is the catch-all category, and 0.4.0's code moved between modules, so some frames now land in named categories (gossip, Onion, uncategorised each gained one sample). No cost was added: Bun's idle CPU went down.*

## Rates

### v0.3.3 (previous)

| Scenario | Rate, median (range) | Steady 15-58 s | VM CPU busy | Bun's CPU | Start lag p50 / p99 | Usable windows, task failures |
|---|---:|---:|---:|---:|---:|---|
| Raw VM processes (calibration) | 37,301.2 (33,797.5-37,351.2)/s | - | 91% | 0.01 cores | - | 3 of 3, 0 |
| Host jobs, default cap | 15,500.0 (15,500.0-15,500.0)/s | 15,881/s | 59% | 0.48 cores | 1 / 4 ms | 3 of 3, 0 |
| Shared containers | 11,116.7 (10,883.3-11,300.0)/s | 11,737/s | 94% | 0.50 cores | 1 / 4 ms | 3 of 3, 0 |

Idle cluster: Bun used 1.63% of one core (median of 3), 312 context switches a second, RSS 178.0 MiB.

### v0.4.0 (candidate)

| Scenario | Rate, median (range) | Steady 15-58 s | VM CPU busy | Bun's CPU | Start lag p50 / p99 | Usable windows, task failures |
|---|---:|---:|---:|---:|---:|---|
| Raw VM processes (calibration) | 33,605.8 (33,118.9-37,515.7)/s | - | 91% | 0.01 cores | - | 3 of 3, 0 |
| Host jobs, default cap | 15,500.0 (15,233.3-15,500.0)/s | 15,842/s | 63% | 0.50 cores | 1 / 4 ms | 3 of 3, 0 |
| Shared containers | 10,316.7 (10,166.7-10,566.7)/s | 11,117/s | 93% | 0.47 cores | 1 / 8 ms | 3 of 3, 0 |

Idle cluster: Bun used 1.33% of one core (median of 3), 288 context switches a second, RSS 193.3 MiB.

## Where the time goes

v0.3.3, host jobs, share of the VM (`perfcpu-host`, 39,920 samples):

| Category | Share | µs per task |
|---|---:|---:|
| idle (no runnable work) | 39.9% | 103.1 |
| Bun: GitOps loop | 0.0% | 0.0 |
| Bun: task ledger (group commit, fsync) | 0.1% | 0.1 |
| Bun: task-array leader tick and node sync | 10.4% | 26.8 |
| Bun: Raft core and log | 0.0% | 0.1 |
| Bun: agent loop and supervisor | 0.0% | 0.1 |
| Bun: API server | 0.0% | 0.1 |
| Bun: metrics (Mayo) | 0.0% | 0.1 |
| Bun: gossip (Mustard) | 0.0% | 0.0 |
| Bun: containers (Grill) | 0.1% | 0.2 |
| Bun: other Reliaburger code | 0.0% | 0.0 |
| Bun: async runtime (scheduler, timers, parking) | 1.1% | 2.9 |
| helper/child: clone3 (process creation) | 3.6% | 9.4 |
| helper/child: execve | 7.1% | 18.3 |
| helper/child: exit and address-space teardown | 6.7% | 17.2 |
| helper/child: page faults | 6.5% | 16.9 |
| helper: wait, poll, pipes and socket syscalls | 10.7% | 27.7 |
| helper: user space and other kernel | 2.2% | 5.7 |
| busybox task: user space and other kernel | 7.9% | 20.5 |
| relish (raw scenario spawner and bench client) | 0.0% | 0.1 |
| other processes and kernel threads | 3.4% | 8.9 |

v0.3.3, idle cluster, share of Bun (`perfcpu-idle`, 39,920 samples):

| Category | Share |
|---|---:|
| Bun: GitOps loop | 0.8% |
| Bun: pool path, rest of ReusablePool::run (slots lock, timers, logs) | 0.8% |
| Bun: Raft core and log | 11.5% |
| Bun: agent loop and supervisor | 8.2% |
| Bun: API server | 8.2% |
| Bun: metrics (Mayo) | 10.7% |
| Bun: containers (Grill) | 31.1% |
| Bun: other Reliaburger code | 14.8% |
| Bun: async runtime (scheduler, timers, parking) | 13.9% |

v0.4.0, host jobs, share of the VM (`perfcpu-host`, 39,920 samples):

| Category | Share | µs per task |
|---|---:|---:|
| idle (no runnable work) | 40.2% | 102.0 |
| Bun: task ledger (group commit, fsync) | 0.1% | 0.2 |
| Bun: task-array leader tick and node sync | 10.6% | 26.9 |
| Bun: pool path, rest of ReusablePool::run (slots lock, timers, logs) | 0.0% | 0.0 |
| Bun: Raft core and log | 0.0% | 0.1 |
| Bun: agent loop and supervisor | 0.0% | 0.1 |
| Bun: API server | 0.0% | 0.1 |
| Bun: metrics (Mayo) | 0.0% | 0.1 |
| Bun: containers (Grill) | 0.1% | 0.2 |
| Bun: other Reliaburger code | 0.0% | 0.0 |
| Bun: async runtime (scheduler, timers, parking) | 1.2% | 3.1 |
| Bun: uncategorised (extend the map) | 0.0% | 0.0 |
| helper/child: clone3 (process creation) | 3.5% | 8.9 |
| helper/child: execve | 7.1% | 17.9 |
| helper/child: exit and address-space teardown | 6.9% | 17.4 |
| helper/child: page faults | 6.5% | 16.5 |
| helper: wait, poll, pipes and socket syscalls | 10.5% | 26.5 |
| helper: user space and other kernel | 2.3% | 5.7 |
| busybox task: user space and other kernel | 8.1% | 20.5 |
| relish (raw scenario spawner and bench client) | 0.0% | 0.1 |
| other processes and kernel threads | 3.0% | 7.5 |

v0.4.0, idle cluster, share of Bun (`perfcpu-idle`, 39,920 samples):

| Category | Share |
|---|---:|
| Bun: GitOps loop | 1.0% |
| Bun: pool path, rest of ReusablePool::run (slots lock, timers, logs) | 1.0% |
| Bun: Raft core and log | 2.9% |
| Bun: agent loop and supervisor | 11.7% |
| Bun: API server | 14.6% |
| Bun: metrics (Mayo) | 12.6% |
| Bun: gossip (Mustard) | 1.0% |
| Bun: service discovery (Onion) | 1.0% |
| Bun: containers (Grill) | 30.1% |
| Bun: other Reliaburger code | 6.8% |
| Bun: async runtime (scheduler, timers, parking) | 16.5% |
| Bun: uncategorised (extend the map) | 1.0% |

Flamegraphs (hover a frame for its name and share):

- [`flamegraphs/candidate-host-offcpu-bun.svg`](flamegraphs/candidate-host-offcpu-bun.svg)
- [`flamegraphs/candidate-host-offcpu-helpers.svg`](flamegraphs/candidate-host-offcpu-helpers.svg)
- [`flamegraphs/candidate-host-oncpu-bun.svg`](flamegraphs/candidate-host-oncpu-bun.svg)
- [`flamegraphs/candidate-host-oncpu-vm.svg`](flamegraphs/candidate-host-oncpu-vm.svg)
- [`flamegraphs/candidate-idle-oncpu-bun.svg`](flamegraphs/candidate-idle-oncpu-bun.svg)
- [`flamegraphs/diff-host-oncpu-vm.svg`](flamegraphs/diff-host-oncpu-vm.svg)
- [`flamegraphs/diff-idle-oncpu-bun.svg`](flamegraphs/diff-idle-oncpu-bun.svg)
- [`flamegraphs/previous-host-offcpu-bun.svg`](flamegraphs/previous-host-offcpu-bun.svg)
- [`flamegraphs/previous-host-offcpu-helpers.svg`](flamegraphs/previous-host-offcpu-helpers.svg)
- [`flamegraphs/previous-host-oncpu-bun.svg`](flamegraphs/previous-host-oncpu-bun.svg)
- [`flamegraphs/previous-host-oncpu-vm.svg`](flamegraphs/previous-host-oncpu-vm.svg)
- [`flamegraphs/previous-idle-oncpu-bun.svg`](flamegraphs/previous-idle-oncpu-bun.svg)

`perf sched latency` and the probe's grant-cycle timeline:

- [`raw/previous/perf/perfsched-host.latency.txt`](raw/previous/perf/perfsched-host.latency.txt)
- [`raw/previous/perf/probe-host.timeline.txt`](raw/previous/perf/probe-host.timeline.txt)
- [`raw/candidate/perf/perfsched-host.latency.txt`](raw/candidate/perf/perfsched-host.latency.txt)
- [`raw/candidate/perf/probe-host.timeline.txt`](raw/candidate/perf/probe-host.timeline.txt)

## The rig

| Item | Value |
|---|---|
| Host | Mac17,14, Apple M5 Max, 18 cores, 128 GiB, macOS 27.2 (Darwin 27.2.0) |
| VM | `rb-profile-345dfe5e`, Lima 2.2.1, VZ, 4 vCPU, 8 GiB, 60 GiB disk, template:ubuntu-24.04, no mounts, made for this run and deleted after |
| Guest | Ubuntu 24.04.5 LTS aarch64, Linux 6.8.0-142-generic, runc version 1.5.2, perf version 6.8.12 |
| BusyBox | Ubuntu's `busybox-static`, SHA-256 `52151e7f322f926b64049cdaa1410dc3ea6485525e0624b05813791c219ae933` |
| Previous | v0.3.3, commit `dd0337ada22cdeff1bad3b5b2fdbe8a957bd14dc`, from `https://github.com/reliaburger/reliaburger/releases/download/v0.3.3`; `bun` `23adb27bbf101b0c0068beb5918f346ce166b190fb6282f1ffe4709a76740087`, `relish` `ad47433ba5ad6a8c09ff7de2e011461b9343c929abfcf04d1c39d91f4f93f5a5` |
| Previous, profiling build | artefact profiling-build-dd0337ada22cdeff1bad3b5b2fdbe8a957bd14dc-1 of build run 46025099701 |
| Candidate | v0.4.0, commit `827c2b50e8ce167b2911cc2e9ac0e76cab30066e`, from `https://github.com/reliaburger/reliaburger/releases/download/v0.4.0`; `bun` `48d454b84b24a2cd6fadcf84cef26a2b4b10887efecbd8d9b7e9bc4193d10361`, `relish` `6954d13efa3bbb61ebd74c56629b2e98ca1de8fee33d205de18edd5d1d052048` |
| Candidate, profiling build | artefact profiling-build-827c2b50e8ce167b2911cc2e9ac0e76cab30066e-1 of build run 50315769304 |
| Qualified digest | `7ecc51b125b0ce56a2ddae800289b00c7560b4364278c43115eb7b8653fefd82` (candidate.json) |
| Scenarios | raw,host,shared,idle; 60 s windows, the `relish bench` defaults otherwise, beside a 500m BusyBox web app on a fresh single-node cluster |

### Host load

The 1-minute load and the count of `rustc` and `cargo` processes on the host, at the start and end of every session. No round is thrown away for load: on a busy Mac every round would be. The alternating rounds take the noise instead.

| Session | Load before | Load after | Compilers seen |
|---|---:|---:|---:|
| previous r1 | 2.39 | 2.04 | 0 |
| candidate r1 | 1.88 | 2.48 | 0 |
| candidate r2 | 2.29 | 2.21 | 0 |
| previous r2 | 2.19 | 2.28 | 0 |
| previous r3 | 2.32 | 2.60 | 0 |
| candidate r3 | 2.97 | 2.30 | 0 |
| previous perf | 2.30 | 2.08 | 0 |
| candidate perf | 2.22 | 2.08 | 0 |

Sampled every 10 s: load 1.35 to 4.73 (median 2.95), compilers running in 0 of 293 samples.

### Wall time

Estimated 69 min before the run; it took 48 min. 3 rounds per version.

## Reproduce

```sh
scripts/release/qualify-profile.sh --candidate https://github.com/reliaburger/reliaburger/releases/download/v0.4.0 --qualified-digest 7ecc51b125b0ce56a2ddae800289b00c7560b4364278c43115eb7b8653fefd82 --previous v0.3.3
```

## Files

| Path | What |
|---|---|
| `metadata.tsv`, `host-load.tsv` | What the script knew about the run, and the host's load |
| `summary.json`, `comparison.json` | Every window's numbers, and the comparison with its findings |
| `raw/LABEL/rN/` | One rate session: bench reports and progress, CPU snapshots, `vmstat`, `batch-status`, `binaries.txt` |
| `raw/LABEL/perf/` | The profiling session: folded stacks, top frames, category tables, `perf sched latency`, the probe timeline |
| `flamegraphs/` | On-CPU and off-CPU flamegraphs, and the differential ones |
