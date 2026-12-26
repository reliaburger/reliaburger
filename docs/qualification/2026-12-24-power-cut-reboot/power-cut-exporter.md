# Storage power-cut qualification: exporter

- VM: `rb-pcut-c674a95b` (guest kernel 6.8.0-155-generic)
- Test: `power_cut::actual_power_cut_preserves_acknowledged_log_exports`
- Commit: `c674a95b1d84bbebeb2fede55ae88e4687a5bda1`; binary SHA-256 `6a54881e4ba500399feef3aae84b4507cc85fbc32095bbe3fc06983bbaa65e83`
- Started: 2026-12-24T17:54:29Z
- Host evidence: `/var/folders/tt/svvt5z395kgb9vqzn2wdq91h0000gn/T//reliaburger-power-cut.nEY2Ec`

| # | Cut after (s) | Guest directory | Result | Verified summary |
|---|---|---|---|---|
| 1 | 13 | `/var/tmp/reliaburger-power-cut.HuRyZ7` | PASS | `{"acknowledged":172,"checkpointed":6,"destination_objects":173,"fixture":"exporter","generated":172,"pruned":166,"published":172,"staged_leftovers":0,"stale_temporaries":0}` |
| 2 | 19 | `/var/tmp/reliaburger-power-cut.vwzQsP` | PASS | `{"acknowledged":253,"checkpointed":6,"destination_objects":254,"fixture":"exporter","generated":253,"pruned":247,"published":253,"staged_leftovers":0,"stale_temporaries":0}` |
| 3 | 17 | `/var/tmp/reliaburger-power-cut.dhNh17` | PASS | `{"acknowledged":224,"checkpointed":8,"destination_objects":225,"fixture":"exporter","generated":224,"pruned":217,"published":224,"staged_leftovers":0,"stale_temporaries":0}` |
| 4 | 8 | `/var/tmp/reliaburger-power-cut.1Cie9V` | PASS | `{"acknowledged":113,"checkpointed":7,"destination_objects":115,"fixture":"exporter","generated":114,"pruned":106,"published":114,"staged_leftovers":0,"stale_temporaries":0}` |
| 5 | 20 | `/var/tmp/reliaburger-power-cut.CQzxd3` | PASS | `{"acknowledged":262,"checkpointed":6,"destination_objects":263,"fixture":"exporter","generated":262,"pruned":256,"published":262,"staged_leftovers":0,"stale_temporaries":0}` |
| 6 | 17 | `/var/tmp/reliaburger-power-cut.jUhz0K` | PASS | `{"acknowledged":228,"checkpointed":6,"destination_objects":229,"fixture":"exporter","generated":228,"pruned":222,"published":228,"staged_leftovers":0,"stale_temporaries":0}` |
| 7 | 16 | `/var/tmp/reliaburger-power-cut.gNf0zL` | PASS | `{"acknowledged":215,"checkpointed":6,"destination_objects":217,"fixture":"exporter","generated":216,"pruned":209,"published":216,"staged_leftovers":0,"stale_temporaries":0}` |
| 8 | 6 | `/var/tmp/reliaburger-power-cut.oKZZnO` | PASS | `{"acknowledged":83,"checkpointed":7,"destination_objects":84,"fixture":"exporter","generated":83,"pruned":76,"published":83,"staged_leftovers":0,"stale_temporaries":0}` |
| 9 | 5 | `/var/tmp/reliaburger-power-cut.MyCiNz` | PASS | `{"acknowledged":67,"checkpointed":6,"destination_objects":68,"fixture":"exporter","generated":67,"pruned":61,"published":67,"staged_leftovers":0,"stale_temporaries":0}` |
| 10 | 10 | `/var/tmp/reliaburger-power-cut.Zth7P3` | PASS | `{"acknowledged":135,"checkpointed":7,"destination_objects":137,"fixture":"exporter","generated":136,"pruned":128,"published":136,"staged_leftovers":0,"stale_temporaries":0}` |
| 11 | 4 | `/var/tmp/reliaburger-power-cut.1cbsuV` | PASS | `{"acknowledged":57,"checkpointed":9,"destination_objects":58,"fixture":"exporter","generated":57,"pruned":48,"published":57,"staged_leftovers":0,"stale_temporaries":0}` |
| 12 | 15 | `/var/tmp/reliaburger-power-cut.jze42m` | PASS | `{"acknowledged":202,"checkpointed":7,"destination_objects":203,"fixture":"exporter","generated":202,"pruned":196,"published":202,"staged_leftovers":0,"stale_temporaries":0}` |
| 13 | 19 | `/var/tmp/reliaburger-power-cut.eoeMOa` | PASS | `{"acknowledged":260,"checkpointed":7,"destination_objects":261,"fixture":"exporter","generated":260,"pruned":254,"published":260,"staged_leftovers":0,"stale_temporaries":0}` |
| 14 | 2 | `/var/tmp/reliaburger-power-cut.qqdKRd` | PASS | `{"acknowledged":31,"checkpointed":6,"destination_objects":32,"fixture":"exporter","generated":31,"pruned":25,"published":31,"staged_leftovers":0,"stale_temporaries":0}` |
| 15 | 11 | `/var/tmp/reliaburger-power-cut.Z6j6ra` | PASS | `{"acknowledged":140,"checkpointed":6,"destination_objects":141,"fixture":"exporter","generated":140,"pruned":134,"published":140,"staged_leftovers":0,"stale_temporaries":0}` |
| 16 | 5 | `/var/tmp/reliaburger-power-cut.epjkBY` | PASS | `{"acknowledged":71,"checkpointed":6,"destination_objects":73,"fixture":"exporter","generated":72,"pruned":65,"published":72,"staged_leftovers":0,"stale_temporaries":0}` |
| 17 | 0 | `/var/tmp/reliaburger-power-cut.4DZCQT` | PASS | `{"acknowledged":3,"checkpointed":3,"destination_objects":4,"fixture":"exporter","generated":3,"pruned":0,"published":3,"staged_leftovers":0,"stale_temporaries":0}` |
| 18 | 4 | `/var/tmp/reliaburger-power-cut.8ursEQ` | PASS | `{"acknowledged":55,"checkpointed":6,"destination_objects":57,"fixture":"exporter","generated":56,"pruned":49,"published":56,"staged_leftovers":0,"stale_temporaries":0}` |
| 19 | 3 | `/var/tmp/reliaburger-power-cut.k1D0hl` | PASS | `{"acknowledged":45,"checkpointed":7,"destination_objects":46,"fixture":"exporter","generated":45,"pruned":38,"published":45,"staged_leftovers":0,"stale_temporaries":0}` |
| 20 | 6 | `/var/tmp/reliaburger-power-cut.aEH4tu` | PASS | `{"acknowledged":81,"checkpointed":5,"destination_objects":82,"fixture":"exporter","generated":81,"pruned":76,"published":81,"staged_leftovers":0,"stale_temporaries":0}` |
| 21 | 11 | `/var/tmp/reliaburger-power-cut.4FAyKX` | PASS | `{"acknowledged":144,"checkpointed":6,"destination_objects":145,"fixture":"exporter","generated":144,"pruned":138,"published":144,"staged_leftovers":0,"stale_temporaries":0}` |
| 22 | 11 | `/var/tmp/reliaburger-power-cut.df9FwX` | PASS | `{"acknowledged":152,"checkpointed":7,"destination_objects":153,"fixture":"exporter","generated":152,"pruned":146,"published":152,"staged_leftovers":0,"stale_temporaries":0}` |
| 23 | 17 | `/var/tmp/reliaburger-power-cut.ziotwC` | PASS | `{"acknowledged":216,"checkpointed":6,"destination_objects":217,"fixture":"exporter","generated":216,"pruned":210,"published":216,"staged_leftovers":0,"stale_temporaries":0}` |
| 24 | 2 | `/var/tmp/reliaburger-power-cut.dmdq7L` | PASS | `{"acknowledged":27,"checkpointed":5,"destination_objects":28,"fixture":"exporter","generated":27,"pruned":22,"published":27,"staged_leftovers":0,"stale_temporaries":0}` |
| 25 | 18 | `/var/tmp/reliaburger-power-cut.ywUjY0` | PASS | `{"acknowledged":239,"checkpointed":6,"destination_objects":240,"fixture":"exporter","generated":239,"pruned":233,"published":239,"staged_leftovers":0,"stale_temporaries":0}` |

25 of 25 iterations passed. Rule-of-three bound: failure rate < 12.0% at 95% confidence.
