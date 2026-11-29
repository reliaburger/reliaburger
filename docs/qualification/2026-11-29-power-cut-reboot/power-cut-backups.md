# Storage power-cut qualification: backups

- VM: `rb-pcut-8e592387` (guest kernel 6.8.0-147-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_council_backups`
- Commit: `8e592387c5ef5d0c3546c3bb482dd4be3eda528f`; binary SHA-256 `4b8d753b82c7e840c2689a152a13e1a2ddc4c90d227843a0184b959d7ce60132`
- Started: 2026-11-29T04:36:39Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.hMkeSO`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 0 | `/var/tmp/reliaburger-power-cut.8UdlfH` | PASS | `{"acknowledged":8,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 2 | 4 | `/var/tmp/reliaburger-power-cut.sY7O6A` | PASS | `{"acknowledged":181,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 3 | 0 | `/var/tmp/reliaburger-power-cut.v7sWgA` | PASS | `{"acknowledged":8,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 4 | 12 | `/var/tmp/reliaburger-power-cut.W0StYy` | PASS | `{"acknowledged":514,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 5 | 1 | `/var/tmp/reliaburger-power-cut.gpTsT7` | PASS | `{"acknowledged":47,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":1}` |
| 6 | 17 | `/var/tmp/reliaburger-power-cut.QTVAfz` | PASS | `{"acknowledged":688,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 7 | 4 | `/var/tmp/reliaburger-power-cut.mv4Eoe` | PASS | `{"acknowledged":171,"fixture":"backups","in_flight_landed":0,"present":4,"staged_leftovers":0}` |
| 8 | 3 | `/var/tmp/reliaburger-power-cut.yzpvmn` | PASS | `{"acknowledged":129,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 9 | 9 | `/var/tmp/reliaburger-power-cut.KxIq0y` | PASS | `{"acknowledged":387,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 10 | 1 | `/var/tmp/reliaburger-power-cut.q6j0kI` | PASS | `{"acknowledged":53,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 11 | 17 | `/var/tmp/reliaburger-power-cut.mc1SUp` | PASS | `{"acknowledged":689,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 12 | 6 | `/var/tmp/reliaburger-power-cut.MIhYiE` | PASS | `{"acknowledged":250,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 13 | 3 | `/var/tmp/reliaburger-power-cut.zbtk6d` | PASS | `{"acknowledged":127,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 14 | 7 | `/var/tmp/reliaburger-power-cut.D9sGQx` | PASS | `{"acknowledged":285,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 15 | 15 | `/var/tmp/reliaburger-power-cut.sFO2za` | PASS | `{"acknowledged":614,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 16 | 20 | `/var/tmp/reliaburger-power-cut.YH8fjK` | PASS | `{"acknowledged":814,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 17 | 14 | `/var/tmp/reliaburger-power-cut.1NtzZh` | PASS | `{"acknowledged":568,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 18 | 5 | `/var/tmp/reliaburger-power-cut.56sSCR` | PASS | `{"acknowledged":214,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 19 | 14 | `/var/tmp/reliaburger-power-cut.UNkmwc` | PASS | `{"acknowledged":594,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 20 | 7 | `/var/tmp/reliaburger-power-cut.cuT0OK` | PASS | `{"acknowledged":291,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 21 | 4 | `/var/tmp/reliaburger-power-cut.RLuW8P` | PASS | `{"acknowledged":169,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 22 | 20 | `/var/tmp/reliaburger-power-cut.XYltMl` | PASS | `{"acknowledged":810,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 23 | 16 | `/var/tmp/reliaburger-power-cut.vFk3Ee` | PASS | `{"acknowledged":641,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 24 | 0 | `/var/tmp/reliaburger-power-cut.RhaKjC` | PASS | `{"acknowledged":10,"fixture":"backups","in_flight_landed":0,"present":4,"staged_leftovers":0}` |
| 25 | 9 | `/var/tmp/reliaburger-power-cut.J4KXFa` | PASS | `{"acknowledged":399,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |

25 of 25 iterations passed. Rule-of-three bound: failure rate < 12.0% at 95% confidence.
