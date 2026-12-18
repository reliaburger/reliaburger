# Storage power-cut qualification: exporter

- VM: `rb-pcut-a03f68eb` (guest kernel 6.8.0-155-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_log_exports`
- Commit: `a03f68ebdf9f5e4da7a07bd06c54393972ac19fd`; binary SHA-256 `231162219211e170d12f71f5871dbb069fc84626df2a52b7ba5907b8d7ac658e`
- Started: 2026-12-17T13:36:14Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.B2Mkrk`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 15 | `/var/tmp/reliaburger-power-cut.jGcwRm` | PASS | `{"acknowledged":211,"checkpointed":7,"destination_objects":212,"fixture":"exporter","generated":211,"pruned":204,"published":211,"staged_leftovers":0,"stale_temporaries":0}` |
| 2 | 0 | `/var/tmp/reliaburger-power-cut.uArdQF` | PASS | `{"acknowledged":3,"checkpointed":3,"destination_objects":4,"fixture":"exporter","generated":3,"pruned":0,"published":3,"staged_leftovers":0,"stale_temporaries":0}` |
| 3 | 18 | `/var/tmp/reliaburger-power-cut.4FeEFj` | PASS | `{"acknowledged":240,"checkpointed":6,"destination_objects":241,"fixture":"exporter","generated":240,"pruned":234,"published":240,"staged_leftovers":0,"stale_temporaries":0}` |
| 4 | 16 | `/var/tmp/reliaburger-power-cut.1kuYPb` | PASS | `{"acknowledged":215,"checkpointed":9,"destination_objects":217,"fixture":"exporter","generated":216,"pruned":207,"published":216,"staged_leftovers":0,"stale_temporaries":0}` |
| 5 | 17 | `/var/tmp/reliaburger-power-cut.Tx5upD` | PASS | `{"acknowledged":221,"checkpointed":7,"destination_objects":222,"fixture":"exporter","generated":221,"pruned":214,"published":221,"staged_leftovers":0,"stale_temporaries":0}` |
| 6 | 0 | `/var/tmp/reliaburger-power-cut.xzELhz` | PASS | `{"acknowledged":4,"checkpointed":4,"destination_objects":5,"fixture":"exporter","generated":4,"pruned":0,"published":4,"staged_leftovers":0,"stale_temporaries":0}` |
| 7 | 7 | `/var/tmp/reliaburger-power-cut.loVZdY` | PASS | `{"acknowledged":88,"checkpointed":8,"destination_objects":89,"fixture":"exporter","generated":88,"pruned":80,"published":88,"staged_leftovers":0,"stale_temporaries":0}` |
| 8 | 16 | `/var/tmp/reliaburger-power-cut.lwqdep` | PASS | `{"acknowledged":210,"checkpointed":6,"destination_objects":211,"fixture":"exporter","generated":210,"pruned":204,"published":210,"staged_leftovers":0,"stale_temporaries":0}` |
| 9 | 10 | `/var/tmp/reliaburger-power-cut.Qj3mjp` | PASS | `{"acknowledged":130,"checkpointed":6,"destination_objects":131,"fixture":"exporter","generated":130,"pruned":124,"published":130,"staged_leftovers":0,"stale_temporaries":0}` |
| 10 | 3 | `/var/tmp/reliaburger-power-cut.kV80cH` | PASS | `{"acknowledged":38,"checkpointed":6,"destination_objects":40,"fixture":"exporter","generated":39,"pruned":32,"published":39,"staged_leftovers":0,"stale_temporaries":0}` |
| 11 | 18 | `/var/tmp/reliaburger-power-cut.ipcfQy` | PASS | `{"acknowledged":235,"checkpointed":6,"destination_objects":236,"fixture":"exporter","generated":235,"pruned":229,"published":235,"staged_leftovers":0,"stale_temporaries":0}` |
| 12 | 16 | `/var/tmp/reliaburger-power-cut.Keio6H` | PASS | `{"acknowledged":204,"checkpointed":7,"destination_objects":205,"fixture":"exporter","generated":204,"pruned":197,"published":204,"staged_leftovers":0,"stale_temporaries":0}` |
| 13 | 13 | `/var/tmp/reliaburger-power-cut.y9b0O4` | PASS | `{"acknowledged":169,"checkpointed":6,"destination_objects":170,"fixture":"exporter","generated":170,"pruned":163,"published":169,"staged_leftovers":0,"stale_temporaries":0}` |
| 14 | 1 | `/var/tmp/reliaburger-power-cut.iKcWc5` | PASS | `{"acknowledged":20,"checkpointed":6,"destination_objects":21,"fixture":"exporter","generated":20,"pruned":14,"published":20,"staged_leftovers":0,"stale_temporaries":0}` |
| 15 | 5 | `/var/tmp/reliaburger-power-cut.QSNmpf` | PASS | `{"acknowledged":66,"checkpointed":6,"destination_objects":67,"fixture":"exporter","generated":66,"pruned":60,"published":66,"staged_leftovers":0,"stale_temporaries":0}` |
| 16 | 8 | `/var/tmp/reliaburger-power-cut.3njoKs` | PASS | `{"acknowledged":105,"checkpointed":5,"destination_objects":106,"fixture":"exporter","generated":105,"pruned":100,"published":105,"staged_leftovers":0,"stale_temporaries":0}` |
| 17 | 16 | `/var/tmp/reliaburger-power-cut.8gFoY6` | PASS | `{"acknowledged":210,"checkpointed":6,"destination_objects":211,"fixture":"exporter","generated":210,"pruned":204,"published":210,"staged_leftovers":0,"stale_temporaries":0}` |
| 18 | 7 | `/var/tmp/reliaburger-power-cut.AqcFxq` | PASS | `{"acknowledged":103,"checkpointed":6,"destination_objects":104,"fixture":"exporter","generated":103,"pruned":97,"published":103,"staged_leftovers":0,"stale_temporaries":0}` |
| 19 | 8 | `/var/tmp/reliaburger-power-cut.gvIYT0` | PASS | `{"acknowledged":105,"checkpointed":8,"destination_objects":107,"fixture":"exporter","generated":106,"pruned":97,"published":106,"staged_leftovers":0,"stale_temporaries":0}` |
| 20 | 12 | `/var/tmp/reliaburger-power-cut.xfcWr3` | PASS | `{"acknowledged":150,"checkpointed":7,"destination_objects":151,"fixture":"exporter","generated":150,"pruned":143,"published":150,"staged_leftovers":0,"stale_temporaries":0}` |
| 21 | 8 | `/var/tmp/reliaburger-power-cut.ARRrMR` | PASS | `{"acknowledged":108,"checkpointed":6,"destination_objects":109,"fixture":"exporter","generated":108,"pruned":102,"published":108,"staged_leftovers":0,"stale_temporaries":0}` |
| 22 | 19 | `/var/tmp/reliaburger-power-cut.izboSC` | PASS | `{"acknowledged":244,"checkpointed":6,"destination_objects":245,"fixture":"exporter","generated":244,"pruned":239,"published":244,"staged_leftovers":0,"stale_temporaries":0}` |
| 23 | 12 | `/var/tmp/reliaburger-power-cut.5Ai8r5` | PASS | `{"acknowledged":153,"checkpointed":6,"destination_objects":154,"fixture":"exporter","generated":153,"pruned":147,"published":153,"staged_leftovers":0,"stale_temporaries":0}` |
| 24 | 0 | `/var/tmp/reliaburger-power-cut.fzfYGt` | PASS | `{"acknowledged":3,"checkpointed":3,"destination_objects":5,"fixture":"exporter","generated":4,"pruned":0,"published":4,"staged_leftovers":0,"stale_temporaries":0}` |
| 25 | 2 | `/var/tmp/reliaburger-power-cut.yQqN75` | PASS | `{"acknowledged":28,"checkpointed":6,"destination_objects":29,"fixture":"exporter","generated":28,"pruned":22,"published":28,"staged_leftovers":0,"stale_temporaries":0}` |

25 of 25 iterations passed. Rule-of-three bound: failure rate < 12.0% at 95% confidence.
