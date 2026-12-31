# Storage power-cut qualification: exporter

- VM: `rb-pcut-a2eb9b67` (guest kernel 6.8.0-155-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_log_exports`
- Commit: `a2eb9b673f0a94872962ac45008e8b683a0b210b`; binary SHA-256 `055da37dbe8423f0e92c5e24123b4faf95e8f3601a5df6e48d737dc9515ce12e`
- Started: 2026-12-30T13:10:01Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.zG6SdJ`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 9 | `/var/tmp/reliaburger-power-cut.D4BYeh` | PASS | `{"acknowledged":119,"checkpointed":6,"destination_objects":121,"fixture":"exporter","generated":120,"pruned":113,"published":120,"staged_leftovers":0,"stale_temporaries":0}` |
| 2 | 3 | `/var/tmp/reliaburger-power-cut.1RRw0N` | PASS | `{"acknowledged":43,"checkpointed":6,"destination_objects":44,"fixture":"exporter","generated":43,"pruned":37,"published":43,"staged_leftovers":0,"stale_temporaries":0}` |
| 3 | 4 | `/var/tmp/reliaburger-power-cut.MqOVV9` | PASS | `{"acknowledged":59,"checkpointed":7,"destination_objects":60,"fixture":"exporter","generated":59,"pruned":52,"published":59,"staged_leftovers":0,"stale_temporaries":0}` |
| 4 | 7 | `/var/tmp/reliaburger-power-cut.cGpQET` | PASS | `{"acknowledged":97,"checkpointed":7,"destination_objects":98,"fixture":"exporter","generated":97,"pruned":90,"published":97,"staged_leftovers":0,"stale_temporaries":0}` |
| 5 | 19 | `/var/tmp/reliaburger-power-cut.QhK1SS` | PASS | `{"acknowledged":236,"checkpointed":6,"destination_objects":238,"fixture":"exporter","generated":237,"pruned":231,"published":237,"staged_leftovers":0,"stale_temporaries":0}` |
| 6 | 15 | `/var/tmp/reliaburger-power-cut.d9bHNR` | PASS | `{"acknowledged":188,"checkpointed":6,"destination_objects":189,"fixture":"exporter","generated":188,"pruned":182,"published":188,"staged_leftovers":0,"stale_temporaries":0}` |
| 7 | 13 | `/var/tmp/reliaburger-power-cut.xkw90c` | PASS | `{"acknowledged":171,"checkpointed":9,"destination_objects":173,"fixture":"exporter","generated":172,"pruned":162,"published":172,"staged_leftovers":0,"stale_temporaries":0}` |
| 8 | 10 | `/var/tmp/reliaburger-power-cut.Arpkn4` | PASS | `{"acknowledged":131,"checkpointed":6,"destination_objects":132,"fixture":"exporter","generated":131,"pruned":125,"published":131,"staged_leftovers":0,"stale_temporaries":0}` |
| 9 | 8 | `/var/tmp/reliaburger-power-cut.wAPKmO` | PASS | `{"acknowledged":95,"checkpointed":6,"destination_objects":97,"fixture":"exporter","generated":96,"pruned":89,"published":96,"staged_leftovers":0,"stale_temporaries":0}` |
| 10 | 9 | `/var/tmp/reliaburger-power-cut.ySwAdX` | PASS | `{"acknowledged":113,"checkpointed":6,"destination_objects":114,"fixture":"exporter","generated":113,"pruned":107,"published":113,"staged_leftovers":0,"stale_temporaries":0}` |

10 of 10 iterations passed. Rule-of-three bound: failure rate < 30.0% at 95% confidence.
