# Storage power-cut qualification: leases

- VM: `rb-pcut-8e592387` (guest kernel 6.8.0-147-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_lease_operations`
- Commit: `8e592387c5ef5d0c3546c3bb482dd4be3eda528f`; binary SHA-256 `4b8d753b82c7e840c2689a152a13e1a2ddc4c90d227843a0184b959d7ce60132`
- Started: 2026-11-29T04:28:39Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.fBKvDN`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 18 | `/var/tmp/reliaburger-power-cut.J8unGQ` | PASS | `{"acknowledged":2599,"fixture":"leases","in_flight_landed":0,"live_leases":17,"stale_temporaries":0}` |
| 2 | 0 | `/var/tmp/reliaburger-power-cut.5MAKhP` | PASS | `{"acknowledged":21,"fixture":"leases","in_flight_landed":0,"live_leases":10,"stale_temporaries":0}` |
| 3 | 18 | `/var/tmp/reliaburger-power-cut.BBJsd3` | PASS | `{"acknowledged":2617,"fixture":"leases","in_flight_landed":1,"live_leases":18,"stale_temporaries":0}` |
| 4 | 10 | `/var/tmp/reliaburger-power-cut.uhPDBq` | PASS | `{"acknowledged":1454,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |
| 5 | 11 | `/var/tmp/reliaburger-power-cut.it9OEV` | PASS | `{"acknowledged":1585,"fixture":"leases","in_flight_landed":0,"live_leases":21,"stale_temporaries":0}` |
| 6 | 6 | `/var/tmp/reliaburger-power-cut.IBnxQp` | PASS | `{"acknowledged":919,"fixture":"leases","in_flight_landed":0,"live_leases":16,"stale_temporaries":0}` |
| 7 | 20 | `/var/tmp/reliaburger-power-cut.7DcKdw` | PASS | `{"acknowledged":2910,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 8 | 15 | `/var/tmp/reliaburger-power-cut.sCRneN` | PASS | `{"acknowledged":2215,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 9 | 8 | `/var/tmp/reliaburger-power-cut.KvYOIk` | PASS | `{"acknowledged":1189,"fixture":"leases","in_flight_landed":0,"live_leases":15,"stale_temporaries":0}` |
| 10 | 12 | `/var/tmp/reliaburger-power-cut.NZfKl4` | PASS | `{"acknowledged":1766,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 11 | 4 | `/var/tmp/reliaburger-power-cut.BksfOu` | PASS | `{"acknowledged":606,"fixture":"leases","in_flight_landed":0,"live_leases":16,"stale_temporaries":0}` |
| 12 | 19 | `/var/tmp/reliaburger-power-cut.KQDUGT` | PASS | `{"acknowledged":2748,"fixture":"leases","in_flight_landed":0,"live_leases":15,"stale_temporaries":0}` |
| 13 | 7 | `/var/tmp/reliaburger-power-cut.4VnEFt` | PASS | `{"acknowledged":1060,"fixture":"leases","in_flight_landed":1,"live_leases":20,"stale_temporaries":0}` |
| 14 | 15 | `/var/tmp/reliaburger-power-cut.w0xIQe` | PASS | `{"acknowledged":2167,"fixture":"leases","in_flight_landed":0,"live_leases":22,"stale_temporaries":0}` |
| 15 | 0 | `/var/tmp/reliaburger-power-cut.7pJvbK` | PASS | `{"acknowledged":20,"fixture":"leases","in_flight_landed":0,"live_leases":9,"stale_temporaries":0}` |
| 16 | 10 | `/var/tmp/reliaburger-power-cut.twQCSP` | PASS | `{"acknowledged":1478,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |
| 17 | 8 | `/var/tmp/reliaburger-power-cut.v8Q3wz` | PASS | `{"acknowledged":1188,"fixture":"leases","in_flight_landed":0,"live_leases":22,"stale_temporaries":0}` |
| 18 | 0 | `/var/tmp/reliaburger-power-cut.y1qE8z` | PASS | `{"acknowledged":21,"fixture":"leases","in_flight_landed":0,"live_leases":11,"stale_temporaries":0}` |
| 19 | 18 | `/var/tmp/reliaburger-power-cut.iATBDT` | PASS | `{"acknowledged":2616,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 20 | 2 | `/var/tmp/reliaburger-power-cut.jyU7tR` | PASS | `{"acknowledged":310,"fixture":"leases","in_flight_landed":0,"live_leases":16,"stale_temporaries":0}` |
| 21 | 10 | `/var/tmp/reliaburger-power-cut.4L4QQl` | PASS | `{"acknowledged":1457,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 22 | 16 | `/var/tmp/reliaburger-power-cut.M5yKWw` | PASS | `{"acknowledged":2386,"fixture":"leases","in_flight_landed":0,"live_leases":21,"stale_temporaries":0}` |
| 23 | 15 | `/var/tmp/reliaburger-power-cut.0cPoPu` | PASS | `{"acknowledged":2238,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 24 | 7 | `/var/tmp/reliaburger-power-cut.4jvfF4` | PASS | `{"acknowledged":1066,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 25 | 17 | `/var/tmp/reliaburger-power-cut.5wNypY` | PASS | `{"acknowledged":2453,"fixture":"leases","in_flight_landed":1,"live_leases":22,"stale_temporaries":0}` |

25 of 25 iterations passed. Rule-of-three bound: failure rate < 12.0% at 95% confidence.
