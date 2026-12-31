# Storage power-cut qualification: leases

- VM: `rb-pcut-a2eb9b67` (guest kernel 6.8.0-155-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_lease_operations`
- Commit: `a2eb9b673f0a94872962ac45008e8b683a0b210b`; binary SHA-256 `055da37dbe8423f0e92c5e24123b4faf95e8f3601a5df6e48d737dc9515ce12e`
- Started: 2026-12-30T13:13:01Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.1Bol7u`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 4 | `/var/tmp/reliaburger-power-cut.9T37Fh` | PASS | `{"acknowledged":634,"fixture":"leases","in_flight_landed":0,"live_leases":23,"stale_temporaries":0}` |
| 2 | 20 | `/var/tmp/reliaburger-power-cut.up1ef9` | PASS | `{"acknowledged":2933,"fixture":"leases","in_flight_landed":0,"live_leases":22,"stale_temporaries":0}` |
| 3 | 18 | `/var/tmp/reliaburger-power-cut.XIXgz8` | PASS | `{"acknowledged":2700,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":0}` |
| 4 | 18 | `/var/tmp/reliaburger-power-cut.lJ45Be` | PASS | `{"acknowledged":2659,"fixture":"leases","in_flight_landed":0,"live_leases":20,"stale_temporaries":0}` |
| 5 | 3 | `/var/tmp/reliaburger-power-cut.pedWy3` | PASS | `{"acknowledged":465,"fixture":"leases","in_flight_landed":0,"live_leases":21,"stale_temporaries":0}` |
| 6 | 6 | `/var/tmp/reliaburger-power-cut.uTiAmz` | PASS | `{"acknowledged":930,"fixture":"leases","in_flight_landed":0,"live_leases":19,"stale_temporaries":2}` |
| 7 | 9 | `/var/tmp/reliaburger-power-cut.fqAu7R` | PASS | `{"acknowledged":1363,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 8 | 12 | `/var/tmp/reliaburger-power-cut.y0XpvB` | PASS | `{"acknowledged":1775,"fixture":"leases","in_flight_landed":0,"live_leases":17,"stale_temporaries":0}` |
| 9 | 5 | `/var/tmp/reliaburger-power-cut.3bF3Bn` | PASS | `{"acknowledged":777,"fixture":"leases","in_flight_landed":0,"live_leases":18,"stale_temporaries":0}` |
| 10 | 0 | `/var/tmp/reliaburger-power-cut.OgcdH3` | PASS | `{"acknowledged":20,"fixture":"leases","in_flight_landed":0,"live_leases":15,"stale_temporaries":0}` |

10 of 10 iterations passed. Rule-of-three bound: failure rate < 30.0% at 95% confidence.
