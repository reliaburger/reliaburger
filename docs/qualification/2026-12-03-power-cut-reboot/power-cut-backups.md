# Storage power-cut qualification: backups

- VM: `rb-pcut-c78eb721` (guest kernel 6.8.0-147-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_council_backups`
- Commit: `c78eb721a4b83b3724b0ba6ef1bc9a0c6881deec`; binary SHA-256 `c01fbd02cedb783501c1bf17cbd292dc33aef1680b22098fd3f75db5238f54d1`
- Started: 2026-12-03T03:39:23Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.FZOHha`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 11 | `/var/tmp/reliaburger-power-cut.lL5vuG` | PASS | `{"acknowledged":468,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 2 | 7 | `/var/tmp/reliaburger-power-cut.BKYR02` | PASS | `{"acknowledged":295,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 3 | 9 | `/var/tmp/reliaburger-power-cut.oMRxP3` | PASS | `{"acknowledged":404,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 4 | 13 | `/var/tmp/reliaburger-power-cut.24YjkQ` | PASS | `{"acknowledged":561,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 5 | 8 | `/var/tmp/reliaburger-power-cut.Vw1cFs` | PASS | `{"acknowledged":348,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 6 | 11 | `/var/tmp/reliaburger-power-cut.1sTcBg` | PASS | `{"acknowledged":465,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 7 | 14 | `/var/tmp/reliaburger-power-cut.ugODdn` | PASS | `{"acknowledged":586,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 8 | 7 | `/var/tmp/reliaburger-power-cut.x0yuew` | PASS | `{"acknowledged":308,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 9 | 10 | `/var/tmp/reliaburger-power-cut.LxCjJz` | PASS | `{"acknowledged":451,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 10 | 0 | `/var/tmp/reliaburger-power-cut.1M66Hv` | PASS | `{"acknowledged":9,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 11 | 1 | `/var/tmp/reliaburger-power-cut.tA8r9n` | PASS | `{"acknowledged":49,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 12 | 2 | `/var/tmp/reliaburger-power-cut.DiXm2y` | PASS | `{"acknowledged":93,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 13 | 9 | `/var/tmp/reliaburger-power-cut.DwdSI9` | PASS | `{"acknowledged":387,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 14 | 13 | `/var/tmp/reliaburger-power-cut.cCFzaa` | PASS | `{"acknowledged":547,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 15 | 10 | `/var/tmp/reliaburger-power-cut.7KNGZL` | PASS | `{"acknowledged":429,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 16 | 11 | `/var/tmp/reliaburger-power-cut.mAz7vw` | PASS | `{"acknowledged":481,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 17 | 7 | `/var/tmp/reliaburger-power-cut.Hu8zJv` | PASS | `{"acknowledged":311,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 18 | 5 | `/var/tmp/reliaburger-power-cut.XDD1ao` | PASS | `{"acknowledged":219,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 19 | 10 | `/var/tmp/reliaburger-power-cut.RrLslH` | PASS | `{"acknowledged":443,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 20 | 6 | `/var/tmp/reliaburger-power-cut.jXcsLu` | PASS | `{"acknowledged":276,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 21 | 7 | `/var/tmp/reliaburger-power-cut.VxOUcB` | PASS | `{"acknowledged":294,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 22 | 13 | `/var/tmp/reliaburger-power-cut.QZvnIk` | PASS | `{"acknowledged":567,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 23 | 4 | `/var/tmp/reliaburger-power-cut.i0yt5s` | PASS | `{"acknowledged":175,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 24 | 7 | `/var/tmp/reliaburger-power-cut.TKRdbW` | PASS | `{"acknowledged":302,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 25 | 1 | `/var/tmp/reliaburger-power-cut.m5a7fX` | PASS | `{"acknowledged":50,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |

25 of 25 iterations passed. Rule-of-three bound: failure rate < 12.0% at 95% confidence.
