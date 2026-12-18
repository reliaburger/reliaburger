# Storage power-cut qualification: leases

- VM: `rb-pcut-a03f68eb` (guest kernel 6.8.0-155-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_lease_operations`
- Commit: `a03f68ebdf9f5e4da7a07bd06c54393972ac19fd`; binary SHA-256 `231162219211e170d12f71f5871dbb069fc84626df2a52b7ba5907b8d7ac658e`
- Started: 2026-12-17T13:44:03Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.wG9PkX`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 0 | `/var/tmp/reliaburger-power-cut.Laq2BS` | PASS | `{"acknowledged":20,"fixture":"leases","in_flight_landed":0,"live_leases":11,"stale_temporaries":0}` |
| 2 | 12 | `/var/tmp/reliaburger-power-cut.wS0PJJ` | PASS | `{"acknowledged":1829,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 3 | 2 | `/var/tmp/reliaburger-power-cut.rtvA4a` | PASS | `{"acknowledged":333,"fixture":"leases","in_flight_landed":0,"live_leases":24,"stale_temporaries":0}` |
| 4 | 7 | `/var/tmp/reliaburger-power-cut.7MTnR6` | PASS | `{"acknowledged":1078,"fixture":"leases","in_flight_landed":0,"live_leases":17,"stale_temporaries":0}` |
| 5 | 14 | `/var/tmp/reliaburger-power-cut.b1U0Ig` | PASS | `{"acknowledged":2155,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |
| 6 | 7 | `/var/tmp/reliaburger-power-cut.uyhy1T` | PASS | `{"acknowledged":1093,"fixture":"leases","in_flight_landed":0,"live_leases":15,"stale_temporaries":0}` |
| 7 | 7 | `/var/tmp/reliaburger-power-cut.NKFZ5S` | PASS | `{"acknowledged":1085,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 8 | 18 | `/var/tmp/reliaburger-power-cut.lbpT2B` | PASS | `{"acknowledged":2721,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 9 | 8 | `/var/tmp/reliaburger-power-cut.yPppjz` | PASS | `{"acknowledged":1225,"fixture":"leases","in_flight_landed":0,"live_leases":17,"stale_temporaries":0}` |
| 10 | 19 | `/var/tmp/reliaburger-power-cut.lnidiq` | PASS | `{"acknowledged":2918,"fixture":"leases","in_flight_landed":0,"live_leases":21,"stale_temporaries":0}` |
| 11 | 7 | `/var/tmp/reliaburger-power-cut.UQtIpZ` | PASS | `{"acknowledged":1092,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 12 | 18 | `/var/tmp/reliaburger-power-cut.D31mft` | PASS | `{"acknowledged":2793,"fixture":"leases","in_flight_landed":0,"live_leases":14,"stale_temporaries":0}` |
| 13 | 7 | `/var/tmp/reliaburger-power-cut.xLZMov` | PASS | `{"acknowledged":1107,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |
| 14 | 17 | `/var/tmp/reliaburger-power-cut.YBiumV` | PASS | `{"acknowledged":2625,"fixture":"leases","in_flight_landed":0,"live_leases":21,"stale_temporaries":0}` |
| 15 | 18 | `/var/tmp/reliaburger-power-cut.Z6hx3e` | PASS | `{"acknowledged":2777,"fixture":"leases","in_flight_landed":0,"live_leases":16,"stale_temporaries":0}` |
| 16 | 4 | `/var/tmp/reliaburger-power-cut.JLZMOf` | PASS | `{"acknowledged":628,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 17 | 0 | `/var/tmp/reliaburger-power-cut.B3fUaJ` | PASS | `{"acknowledged":25,"fixture":"leases","in_flight_landed":0,"live_leases":10,"stale_temporaries":0}` |
| 18 | 5 | `/var/tmp/reliaburger-power-cut.IZDjPO` | PASS | `{"acknowledged":780,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 19 | 3 | `/var/tmp/reliaburger-power-cut.P6argY` | PASS | `{"acknowledged":468,"fixture":"leases","in_flight_landed":0,"live_leases":21,"stale_temporaries":0}` |
| 20 | 13 | `/var/tmp/reliaburger-power-cut.TLTQ1e` | PASS | `{"acknowledged":2006,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |
| 21 | 12 | `/var/tmp/reliaburger-power-cut.7LhPnm` | PASS | `{"acknowledged":1882,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 22 | 13 | `/var/tmp/reliaburger-power-cut.9RJlnk` | PASS | `{"acknowledged":2010,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |
| 23 | 8 | `/var/tmp/reliaburger-power-cut.QMW2zL` | PASS | `{"acknowledged":1240,"fixture":"leases","in_flight_landed":0,"live_leases":23,"stale_temporaries":0}` |
| 24 | 0 | `/var/tmp/reliaburger-power-cut.wtJ5ZR` | PASS | `{"acknowledged":26,"fixture":"leases","in_flight_landed":0,"live_leases":15,"stale_temporaries":0}` |
| 25 | 1 | `/var/tmp/reliaburger-power-cut.co0g3a` | PASS | `{"acknowledged":178,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |

25 of 25 iterations passed. Rule-of-three bound: failure rate < 12.0% at 95% confidence.
