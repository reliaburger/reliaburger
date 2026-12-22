# Homepage job-throughput recording, v0.3.6

12 December 2026, 22:01–22:06 GMT, on the quiet Mac Studio (Apple M5 Max,
128 GiB, macOS 27.2). `jobs.cast` and `report.json` are byte-for-byte the
homepage's `assets/job-throughput.cast` and `assets/job-throughput-report.json`
(`scripts/ci/test_job_demo.py` checks it). Each scenario's directory keeps its
`relish bench` report, terminal output and the recorder's observations.

| Scenario | Completed in 60 seconds | Rate | Failures | Retries |
|---|---:|---:|---:|---:|
| VM baseline (raw exits) | 975,612 | 16,260.2/s | 0 | n/a |
| Fresh containers (runc) | 638 | 10.6/s | 0 | 0 |
| Shared containers (shared-runc) | 421,000 | 7,016.7/s | 0 | 0 |
| Host jobs (process) | 758,000 | 12,633.3/s | 0 | 0 |

One run, not a median; the homepage's table still gives the v0.2.0 medians of
five rounds on the M2 Max laptop, so the two sets of rates aren't comparable.

## The host

The recorder held `~/.reliaburger/quiet.lock` and `rb-wt/QUIET` said what was
recording, from before the recording started until the cluster was
destroyed at 22:06:11. No build, test, soak or power-cut endurance run was
running on the Mac, the developer VM `reliaburger-test` was idle (load
average 0.00), and the 0.3.6 tour hadn't started. The 1-minute load average
was 1.66 at the start (22:01:47) and 4.45 at the end (22:05:53); sampled
every 10 s, it stayed between 1.66 and 4.72, the VM's own four busy vCPUs.

Against the [0.3.5 recording](../2026-12-04-v0.3.5-job-throughput-recording/README.md),
on the same host and guest, the VM baseline is 0.9% faster (16,114.0/s
then), fresh containers the same within one run's noise (624 then, with one
accepted retry; none this time), shared containers 5.2% slower (7,400.0/s)
and host jobs 1.2% slower (767,000). The VM baseline runs no Reliaburger
code, so read these as one run of 0.3.6, not as a comparison between
releases; the release-to-release comparison is the profile
([releasing step 9](../../releasing.md#staging-a-candidate)). These rates are
still below 0.2.8's recording (21,388/s VM baseline, 18.0/s fresh, 9,617/s
shared and 13,100/s host jobs), as 0.3.1's to 0.3.5's were
([#2209](https://github.com/reliaburger/reliaburger/issues/2209)); the
[0.3.3 recording](../2026-11-28-v0.3.3-job-throughput-recording/README.md)
explains why the guest, not Reliaburger, is the likely cause, and the
[same-guest record](../2026-12-22-v0.2.8-v0.3.1-same-guest-job-throughput/README.md) shows it is.

## Binaries

The published v0.3.6. The host's `relish` was checked against the release's
`SHA256SUMS`, and the guest's two against the same file once
`relish setup --quickstart` had installed them:

- `relish-macos-aarch64` (host): `9154ee628df0a171930c1f5ba4753d8dddc86c61b6fdd21f39602b2f4a8b795a`
- `relish-linux-aarch64` (guest, runs `relish bench`): `3dbf5845be3cf508951e079cf74b723612fe4471d1fc807eb1313b96fcfe0087`
- `bun-linux-aarch64` (guest): `f447c27ab56f3edd148b6518be84a8b968a166901d10c34207357dbfc67cae8b`
- BusyBox, the pinned image's (`public.ecr.aws/docker/library/busybox@sha256:9532d8c3…`), used by every
  scenario: `f19470457088612bc3285404783d9f93533d917e869050aca13a4139b937c0a5`

## Rig and method

1. `install.sh --install-only` with `RELIABURGER_VERSION=v0.3.6` (the site still defaulted to v0.3.5) into a throwaway `RELIABURGER_HOME`, then
   `relish setup --quickstart --nodes 1 --yes` (ready in 67.8 s): one node, as
   the manual asks for a matched comparison.
2. The VM stopped with `relish local stop`, resized with
   `limactl edit --cpus 4 --memory 8` to the homepage rig's 4 vCPU / 8 GiB, and
   started with `relish local start`.
3. A one-second `relish bench --scenario jobs-vm-baseline --seconds 1` as root
   unpacked the pinned image into root's cache, and its BusyBox was copied to
   `/var/lib/reliaburger/cast/busybox`. node.toml `[process_workloads]`:
   `allowed_binaries` names that copy, and `mount_isolation = false`; Bun's unit
   changed from `--runtime runc` to `--runtime mixed`, then Bun restarted.
4. In the guest, as root, with an admin token and the cluster's root CA in the
   environment, and `scripts/demo/` copied from the post-release branch:

   ```sh
   python3 -I scripts/demo/record-job-bench.py \
     --host-binary /var/lib/reliaburger/cast/busybox \
     --service-url http://localhost/ \
     --observe-pid BUN_PID --observe-pid HELLO_HTTPD_PID \
     --observe-dir /var/lib/reliaburger/data --output /root/cast/rec
   ```

   The service is the quickstart's `hello` app through the node's ingress.
5. `relish local destroy --yes` and `relish uninstall --yes`.
