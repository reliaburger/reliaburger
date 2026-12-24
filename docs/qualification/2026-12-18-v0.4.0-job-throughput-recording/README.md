# Homepage job-throughput recording, v0.4.0

18 December 2026, 17:17–17:22 GMT, on the Mac Studio (Apple M5 Max,
128 GiB, macOS 27.2). `jobs.cast` and `report.json` are byte-for-byte the
homepage's `assets/job-throughput.cast` and `assets/job-throughput-report.json`
(`scripts/ci/test_job_demo.py` checks it). Each scenario's directory keeps its
`relish bench` report, terminal output and the recorder's observations.

| Scenario | Completed in 60 seconds | Rate | Failures | Retries |
|---|---:|---:|---:|---:|
| VM baseline (raw exits) | 945,654 | 15,760.9/s | 0 | n/a |
| Fresh containers (runc) | 617 | 10.3/s | 0 | 0 |
| Shared containers (shared-runc) | 455,000 | 7,583.3/s | 0 | 0 |
| Host jobs (process) | 765,000 | 12,750.0/s | 0 | 0 |

One run, not a median; the homepage's table still gives the v0.2.0 medians of
five rounds on the M2 Max laptop, so the two sets of rates aren't comparable.

## The host

The recorder held `~/.reliaburger/quiet.lock` and `rb-wt/QUIET` said what was
recording, from before the recording started until the cluster was
destroyed at 17:21:41. No build, test, soak or power-cut endurance run of
ours was running; a `make ci` on the same branch had finished a few minutes
before, and the recording started once the 1-minute load average was under
4. The developer VM `reliaburger-test` was running but idle. The 1-minute
load average was 3.48 at the start (17:17:22) and 5.86 at the end
(17:21:32); sampled every 10 s, it stayed between 3.48 and 5.90, the VM's
own four busy vCPUs on top of a host that was a little busier than for
0.3.6's recording (1.66 at its start).

Against the [0.3.6 recording](../2026-12-12-v0.3.6-job-throughput-recording/README.md),
on the same host and guest, the VM baseline is 3.1% slower (16,260.2/s
then), fresh containers the same within one run's noise (638 then), shared
containers 8.1% faster (7,016.7/s) and host jobs 0.9% faster (758,000). The
VM baseline runs no Reliaburger code, so read these as one run of 0.4.0,
not as a comparison between releases.

## Binaries

The published v0.4.0. The host's `relish` was checked against the release's
`SHA256SUMS`, and the guest's two against the same file once
`relish setup --quickstart` had installed them:

- `relish-macos-aarch64` (host): `6f9ba56ece0e10864278a948ece7084b8bd689655b003b1789c869b6845e2874`
- `relish-linux-aarch64` (guest, runs `relish bench`): `6954d13efa3bbb61ebd74c56629b2e98ca1de8fee33d205de18edd5d1d052048`
- `bun-linux-aarch64` (guest): `48d454b84b24a2cd6fadcf84cef26a2b4b10887efecbd8d9b7e9bc4193d10361`
- BusyBox, the pinned image's (`public.ecr.aws/docker/library/busybox@sha256:9532d8c3…`), used by every
  scenario: `f19470457088612bc3285404783d9f93533d917e869050aca13a4139b937c0a5`

## Rig and method

1. The repository's `install.sh --install-only` with `RELIABURGER_VERSION=v0.4.0`
   (the site still defaulted to v0.3.6) into a throwaway `RELIABURGER_HOME`, then
   `relish setup --quickstart --nodes 1 --yes`: one node, as the manual asks
   for a matched comparison.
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
