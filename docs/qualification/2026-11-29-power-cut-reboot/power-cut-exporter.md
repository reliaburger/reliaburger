# Storage power-cut qualification: exporter

- VM: `rb-pcut-8e592387` (guest kernel 6.8.0-147-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_log_exports`
- Commit: `8e592387c5ef5d0c3546c3bb482dd4be3eda528f`; binary SHA-256 `4b8d753b82c7e840c2689a152a13e1a2ddc4c90d227843a0184b959d7ce60132`
- Started: 2026-11-29T04:21:27Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.Zvzl6B`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 7 | `/var/tmp/reliaburger-power-cut.10QNdo` | PASS | `{"acknowledged":88,"checkpointed":6,"destination_objects":89,"fixture":"exporter","generated":88,"pruned":82,"published":88,"staged_leftovers":0,"stale_temporaries":0}` |
| 2 | 0 | `/var/tmp/reliaburger-power-cut.kqRlss` | PASS | `{"acknowledged":3,"checkpointed":3,"destination_objects":4,"fixture":"exporter","generated":3,"pruned":0,"published":3,"staged_leftovers":0,"stale_temporaries":0}` |
| 3 | 6 | `/var/tmp/reliaburger-power-cut.3nnLEI` | PASS | `{"acknowledged":78,"checkpointed":4,"destination_objects":79,"fixture":"exporter","generated":78,"pruned":74,"published":78,"staged_leftovers":0,"stale_temporaries":0}` |
| 4 | 9 | `/var/tmp/reliaburger-power-cut.YIe20x` | PASS | `{"acknowledged":116,"checkpointed":6,"destination_objects":117,"fixture":"exporter","generated":116,"pruned":111,"published":116,"staged_leftovers":0,"stale_temporaries":0}` |
| 5 | 12 | `/var/tmp/reliaburger-power-cut.16LtXp` | PASS | `{"acknowledged":153,"checkpointed":6,"destination_objects":154,"fixture":"exporter","generated":153,"pruned":147,"published":153,"staged_leftovers":0,"stale_temporaries":0}` |
| 6 | 13 | `/var/tmp/reliaburger-power-cut.qxOSUA` | PASS | `{"acknowledged":165,"checkpointed":6,"destination_objects":166,"fixture":"exporter","generated":165,"pruned":159,"published":165,"staged_leftovers":0,"stale_temporaries":0}` |
| 7 | 19 | `/var/tmp/reliaburger-power-cut.nkzjt0` | PASS | `{"acknowledged":262,"checkpointed":9,"destination_objects":263,"fixture":"exporter","generated":262,"pruned":255,"published":262,"staged_leftovers":0,"stale_temporaries":0}` |
| 8 | 8 | `/var/tmp/reliaburger-power-cut.OMBs5R` | PASS | `{"acknowledged":106,"checkpointed":6,"destination_objects":107,"fixture":"exporter","generated":106,"pruned":100,"published":106,"staged_leftovers":0,"stale_temporaries":0}` |
| 9 | 0 | `/var/tmp/reliaburger-power-cut.kjFlfn` | PASS | `{"acknowledged":4,"checkpointed":4,"destination_objects":5,"fixture":"exporter","generated":4,"pruned":0,"published":4,"staged_leftovers":0,"stale_temporaries":0}` |
| 10 | 8 | `/var/tmp/reliaburger-power-cut.dfVB4e` | PASS | `{"acknowledged":100,"checkpointed":6,"destination_objects":101,"fixture":"exporter","generated":100,"pruned":94,"published":100,"staged_leftovers":0,"stale_temporaries":0}` |
| 11 | 18 | `/var/tmp/reliaburger-power-cut.NIaapU` | PASS | `{"acknowledged":223,"checkpointed":7,"destination_objects":225,"fixture":"exporter","generated":224,"pruned":217,"published":224,"staged_leftovers":0,"stale_temporaries":0}` |
| 12 | 15 | `/var/tmp/reliaburger-power-cut.NYsIc5` | PASS | `{"acknowledged":188,"checkpointed":7,"destination_objects":190,"fixture":"exporter","generated":189,"pruned":182,"published":189,"staged_leftovers":0,"stale_temporaries":0}` |
| 13 | 20 | `/var/tmp/reliaburger-power-cut.3VPMVD` | PASS | `{"acknowledged":265,"checkpointed":7,"destination_objects":266,"fixture":"exporter","generated":265,"pruned":258,"published":265,"staged_leftovers":0,"stale_temporaries":0}` |
| 14 | 9 | `/var/tmp/reliaburger-power-cut.f6UbGt` | PASS | `{"acknowledged":119,"checkpointed":6,"destination_objects":120,"fixture":"exporter","generated":119,"pruned":113,"published":119,"staged_leftovers":0,"stale_temporaries":1}` |
| 15 | 14 | `/var/tmp/reliaburger-power-cut.srBItr` | PASS | `{"acknowledged":177,"checkpointed":6,"destination_objects":178,"fixture":"exporter","generated":177,"pruned":171,"published":177,"staged_leftovers":0,"stale_temporaries":0}` |
| 16 | 0 | `/var/tmp/reliaburger-power-cut.VLT1nK` | PASS | `{"acknowledged":3,"checkpointed":3,"destination_objects":4,"fixture":"exporter","generated":3,"pruned":0,"published":3,"staged_leftovers":0,"stale_temporaries":0}` |
| 17 | 7 | `/var/tmp/reliaburger-power-cut.wYsfUQ` | PASS | `{"acknowledged":90,"checkpointed":6,"destination_objects":92,"fixture":"exporter","generated":91,"pruned":84,"published":91,"staged_leftovers":0,"stale_temporaries":0}` |
| 18 | 5 | `/var/tmp/reliaburger-power-cut.O1QImB` | PASS | `{"acknowledged":63,"checkpointed":6,"destination_objects":64,"fixture":"exporter","generated":63,"pruned":57,"published":63,"staged_leftovers":0,"stale_temporaries":0}` |
| 19 | 8 | `/var/tmp/reliaburger-power-cut.59vgXe` | PASS | `{"acknowledged":103,"checkpointed":6,"destination_objects":104,"fixture":"exporter","generated":103,"pruned":97,"published":103,"staged_leftovers":0,"stale_temporaries":0}` |
| 20 | 3 | `/var/tmp/reliaburger-power-cut.XfwxNZ` | PASS | `{"acknowledged":40,"checkpointed":6,"destination_objects":41,"fixture":"exporter","generated":40,"pruned":34,"published":40,"staged_leftovers":0,"stale_temporaries":0}` |
| 21 | 0 | `/var/tmp/reliaburger-power-cut.pwVgAU` | PASS | `{"acknowledged":3,"checkpointed":3,"destination_objects":4,"fixture":"exporter","generated":3,"pruned":0,"published":3,"staged_leftovers":0,"stale_temporaries":0}` |
| 22 | 10 | `/var/tmp/reliaburger-power-cut.tz3LZL` | PASS | `{"acknowledged":129,"checkpointed":7,"destination_objects":130,"fixture":"exporter","generated":129,"pruned":123,"published":129,"staged_leftovers":0,"stale_temporaries":0}` |
| 23 | 10 | `/var/tmp/reliaburger-power-cut.1fA9zn` | PASS | `{"acknowledged":133,"checkpointed":8,"destination_objects":135,"fixture":"exporter","generated":134,"pruned":127,"published":134,"staged_leftovers":0,"stale_temporaries":0}` |
| 24 | 6 | `/var/tmp/reliaburger-power-cut.xyPJDR` | PASS | `{"acknowledged":78,"checkpointed":6,"destination_objects":79,"fixture":"exporter","generated":78,"pruned":72,"published":78,"staged_leftovers":0,"stale_temporaries":0}` |
| 25 | 1 | `/var/tmp/reliaburger-power-cut.pGgrTk` | PASS | `{"acknowledged":15,"checkpointed":9,"destination_objects":17,"fixture":"exporter","generated":16,"pruned":9,"published":15,"staged_leftovers":0,"stale_temporaries":0}` |

25 of 25 iterations passed. Rule-of-three bound: failure rate < 12.0% at 95% confidence.
