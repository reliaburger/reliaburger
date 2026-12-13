# Storage power-cut qualification: exporter

- VM: `rb-pcut-06aaf460` (guest kernel 6.8.0-147-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_log_exports`
- Commit: `06aaf4609afbe9c9d2926459506dccb9062f7387`; binary SHA-256 `31f5d8daabb1edf765697b3c864ba112cea701c79a541b3c87e5b0dc494ddc35`
- Started: 2026-12-11T20:01:43Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.PFLBTb`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 12 | `/var/tmp/reliaburger-power-cut.b12eVy` | PASS | `{"acknowledged":166,"checkpointed":6,"destination_objects":168,"fixture":"exporter","generated":167,"pruned":160,"published":167,"staged_leftovers":0,"stale_temporaries":0}` |
| 2 | 4 | `/var/tmp/reliaburger-power-cut.445NKC` | PASS | `{"acknowledged":51,"checkpointed":6,"destination_objects":52,"fixture":"exporter","generated":51,"pruned":46,"published":51,"staged_leftovers":0,"stale_temporaries":0}` |
| 3 | 5 | `/var/tmp/reliaburger-power-cut.slvgfP` | PASS | `{"acknowledged":68,"checkpointed":7,"destination_objects":69,"fixture":"exporter","generated":68,"pruned":61,"published":68,"staged_leftovers":0,"stale_temporaries":0}` |
| 4 | 6 | `/var/tmp/reliaburger-power-cut.9uI4oF` | PASS | `{"acknowledged":83,"checkpointed":6,"destination_objects":84,"fixture":"exporter","generated":83,"pruned":77,"published":83,"staged_leftovers":0,"stale_temporaries":0}` |
| 5 | 11 | `/var/tmp/reliaburger-power-cut.pPB5Ki` | PASS | `{"acknowledged":135,"checkpointed":7,"destination_objects":136,"fixture":"exporter","generated":135,"pruned":129,"published":135,"staged_leftovers":0,"stale_temporaries":0}` |
| 6 | 16 | `/var/tmp/reliaburger-power-cut.vixF0j` | PASS | `{"acknowledged":212,"checkpointed":6,"destination_objects":213,"fixture":"exporter","generated":213,"pruned":206,"published":212,"staged_leftovers":0,"stale_temporaries":0}` |
| 7 | 4 | `/var/tmp/reliaburger-power-cut.MfBqpv` | PASS | `{"acknowledged":55,"checkpointed":6,"destination_objects":56,"fixture":"exporter","generated":55,"pruned":49,"published":55,"staged_leftovers":0,"stale_temporaries":0}` |
| 8 | 15 | `/var/tmp/reliaburger-power-cut.8dwCqU` | PASS | `{"acknowledged":200,"checkpointed":6,"destination_objects":201,"fixture":"exporter","generated":200,"pruned":194,"published":200,"staged_leftovers":0,"stale_temporaries":0}` |
| 9 | 9 | `/var/tmp/reliaburger-power-cut.7oll2Q` | PASS | `{"acknowledged":117,"checkpointed":10,"destination_objects":118,"fixture":"exporter","generated":117,"pruned":107,"published":117,"staged_leftovers":0,"stale_temporaries":0}` |
| 10 | 16 | `/var/tmp/reliaburger-power-cut.ZoUyXB` | PASS | `{"acknowledged":207,"checkpointed":6,"destination_objects":209,"fixture":"exporter","generated":208,"pruned":201,"published":208,"staged_leftovers":0,"stale_temporaries":0}` |
| 11 | 12 | `/var/tmp/reliaburger-power-cut.ZRayl9` | PASS | `{"acknowledged":156,"checkpointed":8,"destination_objects":157,"fixture":"exporter","generated":156,"pruned":148,"published":156,"staged_leftovers":0,"stale_temporaries":0}` |
| 12 | 4 | `/var/tmp/reliaburger-power-cut.MI1na8` | PASS | `{"acknowledged":55,"checkpointed":8,"destination_objects":56,"fixture":"exporter","generated":55,"pruned":47,"published":55,"staged_leftovers":0,"stale_temporaries":0}` |
| 13 | 5 | `/var/tmp/reliaburger-power-cut.KeuAcp` | PASS | `{"acknowledged":67,"checkpointed":7,"destination_objects":68,"fixture":"exporter","generated":67,"pruned":61,"published":67,"staged_leftovers":0,"stale_temporaries":0}` |
| 14 | 11 | `/var/tmp/reliaburger-power-cut.SXPhW6` | PASS | `{"acknowledged":144,"checkpointed":7,"destination_objects":145,"fixture":"exporter","generated":144,"pruned":138,"published":144,"staged_leftovers":0,"stale_temporaries":0}` |
| 15 | 7 | `/var/tmp/reliaburger-power-cut.1a9bsZ` | PASS | `{"acknowledged":92,"checkpointed":6,"destination_objects":93,"fixture":"exporter","generated":92,"pruned":86,"published":92,"staged_leftovers":0,"stale_temporaries":0}` |
| 16 | 9 | `/var/tmp/reliaburger-power-cut.AeRJno` | PASS | `{"acknowledged":114,"checkpointed":5,"destination_objects":116,"fixture":"exporter","generated":115,"pruned":109,"published":115,"staged_leftovers":0,"stale_temporaries":0}` |
| 17 | 9 | `/var/tmp/reliaburger-power-cut.LRHoem` | PASS | `{"acknowledged":124,"checkpointed":6,"destination_objects":125,"fixture":"exporter","generated":124,"pruned":118,"published":124,"staged_leftovers":0,"stale_temporaries":0}` |
| 18 | 17 | `/var/tmp/reliaburger-power-cut.g0M8Fa` | PASS | `{"acknowledged":217,"checkpointed":7,"destination_objects":219,"fixture":"exporter","generated":218,"pruned":210,"published":218,"staged_leftovers":0,"stale_temporaries":0}` |
| 19 | 15 | `/var/tmp/reliaburger-power-cut.4j9Yk4` | PASS | `{"acknowledged":177,"checkpointed":6,"destination_objects":178,"fixture":"exporter","generated":177,"pruned":171,"published":177,"staged_leftovers":0,"stale_temporaries":0}` |
| 20 | 11 | `/var/tmp/reliaburger-power-cut.J3ZMBL` | PASS | `{"acknowledged":143,"checkpointed":6,"destination_objects":145,"fixture":"exporter","generated":144,"pruned":137,"published":144,"staged_leftovers":0,"stale_temporaries":0}` |
| 21 | 12 | `/var/tmp/reliaburger-power-cut.OVi0Au` | PASS | `{"acknowledged":167,"checkpointed":6,"destination_objects":169,"fixture":"exporter","generated":168,"pruned":161,"published":168,"staged_leftovers":0,"stale_temporaries":0}` |
| 22 | 9 | `/var/tmp/reliaburger-power-cut.h5F7El` | PASS | `{"acknowledged":117,"checkpointed":6,"destination_objects":118,"fixture":"exporter","generated":117,"pruned":111,"published":117,"staged_leftovers":0,"stale_temporaries":0}` |
| 23 | 2 | `/var/tmp/reliaburger-power-cut.pqUl28` | PASS | `{"acknowledged":32,"checkpointed":7,"destination_objects":33,"fixture":"exporter","generated":32,"pruned":25,"published":32,"staged_leftovers":0,"stale_temporaries":0}` |
| 24 | 13 | `/var/tmp/reliaburger-power-cut.vWGBbu` | PASS | `{"acknowledged":175,"checkpointed":6,"destination_objects":176,"fixture":"exporter","generated":175,"pruned":169,"published":175,"staged_leftovers":0,"stale_temporaries":0}` |
| 25 | 5 | `/var/tmp/reliaburger-power-cut.5F0giE` | PASS | `{"acknowledged":68,"checkpointed":6,"destination_objects":69,"fixture":"exporter","generated":68,"pruned":62,"published":68,"staged_leftovers":0,"stale_temporaries":0}` |

25 of 25 iterations passed. Rule-of-three bound: failure rate < 12.0% at 95% confidence.
