# Storage power-cut qualification: backups

- VM: `rb-pcut-06aaf460` (guest kernel 6.8.0-147-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_council_backups`
- Commit: `06aaf4609afbe9c9d2926459506dccb9062f7387`; binary SHA-256 `31f5d8daabb1edf765697b3c864ba112cea701c79a541b3c87e5b0dc494ddc35`
- Started: 2026-12-11T20:16:48Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.JDYufJ`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 11 | `/var/tmp/reliaburger-power-cut.ag9Qqs` | PASS | `{"acknowledged":458,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 2 | 14 | `/var/tmp/reliaburger-power-cut.9umIdl` | PASS | `{"acknowledged":570,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 3 | 19 | `/var/tmp/reliaburger-power-cut.Cpg7Pj` | PASS | `{"acknowledged":791,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 4 | 3 | `/var/tmp/reliaburger-power-cut.VuYKTY` | PASS | `{"acknowledged":136,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 5 | 12 | `/var/tmp/reliaburger-power-cut.fYPaXV` | PASS | `{"acknowledged":509,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 6 | 20 | `/var/tmp/reliaburger-power-cut.HIklJO` | PASS | `{"acknowledged":807,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 7 | 12 | `/var/tmp/reliaburger-power-cut.MG7oNa` | PASS | `{"acknowledged":496,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 8 | 20 | `/var/tmp/reliaburger-power-cut.eOHhix` | PASS | `{"acknowledged":823,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 9 | 1 | `/var/tmp/reliaburger-power-cut.hoCmos` | PASS | `{"acknowledged":48,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 10 | 18 | `/var/tmp/reliaburger-power-cut.OcHIcW` | PASS | `{"acknowledged":751,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 11 | 18 | `/var/tmp/reliaburger-power-cut.rL6Prb` | PASS | `{"acknowledged":774,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 12 | 1 | `/var/tmp/reliaburger-power-cut.ZFfO4m` | PASS | `{"acknowledged":52,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 13 | 7 | `/var/tmp/reliaburger-power-cut.JQIcmY` | PASS | `{"acknowledged":309,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 14 | 16 | `/var/tmp/reliaburger-power-cut.GP3dUz` | PASS | `{"acknowledged":649,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 15 | 14 | `/var/tmp/reliaburger-power-cut.3vvV3m` | PASS | `{"acknowledged":587,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 16 | 3 | `/var/tmp/reliaburger-power-cut.MGKuTt` | PASS | `{"acknowledged":127,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 17 | 16 | `/var/tmp/reliaburger-power-cut.QQPMsN` | PASS | `{"acknowledged":674,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 18 | 19 | `/var/tmp/reliaburger-power-cut.jxSfoq` | PASS | `{"acknowledged":795,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 19 | 18 | `/var/tmp/reliaburger-power-cut.H3WRhk` | PASS | `{"acknowledged":753,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 20 | 18 | `/var/tmp/reliaburger-power-cut.IpaR0m` | PASS | `{"acknowledged":750,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 21 | 4 | `/var/tmp/reliaburger-power-cut.rkywRq` | PASS | `{"acknowledged":165,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 22 | 13 | `/var/tmp/reliaburger-power-cut.fq617S` | PASS | `{"acknowledged":553,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 23 | 13 | `/var/tmp/reliaburger-power-cut.tL5pJH` | PASS | `{"acknowledged":553,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 24 | 6 | `/var/tmp/reliaburger-power-cut.OA8Vc6` | PASS | `{"acknowledged":249,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 25 | 15 | `/var/tmp/reliaburger-power-cut.9OZClD` | PASS | `{"acknowledged":629,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |

25 of 25 iterations passed. Rule-of-three bound: failure rate < 12.0% at 95% confidence.
