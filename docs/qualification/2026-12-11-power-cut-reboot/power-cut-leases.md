# Storage power-cut qualification: leases

- VM: `rb-pcut-06aaf460` (guest kernel 6.8.0-147-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_lease_operations`
- Commit: `06aaf4609afbe9c9d2926459506dccb9062f7387`; binary SHA-256 `31f5d8daabb1edf765697b3c864ba112cea701c79a541b3c87e5b0dc494ddc35`
- Started: 2026-12-11T20:09:14Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.IhOhWR`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 20 | `/var/tmp/reliaburger-power-cut.BFcyOL` | PASS | `{"acknowledged":2928,"fixture":"leases","in_flight_landed":0,"live_leases":11,"stale_temporaries":0}` |
| 2 | 2 | `/var/tmp/reliaburger-power-cut.k38kvh` | PASS | `{"acknowledged":317,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 3 | 12 | `/var/tmp/reliaburger-power-cut.q6e4hk` | PASS | `{"acknowledged":1795,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 4 | 5 | `/var/tmp/reliaburger-power-cut.v6zvxI` | PASS | `{"acknowledged":766,"fixture":"leases","in_flight_landed":0,"live_leases":21,"stale_temporaries":0}` |
| 5 | 13 | `/var/tmp/reliaburger-power-cut.vFDS23` | PASS | `{"acknowledged":1975,"fixture":"leases","in_flight_landed":0,"live_leases":14,"stale_temporaries":0}` |
| 6 | 8 | `/var/tmp/reliaburger-power-cut.G5QDW7` | PASS | `{"acknowledged":1204,"fixture":"leases","in_flight_landed":0,"live_leases":23,"stale_temporaries":0}` |
| 7 | 9 | `/var/tmp/reliaburger-power-cut.jxKLZ9` | PASS | `{"acknowledged":1343,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 8 | 12 | `/var/tmp/reliaburger-power-cut.u6yC5o` | PASS | `{"acknowledged":1797,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":1}` |
| 9 | 11 | `/var/tmp/reliaburger-power-cut.GZoUNO` | PASS | `{"acknowledged":1652,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 10 | 4 | `/var/tmp/reliaburger-power-cut.UX3YjB` | PASS | `{"acknowledged":621,"fixture":"leases","in_flight_landed":0,"live_leases":21,"stale_temporaries":0}` |
| 11 | 0 | `/var/tmp/reliaburger-power-cut.9vjJvE` | PASS | `{"acknowledged":23,"fixture":"leases","in_flight_landed":0,"live_leases":11,"stale_temporaries":1}` |
| 12 | 18 | `/var/tmp/reliaburger-power-cut.gei9D8` | PASS | `{"acknowledged":2675,"fixture":"leases","in_flight_landed":0,"live_leases":12,"stale_temporaries":0}` |
| 13 | 5 | `/var/tmp/reliaburger-power-cut.l3I6ea` | PASS | `{"acknowledged":776,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":1}` |
| 14 | 7 | `/var/tmp/reliaburger-power-cut.wl4xSE` | PASS | `{"acknowledged":1034,"fixture":"leases","in_flight_landed":0,"live_leases":22,"stale_temporaries":0}` |
| 15 | 11 | `/var/tmp/reliaburger-power-cut.eV90OO` | PASS | `{"acknowledged":1654,"fixture":"leases","in_flight_landed":0,"live_leases":17,"stale_temporaries":0}` |
| 16 | 8 | `/var/tmp/reliaburger-power-cut.sBg43X` | PASS | `{"acknowledged":1155,"fixture":"leases","in_flight_landed":1,"live_leases":16,"stale_temporaries":0}` |
| 17 | 1 | `/var/tmp/reliaburger-power-cut.5INof0` | PASS | `{"acknowledged":172,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 18 | 7 | `/var/tmp/reliaburger-power-cut.MF1cij` | PASS | `{"acknowledged":1079,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 19 | 4 | `/var/tmp/reliaburger-power-cut.hZSUH8` | PASS | `{"acknowledged":623,"fixture":"leases","in_flight_landed":1,"live_leases":18,"stale_temporaries":0}` |
| 20 | 17 | `/var/tmp/reliaburger-power-cut.pNQ7pE` | PASS | `{"acknowledged":2527,"fixture":"leases","in_flight_landed":0,"live_leases":17,"stale_temporaries":0}` |
| 21 | 20 | `/var/tmp/reliaburger-power-cut.jq0yyW` | PASS | `{"acknowledged":3002,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 22 | 19 | `/var/tmp/reliaburger-power-cut.SP3qMt` | PASS | `{"acknowledged":2821,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |
| 23 | 7 | `/var/tmp/reliaburger-power-cut.CoYvm6` | PASS | `{"acknowledged":1043,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 24 | 8 | `/var/tmp/reliaburger-power-cut.q7YLnX` | PASS | `{"acknowledged":1189,"fixture":"leases","in_flight_landed":0,"live_leases":10,"stale_temporaries":0}` |
| 25 | 18 | `/var/tmp/reliaburger-power-cut.5ooiFa` | PASS | `{"acknowledged":2649,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |

25 of 25 iterations passed. Rule-of-three bound: failure rate < 12.0% at 95% confidence.
