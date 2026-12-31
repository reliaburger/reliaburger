# Homepage job-throughput recording, v0.4.2

31 December 2026, 12:36 to 12:40 GMT, on the Mac Studio (Apple M5 Max,
128 GiB, macOS 27.3). `jobs.cast` and `report.json` are byte-for-byte the
homepage's `assets/job-throughput.cast` and `assets/job-throughput-report.json`
(`scripts/ci/test_job_demo.py` checks it). Each scenario's directory keeps its
`relish bench` report, terminal output and the recorder's observations.

| Scenario | Completed in 60 seconds | Rate | Failures | Retries |
|---|---:|---:|---:|---:|
| VM baseline (raw exits) | 957,818 | 15,963.6/s | 0 | n/a |
| Fresh containers (runc) | 1,255 | 20.9/s | 0 | 0 |
| Shared containers (shared-runc) | 473,000 | 7,883.3/s | 0 | 0 |
| Host jobs (process) | 769,000 | 12,816.7/s | 0 | 0 |

One run, not a median; the homepage's table still gives the v0.2.0 medians of
five rounds on the M2 Max laptop, so the two sets of rates aren't comparable.

## The host

No gate or soak was running. The tour's re-record had finished and its
cluster was destroyed before this one was built. Another agent's cargo test
(a placement test binary) was running on the host throughout, at up to a
quarter of one core, and the developer VM `reliaburger-test` and one other
agent's Lima VM were up. The 1-minute load average was 2.04 at the start
(12:36:07) and 5.07 at the end (12:40:12); sampled every 10 s, it stayed
between 2.04 and 5.16, about what the 0.4.1 recording saw (2.24 to 5.44)
with the VM's own four busy vCPUs on top.

Against the [0.4.1 recording](../2026-12-25-v0.4.1-job-throughput-recording/README.md),
on the same host and guest, the VM baseline is 0.6% faster (15,872.9/s
then), fresh containers 2.7% (1,222), shared containers 7.5% (7,333.3/s)
and host jobs 0.7% (764,000). The VM baseline runs no Reliaburger code, so
read these as one run of 0.4.2, not as a comparison between releases.

## Binaries

The published v0.4.2. Each binary below matches the release's `SHA256SUMS`:
the host's `relish` as installed, and the guest's two once
`relish setup --quickstart` had installed them:

- `relish-macos-aarch64` (host): `09e74b68e4d524ad4e23c3f13602b2af5766b8eb732cbac670288b50a2efc170`
- `relish-linux-aarch64` (guest, runs `relish bench`): `2d515ec07b18c559a683d9538bebb21364085e45329ab256e4e241026029baa9`
- `bun-linux-aarch64` (guest): `cc3248d4513f17e6030dd80aeae6bebd8bead144838c12850f611f51e0b2221a`
- BusyBox, the pinned image's (`public.ecr.aws/docker/library/busybox@sha256:9532d8c3…`), used by every
  scenario: `f19470457088612bc3285404783d9f93533d917e869050aca13a4139b937c0a5`

## Rig and method

1. The repository's `install.sh --install-only` with `RELIABURGER_VERSION=v0.4.2`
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
4. In the guest, as root, with the cluster's admin token and root CA in the
   environment (`RELIABURGER_TOKEN`, `RELIABURGER_CA_CERT`), and
   `scripts/demo/` copied from the post-release branch:

   ```sh
   python3 -I scripts/demo/record-job-bench.py \
     --host-binary /var/lib/reliaburger/cast/busybox \
     --service-url http://localhost/ \
     --observe-pid BUN_PID --observe-pid HELLO_HTTPD_PID \
     --observe-dir /var/lib/reliaburger/data --output /root/cast/rec
   ```

   The service is the quickstart's `hello` app through the node's ingress.
5. `relish local destroy --yes` and `relish uninstall --yes`.
