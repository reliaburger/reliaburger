# Storage power-cut qualification: exporter

- VM: `rb-pcut-c78eb721` (guest kernel 6.8.0-147-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_log_exports`
- Commit: `c78eb721a4b83b3724b0ba6ef1bc9a0c6881deec`; binary SHA-256 `c01fbd02cedb783501c1bf17cbd292dc33aef1680b22098fd3f75db5238f54d1`
- Started: 2026-12-03T03:24:41Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.0uwppf`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 19 | `/var/tmp/reliaburger-power-cut.Obj0ZQ` | PASS | `{"acknowledged":254,"checkpointed":7,"destination_objects":255,"fixture":"exporter","generated":254,"pruned":247,"published":254,"staged_leftovers":0,"stale_temporaries":0}` |
| 2 | 13 | `/var/tmp/reliaburger-power-cut.SPuGia` | PASS | `{"acknowledged":174,"checkpointed":6,"destination_objects":175,"fixture":"exporter","generated":174,"pruned":168,"published":174,"staged_leftovers":0,"stale_temporaries":0}` |
| 3 | 0 | `/var/tmp/reliaburger-power-cut.wobbXw` | PASS | `{"acknowledged":3,"checkpointed":3,"destination_objects":5,"fixture":"exporter","generated":4,"pruned":0,"published":4,"staged_leftovers":0,"stale_temporaries":0}` |
| 4 | 9 | `/var/tmp/reliaburger-power-cut.HxSrWf` | PASS | `{"acknowledged":119,"checkpointed":5,"destination_objects":120,"fixture":"exporter","generated":119,"pruned":114,"published":119,"staged_leftovers":0,"stale_temporaries":0}` |
| 5 | 3 | `/var/tmp/reliaburger-power-cut.Uqm6bu` | PASS | `{"acknowledged":38,"checkpointed":6,"destination_objects":39,"fixture":"exporter","generated":38,"pruned":32,"published":38,"staged_leftovers":0,"stale_temporaries":0}` |
| 6 | 2 | `/var/tmp/reliaburger-power-cut.P9MiNm` | PASS | `{"acknowledged":33,"checkpointed":7,"destination_objects":34,"fixture":"exporter","generated":33,"pruned":26,"published":33,"staged_leftovers":0,"stale_temporaries":0}` |
| 7 | 0 | `/var/tmp/reliaburger-power-cut.M8Wjoe` | PASS | `{"acknowledged":4,"checkpointed":4,"destination_objects":5,"fixture":"exporter","generated":4,"pruned":0,"published":4,"staged_leftovers":0,"stale_temporaries":0}` |
| 8 | 14 | `/var/tmp/reliaburger-power-cut.MGs0W0` | PASS | `{"acknowledged":171,"checkpointed":7,"destination_objects":172,"fixture":"exporter","generated":171,"pruned":164,"published":171,"staged_leftovers":0,"stale_temporaries":0}` |
| 9 | 11 | `/var/tmp/reliaburger-power-cut.d5Y4Si` | PASS | `{"acknowledged":141,"checkpointed":6,"destination_objects":143,"fixture":"exporter","generated":142,"pruned":135,"published":142,"staged_leftovers":0,"stale_temporaries":0}` |
| 10 | 14 | `/var/tmp/reliaburger-power-cut.l2av8E` | PASS | `{"acknowledged":177,"checkpointed":6,"destination_objects":178,"fixture":"exporter","generated":177,"pruned":171,"published":177,"staged_leftovers":0,"stale_temporaries":0}` |
| 11 | 0 | `/var/tmp/reliaburger-power-cut.zGStTn` | PASS | `{"acknowledged":3,"checkpointed":3,"destination_objects":4,"fixture":"exporter","generated":3,"pruned":0,"published":3,"staged_leftovers":0,"stale_temporaries":0}` |
| 12 | 20 | `/var/tmp/reliaburger-power-cut.Jrt6oR` | PASS | `{"acknowledged":258,"checkpointed":6,"destination_objects":260,"fixture":"exporter","generated":259,"pruned":252,"published":258,"staged_leftovers":0,"stale_temporaries":0}` |
| 13 | 2 | `/var/tmp/reliaburger-power-cut.QBSd18` | PASS | `{"acknowledged":30,"checkpointed":6,"destination_objects":31,"fixture":"exporter","generated":30,"pruned":24,"published":30,"staged_leftovers":0,"stale_temporaries":0}` |
| 14 | 16 | `/var/tmp/reliaburger-power-cut.4IQjcz` | PASS | `{"acknowledged":201,"checkpointed":6,"destination_objects":202,"fixture":"exporter","generated":201,"pruned":195,"published":201,"staged_leftovers":0,"stale_temporaries":0}` |
| 15 | 3 | `/var/tmp/reliaburger-power-cut.NHvykj` | PASS | `{"acknowledged":39,"checkpointed":6,"destination_objects":40,"fixture":"exporter","generated":39,"pruned":33,"published":39,"staged_leftovers":0,"stale_temporaries":0}` |
| 16 | 1 | `/var/tmp/reliaburger-power-cut.7QLvSH` | PASS | `{"acknowledged":17,"checkpointed":7,"destination_objects":19,"fixture":"exporter","generated":18,"pruned":11,"published":18,"staged_leftovers":0,"stale_temporaries":0}` |
| 17 | 0 | `/var/tmp/reliaburger-power-cut.XpNTej` | PASS | `{"acknowledged":4,"checkpointed":4,"destination_objects":5,"fixture":"exporter","generated":4,"pruned":0,"published":4,"staged_leftovers":0,"stale_temporaries":0}` |
| 18 | 13 | `/var/tmp/reliaburger-power-cut.pMeMCL` | PASS | `{"acknowledged":164,"checkpointed":7,"destination_objects":166,"fixture":"exporter","generated":165,"pruned":158,"published":165,"staged_leftovers":0,"stale_temporaries":0}` |
| 19 | 18 | `/var/tmp/reliaburger-power-cut.n5XUhw` | PASS | `{"acknowledged":233,"checkpointed":6,"destination_objects":234,"fixture":"exporter","generated":233,"pruned":227,"published":233,"staged_leftovers":0,"stale_temporaries":0}` |
| 20 | 18 | `/var/tmp/reliaburger-power-cut.n41w7e` | PASS | `{"acknowledged":237,"checkpointed":6,"destination_objects":239,"fixture":"exporter","generated":238,"pruned":231,"published":238,"staged_leftovers":0,"stale_temporaries":0}` |
| 21 | 11 | `/var/tmp/reliaburger-power-cut.c908gb` | PASS | `{"acknowledged":140,"checkpointed":6,"destination_objects":141,"fixture":"exporter","generated":140,"pruned":134,"published":140,"staged_leftovers":0,"stale_temporaries":0}` |
| 22 | 7 | `/var/tmp/reliaburger-power-cut.rnZEkr` | PASS | `{"acknowledged":95,"checkpointed":6,"destination_objects":96,"fixture":"exporter","generated":95,"pruned":89,"published":95,"staged_leftovers":0,"stale_temporaries":0}` |
| 23 | 11 | `/var/tmp/reliaburger-power-cut.jmaeHe` | PASS | `{"acknowledged":146,"checkpointed":8,"destination_objects":147,"fixture":"exporter","generated":146,"pruned":138,"published":146,"staged_leftovers":0,"stale_temporaries":0}` |
| 24 | 1 | `/var/tmp/reliaburger-power-cut.ykgCKj` | PASS | `{"acknowledged":17,"checkpointed":7,"destination_objects":18,"fixture":"exporter","generated":17,"pruned":11,"published":17,"staged_leftovers":0,"stale_temporaries":0}` |
| 25 | 5 | `/var/tmp/reliaburger-power-cut.LZIewD` | PASS | `{"acknowledged":68,"checkpointed":6,"destination_objects":70,"fixture":"exporter","generated":69,"pruned":62,"published":69,"staged_leftovers":0,"stale_temporaries":0}` |

25 of 25 iterations passed. Rule-of-three bound: failure rate < 12.0% at 95% confidence.
