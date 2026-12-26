# Storage power-cut qualification: backups

- VM: `rb-pcut-c674a95b` (guest kernel 6.8.0-155-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_council_backups`
- Commit: `c674a95b1d84bbebeb2fede55ae88e4687a5bda1`; binary SHA-256 `6a54881e4ba500399feef3aae84b4507cc85fbc32095bbe3fc06983bbaa65e83`
- Started: 2026-12-24T18:10:57Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.5cmi61`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 5 | `/var/tmp/reliaburger-power-cut.YXuRof` | PASS | `{"acknowledged":231,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 2 | 0 | `/var/tmp/reliaburger-power-cut.tjwhwT` | PASS | `{"acknowledged":12,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 3 | 18 | `/var/tmp/reliaburger-power-cut.EHaroq` | PASS | `{"acknowledged":805,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 4 | 9 | `/var/tmp/reliaburger-power-cut.mCThsb` | PASS | `{"acknowledged":400,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 5 | 19 | `/var/tmp/reliaburger-power-cut.dwBh9c` | PASS | `{"acknowledged":835,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 6 | 0 | `/var/tmp/reliaburger-power-cut.2JPeFb` | PASS | `{"acknowledged":10,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 7 | 4 | `/var/tmp/reliaburger-power-cut.HVjyKW` | PASS | `{"acknowledged":184,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 8 | 15 | `/var/tmp/reliaburger-power-cut.gjLAYF` | PASS | `{"acknowledged":673,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 9 | 11 | `/var/tmp/reliaburger-power-cut.8cp4sc` | PASS | `{"acknowledged":475,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 10 | 15 | `/var/tmp/reliaburger-power-cut.L6amKY` | PASS | `{"acknowledged":658,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 11 | 11 | `/var/tmp/reliaburger-power-cut.nf4EQ0` | PASS | `{"acknowledged":502,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 12 | 15 | `/var/tmp/reliaburger-power-cut.bc7T2i` | PASS | `{"acknowledged":660,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 13 | 11 | `/var/tmp/reliaburger-power-cut.RV3YOe` | PASS | `{"acknowledged":485,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 14 | 3 | `/var/tmp/reliaburger-power-cut.tqPvHi` | PASS | `{"acknowledged":137,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 15 | 18 | `/var/tmp/reliaburger-power-cut.SxpUjU` | PASS | `{"acknowledged":781,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 16 | 3 | `/var/tmp/reliaburger-power-cut.bP6ogj` | PASS | `{"acknowledged":128,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 17 | 19 | `/var/tmp/reliaburger-power-cut.OZ61xY` | PASS | `{"acknowledged":846,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 18 | 2 | `/var/tmp/reliaburger-power-cut.ibPLdx` | PASS | `{"acknowledged":98,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 19 | 1 | `/var/tmp/reliaburger-power-cut.y2GeF5` | PASS | `{"acknowledged":50,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 20 | 18 | `/var/tmp/reliaburger-power-cut.aSjKAg` | PASS | `{"acknowledged":778,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 21 | 20 | `/var/tmp/reliaburger-power-cut.9243FZ` | PASS | `{"acknowledged":901,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 22 | 1 | `/var/tmp/reliaburger-power-cut.JdCuuB` | PASS | `{"acknowledged":52,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 23 | 8 | `/var/tmp/reliaburger-power-cut.FGKlDE` | PASS | `{"acknowledged":357,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 24 | 6 | `/var/tmp/reliaburger-power-cut.T9BWp2` | PASS | `{"acknowledged":268,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 25 | 19 | `/var/tmp/reliaburger-power-cut.G4870V` | PASS | `{"acknowledged":845,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |

25 of 25 iterations passed. Rule-of-three bound: failure rate < 12.0% at 95% confidence.
