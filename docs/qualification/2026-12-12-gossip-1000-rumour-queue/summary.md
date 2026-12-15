# Summary tables

`scripts/release/hollow_summary.py`'s table for each run the release script made (runs 1 to 5).

Run 1:

| nodes | gossip converged | council sees all | all replicas | council CPU (steady) | council RSS (steady) | fleet RSS (steady) | Raft commit p50/p99 (steady) | apply p50/p99 | fleet lag max/total (deploy) | dead detected | rescheduled | outcome |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 1000 | 33.3 s | 0.4 s | 11.9 s | 65% | 1214 MB | 6709 MB | 19/31 ms | 19/33 ms | 15 / 328 ms | 13.7 s | 16.3 s | complete |

Run 2:

| nodes | gossip converged | council sees all | all replicas | council CPU (steady) | council RSS (steady) | fleet RSS (steady) | Raft commit p50/p99 (steady) | apply p50/p99 | fleet lag max/total (deploy) | dead detected | rescheduled | outcome |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 1000 | 35.5 s | 0.4 s | 11.2 s | 66% | 807 MB | 5568 MB | 19/59 ms | 19/27 ms | 4 / 306 ms | 16.8 s | 20.3 s | complete |

Run 3:

| nodes | gossip converged | council sees all | all replicas | council CPU (steady) | council RSS (steady) | fleet RSS (steady) | Raft commit p50/p99 (steady) | apply p50/p99 | fleet lag max/total (deploy) | dead detected | rescheduled | outcome |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 1000 | 33.6 s | 0.5 s | 12.1 s | 74% | 950 MB | 6158 MB | 23/83 ms | 20/50 ms | 28 / 534 ms | 16.3 s | 18.9 s | complete |

Run 4:

| nodes | gossip converged | council sees all | all replicas | council CPU (steady) | council RSS (steady) | fleet RSS (steady) | Raft commit p50/p99 (steady) | apply p50/p99 | fleet lag max/total (deploy) | dead detected | rescheduled | outcome |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 1000 | 31.3 s | 0.4 s | 12.1 s | 68% | 974 MB | 5735 MB | 21/25 ms | 18/32 ms | 6 / 366 ms | 7.7 s | 14.3 s | complete |

Run 5:

| nodes | gossip converged | council sees all | all replicas | council CPU (steady) | council RSS (steady) | fleet RSS (steady) | Raft commit p50/p99 (steady) | apply p50/p99 | fleet lag max/total (deploy) | dead detected | rescheduled | outcome |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 1000 | 35.7 s | 0.4 s | 13.5 s | 67% | 461 MB | 5616 MB | 19/27 ms | 19/39 ms | 6 / 377 ms | 6.6 s | 12.7 s | complete |

