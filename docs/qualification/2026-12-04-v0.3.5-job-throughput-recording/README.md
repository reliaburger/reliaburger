# Homepage job-throughput recording, v0.3.5

4 December 2026, 07:24–07:28 GMT, on the quiet Mac Studio (Apple M5 Max,
128 GiB, macOS 27.2). `jobs.cast` and `report.json` are byte-for-byte the
homepage's `assets/job-throughput.cast` and `assets/job-throughput-report.json`
(`scripts/ci/test_job_demo.py` checks it). Each scenario's directory keeps its
`relish bench` report, terminal output and the recorder's observations.

| Scenario | Completed in 60 seconds | Rate | Failures | Retries |
|---|---:|---:|---:|---:|
| VM baseline (raw exits) | 966,839 | 16,114.0/s | 0 | n/a |
| Fresh containers (runc) | 624 | 10.4/s | 0 | 1 |
| Shared containers (shared-runc) | 444,000 | 7,400.0/s | 0 | 0 |
| Host jobs (process) | 767,000 | 12,783.3/s | 0 | 0 |

One run, not a median; the homepage's table still gives the v0.2.0 medians of
five rounds on the M2 Max laptop, so the two sets of rates aren't comparable.

## The host

The recorder held `~/.reliaburger/quiet.lock` from 07:21:12 to 07:29:06,
from before the cluster was set up until it was destroyed. No build, test,
soak or power-cut endurance run was running on the Mac, the developer VM
`reliaburger-test` was stopped, and the 0.3.5 tour hadn't started. The
1-minute load average was 0.97 at the start (07:24:10) and 4.14 at the end
(07:28:26); sampled every 10 s, it stayed between 0.97 and 4.80, the VM's
own four busy vCPUs.

Against the [0.3.4 recording](../2026-11-30-v0.3.4-job-throughput-recording/README.md),
on the same host and guest, the VM baseline is 1.4% faster (15,887.2/s
then), host jobs the same (767,000 both times), shared containers 2.2% slower (7,566.7/s) and fresh
containers the same within one run's noise (623 then, with one accepted
retry each time). The VM baseline runs no Reliaburger code, so read these as
one run of 0.3.5, not as a comparison between releases; the
release-to-release comparison is the profile
([releasing step 9](../../releasing.md#staging-a-candidate)). These rates are
still below 0.2.8's recording (21,388/s VM baseline, 18.0/s fresh, 9,617/s
shared and 13,100/s host jobs), as 0.3.1's to 0.3.4's were
([#2209](https://github.com/reliaburger/reliaburger/issues/2209)); the
[0.3.3 recording](../2026-11-28-v0.3.3-job-throughput-recording/README.md)
explains why the guest, not Reliaburger, is the likely cause, and the
[same-guest record](../2026-12-22-v0.2.8-v0.3.1-same-guest-job-throughput/README.md) shows it is.

## Binaries

The published v0.3.5. The host's `relish` was checked against the release's
`SHA256SUMS`, and the guest's two against the same file once
`relish setup --quickstart` had installed them:

- `relish-macos-aarch64` (host): `65f8046761210256bb8185fcfcd8c6239a9f6a233b9b40db28e887de663de6da`
- `relish-linux-aarch64` (guest, runs `relish bench`): `694e3df18251f4ed7530f9d6e280107b0aff30e67a5ef1f187c3efde7105d9b5`
- `bun-linux-aarch64` (guest): `4762491bdd2f63fe275120d440778e2cf5b0228a82f0dd3e7d151ff773e8324a`
- BusyBox, the pinned image's (`public.ecr.aws/docker/library/busybox@sha256:9532d8c3…`), used by every
  scenario: `f19470457088612bc3285404783d9f93533d917e869050aca13a4139b937c0a5`

## Rig and method

1. `install.sh --install-only` with `RELIABURGER_VERSION=v0.3.5` (the site still defaulted to v0.3.4) into a throwaway `RELIABURGER_HOME`, then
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
