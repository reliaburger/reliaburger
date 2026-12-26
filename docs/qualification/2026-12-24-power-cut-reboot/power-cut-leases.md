# Storage power-cut qualification: leases

- VM: `rb-pcut-c674a95b` (guest kernel 6.8.0-155-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_lease_operations`
- Commit: `c674a95b1d84bbebeb2fede55ae88e4687a5bda1`; binary SHA-256 `6a54881e4ba500399feef3aae84b4507cc85fbc32095bbe3fc06983bbaa65e83`
- Started: 2026-12-24T18:02:26Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.NcBzkM`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 8 | `/var/tmp/reliaburger-power-cut.gEcoE1` | PASS | `{"acknowledged":1256,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |
| 2 | 3 | `/var/tmp/reliaburger-power-cut.ymxDnR` | PASS | `{"acknowledged":472,"fixture":"leases","in_flight_landed":0,"live_leases":23,"stale_temporaries":0}` |
| 3 | 19 | `/var/tmp/reliaburger-power-cut.n8kmX6` | PASS | `{"acknowledged":2972,"fixture":"leases","in_flight_landed":1,"live_leases":19,"stale_temporaries":1}` |
| 4 | 13 | `/var/tmp/reliaburger-power-cut.WM0s0U` | PASS | `{"acknowledged":2043,"fixture":"leases","in_flight_landed":0,"live_leases":21,"stale_temporaries":0}` |
| 5 | 13 | `/var/tmp/reliaburger-power-cut.ZuNBoU` | PASS | `{"acknowledged":2064,"fixture":"leases","in_flight_landed":0,"live_leases":21,"stale_temporaries":0}` |
| 6 | 1 | `/var/tmp/reliaburger-power-cut.yKU0lP` | PASS | `{"acknowledged":179,"fixture":"leases","in_flight_landed":0,"live_leases":17,"stale_temporaries":0}` |
| 7 | 3 | `/var/tmp/reliaburger-power-cut.DWgvf5` | PASS | `{"acknowledged":446,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |
| 8 | 19 | `/var/tmp/reliaburger-power-cut.bAOz3S` | PASS | `{"acknowledged":2978,"fixture":"leases","in_flight_landed":0,"live_leases":16,"stale_temporaries":0}` |
| 9 | 13 | `/var/tmp/reliaburger-power-cut.QgxhLj` | PASS | `{"acknowledged":2025,"fixture":"leases","in_flight_landed":0,"live_leases":21,"stale_temporaries":0}` |
| 10 | 19 | `/var/tmp/reliaburger-power-cut.iWOuNq` | PASS | `{"acknowledged":3036,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":1}` |
| 11 | 14 | `/var/tmp/reliaburger-power-cut.KJuivM` | PASS | `{"acknowledged":2253,"fixture":"leases","in_flight_landed":0,"live_leases":17,"stale_temporaries":0}` |
| 12 | 13 | `/var/tmp/reliaburger-power-cut.TI9fkJ` | PASS | `{"acknowledged":2031,"fixture":"leases","in_flight_landed":0,"live_leases":22,"stale_temporaries":0}` |
| 13 | 9 | `/var/tmp/reliaburger-power-cut.2e2Ibm` | PASS | `{"acknowledged":1410,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 14 | 12 | `/var/tmp/reliaburger-power-cut.qbbNMm` | PASS | `{"acknowledged":1913,"fixture":"leases","in_flight_landed":0,"live_leases":16,"stale_temporaries":1}` |
| 15 | 17 | `/var/tmp/reliaburger-power-cut.CnTkUZ` | PASS | `{"acknowledged":2685,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |
| 16 | 11 | `/var/tmp/reliaburger-power-cut.6pTZNn` | PASS | `{"acknowledged":1706,"fixture":"leases","in_flight_landed":0,"live_leases":21,"stale_temporaries":0}` |
| 17 | 15 | `/var/tmp/reliaburger-power-cut.LU16aJ` | PASS | `{"acknowledged":2374,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |
| 18 | 5 | `/var/tmp/reliaburger-power-cut.XZIJHT` | PASS | `{"acknowledged":791,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 19 | 16 | `/var/tmp/reliaburger-power-cut.tPthWH` | PASS | `{"acknowledged":2500,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 20 | 9 | `/var/tmp/reliaburger-power-cut.OmP42Q` | PASS | `{"acknowledged":1424,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 21 | 14 | `/var/tmp/reliaburger-power-cut.gG0zn7` | PASS | `{"acknowledged":2196,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 22 | 17 | `/var/tmp/reliaburger-power-cut.tTXnzP` | PASS | `{"acknowledged":2706,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 23 | 17 | `/var/tmp/reliaburger-power-cut.Zs8ywR` | PASS | `{"acknowledged":2627,"fixture":"leases","in_flight_landed":0,"live_leases":16,"stale_temporaries":0}` |
| 24 | 16 | `/var/tmp/reliaburger-power-cut.0fXdSn` | PASS | `{"acknowledged":2491,"fixture":"leases","in_flight_landed":0,"live_leases":15,"stale_temporaries":0}` |
| 25 | 0 | `/var/tmp/reliaburger-power-cut.aa7Sz7` | PASS | `{"acknowledged":22,"fixture":"leases","in_flight_landed":0,"live_leases":11,"stale_temporaries":0}` |

25 of 25 iterations passed. Rule-of-three bound: failure rate < 12.0% at 95% confidence.
