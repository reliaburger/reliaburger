# Power cuts and reboots on a2eb9b67 (30 Dec 2026)

Release gate step 5's power-cut and reboot lanes ([releasing.md](../releasing.md#staging-a-candidate)), run by `qualify-power-cut-reboot.sh --commit a2eb9b67 --iterations 10`.

**Result: every lane passed 10 of 10.** No iteration needed the VM start retry.

## Environment

| Item | Value |
|---|---|
| Host | Apple M5 Max, macOS 27.3, limactl version 2.2.1 |
| VM | `rb-pcut-a2eb9b67`, created for this run from [`power-cut-vm.yaml`](https://github.com/reliaburger/reliaburger/blob/a2eb9b673f0a94872962ac45008e8b683a0b210b/scripts/release/power-cut-vm.yaml) with 4 vCPUs, 6 GiB memory, 6 GiB swap and a 40 GiB disk, and only the candidate checkout mounted, read-only, all checked from inside the guest |
| Guest | kernel 6.8.0-155-generic |
| Source | [`a2eb9b67`](https://github.com/reliaburger/reliaburger/commit/a2eb9b673f0a94872962ac45008e8b683a0b210b), a clean checkout of it |
| Time | 2026-12-30 13:05 GMT to 2026-12-30 13:25 GMT |

## Results

| Lane | Claim | Command | Runs | Failures | 95% bound (rule of three) | Per-iteration record |
|---|---|---|---|---|---|---|
| C03 | Exporter checkpoint and lock | `qualify-storage-power-cut.sh --fixture exporter --iterations 10` | 10 | 0 | < 30% | [power-cut-exporter](2026-12-30-power-cut-reboot/power-cut-exporter.md) |
| C11 | Lease stores | `qualify-storage-power-cut.sh --fixture leases --iterations 10` | 10 | 0 | < 30% | [power-cut-leases](2026-12-30-power-cut-reboot/power-cut-leases.md) |
| Council backups | Upload, then prune to the newest 3 | `qualify-storage-power-cut.sh --fixture backups --iterations 10` | 10 | 0 | < 30% | [power-cut-backups](2026-12-30-power-cut-reboot/power-cut-backups.md) |
| C47 | OCI holds and original execution | `qualify-oci-reboot.sh --vm rb-pcut-a2eb9b67, 10 runs` | 10 | 0 | < 30% | [oci-reboot](2026-12-30-power-cut-reboot/oci-reboot.md) |
| C47 | Bun, kernel and discovery | `qualify-discovery-reboot.sh --vm rb-pcut-a2eb9b67, 10 runs` | 10 | 0 | < 30% | [discovery-reboot](2026-12-30-power-cut-reboot/discovery-reboot.md) |

Zero failures in *n* independent runs bounds the true failure rate below 3/*n*
at 95% confidence. It says nothing about a rarer race.

The host evidence directories (under `/private/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T/reliaburger-pcut-evidence.gnc4WI`) are temporary and aren't kept.
The per-iteration records keep what each run verified.
