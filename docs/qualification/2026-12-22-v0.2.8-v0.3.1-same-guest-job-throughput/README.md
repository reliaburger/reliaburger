# Job throughput, v0.2.8 and v0.3.1 on the same guest

22 December 2026, 02:41–03:13 UTC, on the quiet Mac Studio (Apple M5 Max,
128 GiB, macOS 27.3, Lima 2.2.1). This answers
[#2209](https://github.com/reliaburger/reliaburger/issues/2209): 0.3.1's
homepage recording ran 22 to 28% below 0.2.8's, VM baseline included. Was
that Reliaburger, or the guest?

## Answer

**The guest.** On one guest image, the published 0.2.8 and 0.3.1 run all
four scenarios at the same rate, within 2.1%, and no gap is bigger than
the spread between one release's own runs. So the drop between the two
homepage recordings comes from the quickstart guest that 0.3.0 changed
(Ubuntu 24.04 with Linux 6.8 before, 26.04 with Linux 7.0 since), not from
Reliaburger.

| Scenario | v0.2.8, median (range) | v0.3.1, median (range) | Change |
|---|---:|---:|---:|
| VM baseline (raw exits) | 15,942.1/s (15,885.8–16,185.2) | 15,848.0/s (15,687.0–16,047.0) | −0.6% |
| Fresh containers (runc) | 13.0/s (12.9–13.0) | 12.9/s (12.9–12.9) | −0.8% |
| Shared containers (shared-runc) | 7,250.0/s (7,150.0–7,366.7) | 7,100.0/s (7,033.3–7,216.7) | −2.1% |
| Host jobs (process) | 12,550.0/s (12,350.0–12,600.0) | 12,516.7/s (12,250.0–12,633.3) | −0.3% |

Three runs each, alternating, 60 seconds per scenario. Every task succeeded:
no failures and no retries in any window.

This is the other half of the
[0.3.3 release profile](../2026-11-28-v0.3.3-profile/README.md), which held
the guest at Ubuntu 24.04 and found 0.3.3 running host jobs and shared
containers at 0.2.8's rate. Here the guest is 26.04, and the two releases
match again. The 0.2.8 and 0.3.1 recordings ran on the same Studio with the
same macOS, nine days apart; the guest is what changed between them, and the
VM baseline, which runs no Reliaburger code, fell with everything else.

### Why the rates are lower than both recordings

The VM baseline here is 15.9k a second, below both published recordings
([0.2.8's](../2026-11-12-v0.2.8-job-throughput-recording/README.md) 21.4k and
[0.3.1's](../2026-11-21-v0.3.1-job-throughput-recording/README.md) 16.7k).
It's a different rig on a different date: the VMs boot the guest image
directly under Lima with its `user-v2` network rather than through
`relish setup --quickstart`, macOS is a point release newer, and the host was
a little busier (below). Don't compare these absolute rates with any
recording. The point is that both releases ran on the same rig, the same
guest and the same night, and came out the same.

## Rig and method

[`run.sh`](run.sh) recorded everything here; its header says what it does.
In short:

1. v0.3.1's published guest image,
   `reliaburger-guest-ubuntu-26.04-20260927-aarch64.qcow2`
   (`d6aae77cfb870ff1c01814b0598f5b1d502fa9057ac3ccba8c51b62eebfdd05e`,
   checked against v0.3.1's `SHA256SUMS` and pinned by digest in
   [`vm.yaml`](vm.yaml)), became two Lima VMs at the homepage rig's
   4 vCPU / 8 GiB. Both report Ubuntu 26.04.1 aarch64, Linux 7.0.0-34 and
   the same guest package set ([`guest-rb2209-v028.txt`](guest-rb2209-v028.txt),
   [`guest-rb2209-v031.txt`](guest-rb2209-v031.txt)).

   Why not the quickstart? Each release's quickstart boots only the guest
   image its own release key signed, so it can't put 0.2.8 on 0.3.1's guest.
2. Each release's own `install.sh --install-only` put its `relish` in a
   throwaway `RELIABURGER_HOME` ([`install-v0.2.8.log`](install-v0.2.8.log),
   [`install-v0.3.1.log`](install-v0.3.1.log)), and that `relish setup --ssh`
   built a one-node cluster in its VM ([`setup-v0.2.8.log`](setup-v0.2.8.log),
   [`setup-v0.3.1.log`](setup-v0.3.1.log)).
3. In each VM, as the published recordings did: the pinned BusyBox copied to
   `/var/lib/reliaburger/cast/busybox`, `[process_workloads]` naming it with
   `mount_isolation = false` ([`node-v0.2.8.toml`](node-v0.2.8.toml),
   [`node-v0.3.1.toml`](node-v0.3.1.toml)), and Bun's unit switched from
   `--runtime runc` to `--runtime mixed`.
4. Six runs, alternating 0.2.8, 0.3.1, 0.2.8, 0.3.1, 0.2.8, 0.3.1. Each run
   started its VM, waited for Bun and the `hello` app, let the node settle
   for 60 seconds, ran the homepage recorder in the guest as root, and
   stopped the VM, so only one VM ran at a time:

   ```sh
   python3 -I scripts/demo/record-job-bench.py \
     --host-binary /var/lib/reliaburger/cast/busybox \
     --service-url http://127.0.0.1/ \
     --observe-pid BUN_PID --observe-pid HELLO_HTTPD_PID \
     --observe-dir /var/lib/reliaburger/data --output /root/cast/rec
   ```

   The recorder in `scripts/demo/` is unchanged from v0.2.8 to today.
5. A trap deleted both VMs and the throwaway homes at the end.

## The host

The script held `~/.reliaburger/quiet.lock` for the whole run
([`quiet-lock.out`](quiet-lock.out)) and wrote `rb-wt/QUIET`, so no build,
test, soak or other VM ran. [`host-load.log`](host-load.log) samples the
1-minute load average every 10 seconds: it stayed between 1.19 and 5.19,
with each run starting between 1.34 and 2.57 (each run's `run.txt`). The
published 0.3.1 recording started at 1.48.

## Binaries

The published releases. `run.sh` checked that `relish setup --ssh` installed
exactly these in each guest ([`binaries.txt`](binaries.txt)):

| Binary | v0.2.8 | v0.3.1 |
|---|---|---|
| `relish-macos-aarch64` (host) | `a94e3a0ee43dd4c1c2a37bab9f82a81d0d02306fc3711f9358a55e4935b1278d` | `38188ade1704b0cddf02a1508231f2c78cb21ee5da8e8d46a9bfd98201978534` |
| `relish-linux-aarch64` (guest, runs `relish bench`) | `546d297331cc895e0d11360cb001c8a8ae3b529e6dfed854767792b2828923ae` | `7f9218249e5710b11ad875cb4908b016cb68240b1df2d3f149f5153845c4168c` |
| `bun-linux-aarch64` (guest) | `8a212344a4ccfc8fdefeff608ec3e74ce4f6bcbbe51bccda0da4a99a51c5568b` | `e857f9d1873c984ec4c0fa3ebece5a18837db33fd6e25ad0d7fbb9874cf8b5b2` |

BusyBox, the pinned image's
(`public.ecr.aws/docker/library/busybox@sha256:9532d8c3…`), ran every
scenario: `f19470457088612bc3285404783d9f93533d917e869050aca13a4139b937c0a5`.

## What's here

- [`summary.md`](summary.md): every run's four rates and the medians.
- `run-N-vX.Y.Z/`: one directory per run. `run.txt` has its start and end
  times and load, `record.log` the recorder's output, `bun-journal.log` Bun's
  journal, `lima-start.log` the VM's boot, and `rec/` the recorder's own
  output, as in the published recordings: `report.json`, `jobs.cast` and,
  per scenario, the `relish bench` report, terminal output and observations.
- `lima-create-*.log`, `lima-start-*.log`: creating and first booting each VM.
- `run.sh`: the script that recorded it all.

Left out: the guest image itself (the published v0.3.1 release asset, named
above with its digest), the VMs' disks and the throwaway `RELIABURGER_HOME`s
with each cluster's keys, which the script deleted at the end. Two empty
`endpoint-*.txt` files are left out too: neither cluster needed an endpoint
override.
