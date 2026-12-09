# Storage power-cut qualification: leases

- VM: `rb-pcut-c78eb721` (guest kernel 6.8.0-147-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_lease_operations`
- Commit: `c78eb721a4b83b3724b0ba6ef1bc9a0c6881deec`; binary SHA-256 `c01fbd02cedb783501c1bf17cbd292dc33aef1680b22098fd3f75db5238f54d1`
- Started: 2026-12-03T03:31:59Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.orNLwz`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 4 | `/var/tmp/reliaburger-power-cut.9AHfe7` | PASS | `{"acknowledged":617,"fixture":"leases","in_flight_landed":0,"live_leases":15,"stale_temporaries":0}` |
| 2 | 12 | `/var/tmp/reliaburger-power-cut.DjrDPc` | PASS | `{"acknowledged":1817,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 3 | 20 | `/var/tmp/reliaburger-power-cut.DJ87qL` | PASS | `{"acknowledged":3037,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 4 | 13 | `/var/tmp/reliaburger-power-cut.Yb0IQn` | PASS | `{"acknowledged":1959,"fixture":"leases","in_flight_landed":1,"live_leases":18,"stale_temporaries":0}` |
| 5 | 1 | `/var/tmp/reliaburger-power-cut.opVEnw` | PASS | `{"acknowledged":181,"fixture":"leases","in_flight_landed":0,"live_leases":16,"stale_temporaries":0}` |
| 6 | 17 | `/var/tmp/reliaburger-power-cut.NSHcVp` | PASS | `{"acknowledged":2599,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |
| 7 | 9 | `/var/tmp/reliaburger-power-cut.gloAjg` | PASS | `{"acknowledged":1366,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 8 | 6 | `/var/tmp/reliaburger-power-cut.l5qMZA` | PASS | `{"acknowledged":897,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 9 | 10 | `/var/tmp/reliaburger-power-cut.BE5Vs2` | PASS | `{"acknowledged":1516,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |
| 10 | 15 | `/var/tmp/reliaburger-power-cut.nDyPwY` | PASS | `{"acknowledged":2237,"fixture":"leases","in_flight_landed":0,"live_leases":16,"stale_temporaries":0}` |
| 11 | 9 | `/var/tmp/reliaburger-power-cut.T9YvK4` | PASS | `{"acknowledged":1358,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 12 | 7 | `/var/tmp/reliaburger-power-cut.ETZl4d` | PASS | `{"acknowledged":1069,"fixture":"leases","in_flight_landed":0,"live_leases":22,"stale_temporaries":0}` |
| 13 | 11 | `/var/tmp/reliaburger-power-cut.16uxaJ` | PASS | `{"acknowledged":1691,"fixture":"leases","in_flight_landed":0,"live_leases":23,"stale_temporaries":0}` |
| 14 | 3 | `/var/tmp/reliaburger-power-cut.h1GOu0` | PASS | `{"acknowledged":468,"fixture":"leases","in_flight_landed":0,"live_leases":15,"stale_temporaries":0}` |
| 15 | 5 | `/var/tmp/reliaburger-power-cut.i77TyT` | PASS | `{"acknowledged":760,"fixture":"leases","in_flight_landed":0,"live_leases":16,"stale_temporaries":0}` |
| 16 | 5 | `/var/tmp/reliaburger-power-cut.Qx96wp` | PASS | `{"acknowledged":750,"fixture":"leases","in_flight_landed":0,"live_leases":17,"stale_temporaries":0}` |
| 17 | 18 | `/var/tmp/reliaburger-power-cut.lFaNPL` | PASS | `{"acknowledged":2679,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |
| 18 | 16 | `/var/tmp/reliaburger-power-cut.kScJx0` | PASS | `{"acknowledged":2421,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 19 | 6 | `/var/tmp/reliaburger-power-cut.3x2KLg` | PASS | `{"acknowledged":917,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 20 | 12 | `/var/tmp/reliaburger-power-cut.WOftP0` | PASS | `{"acknowledged":1850,"fixture":"leases","in_flight_landed":0,"live_leases":15,"stale_temporaries":0}` |
| 21 | 8 | `/var/tmp/reliaburger-power-cut.l8PKQE` | PASS | `{"acknowledged":1223,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 22 | 7 | `/var/tmp/reliaburger-power-cut.mua8Jc` | PASS | `{"acknowledged":1059,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |
| 23 | 12 | `/var/tmp/reliaburger-power-cut.J0h6TW` | PASS | `{"acknowledged":1797,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 24 | 3 | `/var/tmp/reliaburger-power-cut.BT1WZg` | PASS | `{"acknowledged":484,"fixture":"leases","in_flight_landed":0,"live_leases":21,"stale_temporaries":0}` |
| 25 | 5 | `/var/tmp/reliaburger-power-cut.RrwH7O` | PASS | `{"acknowledged":778,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |

25 of 25 iterations passed. Rule-of-three bound: failure rate < 12.0% at 95% confidence.
