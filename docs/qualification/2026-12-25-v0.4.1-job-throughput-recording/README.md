# Homepage job-throughput recording, v0.4.1

25 December 2026, 23:59 GMT to 00:04 on 26 December, on the Mac Studio
(Apple M5 Max, 128 GiB, macOS 27.3). `jobs.cast` and `report.json` are
byte-for-byte the homepage's `assets/job-throughput.cast` and
`assets/job-throughput-report.json` (`scripts/ci/test_job_demo.py` checks
it). Each scenario's directory keeps its `relish bench` report, terminal
output and the recorder's observations.

| Scenario | Completed in 60 seconds | Rate | Failures | Retries |
|---|---:|---:|---:|---:|
| VM baseline (raw exits) | 952,373 | 15,872.9/s | 0 | n/a |
| Fresh containers (runc) | 1,222 | 20.4/s | 0 | 1 |
| Shared containers (shared-runc) | 440,000 | 7,333.3/s | 0 | 0 |
| Host jobs (process) | 764,000 | 12,733.3/s | 0 | 0 |

One run, not a median; the homepage's table still gives the v0.2.0 medians of
five rounds on the M2 Max laptop, so the two sets of rates aren't comparable.

## The host

The recorder held `~/.reliaburger/quiet.lock` and `rb-wt/QUIET` said what was
recording, from before the tour's re-record (23:45) until this cluster was
destroyed at 00:04:46. No build, test, soak or power-cut endurance run of
ours was running. The developer VM `reliaburger-test` was running but idle.
The 1-minute load average was 2.24 at the start (23:59:39) and 4.94 at the
end (00:03:46); sampled every 10 s, it stayed between 2.24 and 5.44, the
VM's own four busy vCPUs on top of a quiet host.

Against the [0.4.0 recording](../2026-12-18-v0.4.0-job-throughput-recording/README.md),
on the same host and guest, the VM baseline is 0.7% faster (15,760.9/s
then), shared containers 3.3% slower (7,583.3/s) and host jobs the same
within one run's noise (765,000). Fresh containers nearly doubled, 1,222
against 617. 0.4.1 sets up a container's network with 7 commands where 0.4.0
ran 21 ([#925](https://github.com/reliaburger/reliaburger/issues/925)),
the likeliest cause, though one run doesn't show it. The VM baseline runs
no Reliaburger code, so read these as one run of 0.4.1, not as a comparison
between releases.

## Binaries

The published v0.4.1. The host's `relish` was checked against the release's
`SHA256SUMS`, and the guest's two against the same file once
`relish setup --quickstart` had installed them:

- `relish-macos-aarch64` (host): `dc8e85d650fbaea7f4310194075cc976975f79707f39f6e448d4c89931713106`
- `relish-linux-aarch64` (guest, runs `relish bench`): `e2b06bda9279333a2adf78c25bb5a288e62db1e19f9672d6ae18058836d8674c`
- `bun-linux-aarch64` (guest): `167a7d83b743fa2cde94fb1a73bf3ea98406ef102f0ad6f893de225eef6efd44`
- BusyBox, the pinned image's (`public.ecr.aws/docker/library/busybox@sha256:9532d8c3…`), used by every
  scenario: `f19470457088612bc3285404783d9f93533d917e869050aca13a4139b937c0a5`

## Rig and method

1. The repository's `install.sh --install-only` with `RELIABURGER_VERSION=v0.4.1`
   into a throwaway `RELIABURGER_HOME`, then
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
