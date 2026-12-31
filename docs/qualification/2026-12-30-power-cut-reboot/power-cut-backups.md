# Storage power-cut qualification: backups

- VM: `rb-pcut-a2eb9b67` (guest kernel 6.8.0-155-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_council_backups`
- Commit: `a2eb9b673f0a94872962ac45008e8b683a0b210b`; binary SHA-256 `055da37dbe8423f0e92c5e24123b4faf95e8f3601a5df6e48d737dc9515ce12e`
- Started: 2026-12-30T13:16:03Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.ltcMJR`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 5 | `/var/tmp/reliaburger-power-cut.sprLa9` | PASS | `{"acknowledged":206,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 2 | 1 | `/var/tmp/reliaburger-power-cut.eTefz1` | PASS | `{"acknowledged":49,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 3 | 16 | `/var/tmp/reliaburger-power-cut.JDC8f5` | PASS | `{"acknowledged":673,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 4 | 15 | `/var/tmp/reliaburger-power-cut.J2SqB3` | PASS | `{"acknowledged":629,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 5 | 10 | `/var/tmp/reliaburger-power-cut.THd2Ta` | PASS | `{"acknowledged":421,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 6 | 20 | `/var/tmp/reliaburger-power-cut.IQJCyI` | PASS | `{"acknowledged":823,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 7 | 4 | `/var/tmp/reliaburger-power-cut.4lSPjy` | PASS | `{"acknowledged":179,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 8 | 11 | `/var/tmp/reliaburger-power-cut.J7crTY` | PASS | `{"acknowledged":475,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 9 | 2 | `/var/tmp/reliaburger-power-cut.PWFw1W` | PASS | `{"acknowledged":95,"fixture":"backups","in_flight_landed":0,"present":3,"staged_leftovers":0}` |
| 10 | 10 | `/var/tmp/reliaburger-power-cut.6wfVe9` | PASS | `{"acknowledged":427,"fixture":"backups","in_flight_landed":0,"present":4,"staged_leftovers":0}` |

10 of 10 iterations passed. Rule-of-three bound: failure rate < 30.0% at 95% confidence.
