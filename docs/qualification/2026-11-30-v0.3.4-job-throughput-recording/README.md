# Homepage job-throughput recording, v0.3.4

30 November 2026, 03:21–03:26 GMT, on the quiet Mac Studio (Apple M5 Max,
128 GiB, macOS 27.2). `jobs.cast` and `report.json` are byte-for-byte the
homepage's `assets/job-throughput.cast` and `assets/job-throughput-report.json`
(`scripts/ci/test_job_demo.py` checks it). Each scenario's directory keeps its
`relish bench` report, terminal output and the recorder's observations.

| Scenario | Completed in 60 seconds | Rate | Failures | Retries |
|---|---:|---:|---:|---:|
| VM baseline (raw exits) | 953,233 | 15,887.2/s | 0 | n/a |
| Fresh containers (runc) | 623 | 10.4/s | 0 | 1 |
| Shared containers (shared-runc) | 454,000 | 7,566.7/s | 0 | 0 |
| Host jobs (process) | 767,000 | 12,783.3/s | 0 | 0 |

One run, not a median; the homepage's table still gives the v0.2.0 medians of
five rounds on the M2 Max laptop, so the two sets of rates aren't comparable.

## The host

The recorder held `~/.reliaburger/quiet.lock` from 03:12:01 to 03:26:17,
taken once no build or test ran on the Mac, so the power-cut endurance runs
(#2067) paused at their next step and stayed paused (one had finished its
24 hours at 03:06). The 0.3.4 tour recording had finished and its cluster
was destroyed before the lock was taken, and the developer VM
`reliaburger-test` was stopped. The recording started once every paused run
had stopped its cluster and the 1-minute load average was under 3: 2.15 at
the start (03:21:47) and 4.19 at the end (03:25:57); sampled every 10 s, it
stayed between 2.15 and 5.31, the VM's own four busy vCPUs.

Against the [0.3.3 recording](../2026-11-28-v0.3.3-job-throughput-recording/README.md),
on the same host and guest, host jobs are 3.8% faster (12,316.7/s then),
shared containers 2.5% (7,383.3/s), the VM baseline 0.7% (15,774.5/s), and
fresh containers the same within one run's noise (10.4/s, 624 then, with one
accepted retry here against two). The VM baseline runs no Reliaburger code,
so read these as one run of 0.3.4, not as a comparison between releases; the
release-to-release comparison is the profile
([releasing step 9](../../releasing.md#staging-a-candidate)). These rates are
still below 0.2.8's recording (21,388/s VM baseline, 18.0/s fresh, 9,617/s
shared and 13,100/s host jobs), as 0.3.1's to 0.3.3's were
([#2209](https://github.com/reliaburger/reliaburger/issues/2209)); the 0.3.3
recording explains why the guest, not Reliaburger, is the likely cause, and the
[same-guest record](../2026-12-22-v0.2.8-v0.3.1-same-guest-job-throughput/README.md) shows it is.

## Binaries

The published v0.3.4. The host's `relish` was checked against the release's
`SHA256SUMS`; `relish setup --quickstart` checked the guest's two against the
release's signed manifest as it installed them:

- `relish-macos-aarch64` (host): `c3cd465f7da573d98cb51bd31249fa70aa68f7b81ffd5e0659514fa10d624d39`
- `relish-linux-aarch64` (guest, runs `relish bench`): `6258b14c9b56ab636384d76b3fce9d59fd9a0cab34e1898eabf9aa43fda1443b`
- `bun-linux-aarch64` (guest): `abd1f15ccfbf41369cac353439e68de362acb70b156cacd00c04ec48eea197c2`
- BusyBox, the pinned image's (`public.ecr.aws/docker/library/busybox@sha256:9532d8c3…`), used by every
  scenario: `f19470457088612bc3285404783d9f93533d917e869050aca13a4139b937c0a5`

## Rig and method

1. `install.sh --install-only` with `RELIABURGER_VERSION=v0.3.4` (the site still defaulted to v0.3.3) into a throwaway `RELIABURGER_HOME`, then
   `relish setup --quickstart --nodes 1 --yes`: one node, as the manual asks for a
   matched comparison.
2. The VM stopped with `relish local stop`, resized with
   `limactl edit --cpus 4 --memory 8` to the homepage rig's 4 vCPU / 8 GiB, and
   started with `relish local start`. Guest: Ubuntu 26.04.1 aarch64, Linux 7.0.
3. A one-second `relish bench --scenario jobs-vm-baseline --seconds 1` as root
   unpacked the pinned image into root's cache, and its BusyBox was copied to
   `/var/lib/reliaburger/cast/busybox`. node.toml `[process_workloads]`:
   `allowed_binaries` names that copy, and `mount_isolation = false`; Bun's unit
   changed from `--runtime runc` to `--runtime mixed`, then Bun restarted.
4. In the guest, as root, with an admin token and the cluster's root CA in the
   environment:

   ```sh
   python3 -I scripts/demo/record-job-bench.py \
     --host-binary /var/lib/reliaburger/cast/busybox \
     --service-url http://localhost/ \
     --observe-pid BUN_PID --observe-pid HELLO_HTTPD_PID \
     --observe-dir /var/lib/reliaburger/data --output /root/cast/rec
   ```

   The service is the quickstart's `hello` app through the node's ingress.
5. `relish local destroy --yes` and `relish uninstall --yes`.
