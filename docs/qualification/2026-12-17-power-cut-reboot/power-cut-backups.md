# Storage power-cut qualification: backups

- VM: `rb-pcut-a03f68eb` (guest kernel 6.8.0-155-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_council_backups`
- Commit: `a03f68ebdf9f5e4da7a07bd06c54393972ac19fd`; binary SHA-256 `231162219211e170d12f71f5871dbb069fc84626df2a52b7ba5907b8d7ac658e`
- Started: 2026-12-17T13:51:24Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.GzGnqJ`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 14 | `/var/tmp/reliaburger-power-cut.BxCgWT` | PASS | `{"acknowledged":632,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 2 | 10 | `/var/tmp/reliaburger-power-cut.dYkB7L` | PASS | `{"acknowledged":457,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 3 | 19 | `/var/tmp/reliaburger-power-cut.ITuw6k` | PASS | `{"acknowledged":808,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 4 | 10 | `/var/tmp/reliaburger-power-cut.nhSrvL` | PASS | `{"acknowledged":434,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 5 | 3 | `/var/tmp/reliaburger-power-cut.S6ORdn` | PASS | `{"acknowledged":142,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 6 | 5 | `/var/tmp/reliaburger-power-cut.0BXbmo` | PASS | `{"acknowledged":220,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 7 | 12 | `/var/tmp/reliaburger-power-cut.0PXnNG` | PASS | `{"acknowledged":531,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 8 | 8 | `/var/tmp/reliaburger-power-cut.ic0ZLY` | PASS | `{"acknowledged":341,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 9 | 7 | `/var/tmp/reliaburger-power-cut.73g9hg` | PASS | `{"acknowledged":307,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 10 | 16 | `/var/tmp/reliaburger-power-cut.YZTdmJ` | PASS | `{"acknowledged":708,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 11 | 12 | `/var/tmp/reliaburger-power-cut.Dgnzp5` | PASS | `{"acknowledged":525,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 12 | 10 | `/var/tmp/reliaburger-power-cut.46upEw` | PASS | `{"acknowledged":449,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 13 | 0 | `/var/tmp/reliaburger-power-cut.CaVxwT` | PASS | `{"acknowledged":9,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 14 | 13 | `/var/tmp/reliaburger-power-cut.vaQ3co` | PASS | `{"acknowledged":558,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 15 | 0 | `/var/tmp/reliaburger-power-cut.QwvASD` | PASS | `{"acknowledged":9,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 16 | 15 | `/var/tmp/reliaburger-power-cut.xB04QX` | PASS | `{"acknowledged":643,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 17 | 7 | `/var/tmp/reliaburger-power-cut.KBcoDR` | PASS | `{"acknowledged":301,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 18 | 18 | `/var/tmp/reliaburger-power-cut.yuzm3Q` | PASS | `{"acknowledged":795,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 19 | 7 | `/var/tmp/reliaburger-power-cut.aiQgnP` | PASS | `{"acknowledged":321,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 20 | 7 | `/var/tmp/reliaburger-power-cut.upuak0` | PASS | `{"acknowledged":313,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 21 | 1 | `/var/tmp/reliaburger-power-cut.vjVTk1` | PASS | `{"acknowledged":61,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 22 | 16 | `/var/tmp/reliaburger-power-cut.SsTZz3` | PASS | `{"acknowledged":700,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 23 | 19 | `/var/tmp/reliaburger-power-cut.efJYAC` | PASS | `{"acknowledged":826,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 24 | 15 | `/var/tmp/reliaburger-power-cut.TKygW1` | PASS | `{"acknowledged":655,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 25 | 20 | `/var/tmp/reliaburger-power-cut.i00PxV` | PASS | `{"acknowledged":865,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |

25 of 25 iterations passed. Rule-of-three bound: failure rate < 12.0% at 95% confidence.
