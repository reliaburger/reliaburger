| nodes | gossip converged | council sees all | all replicas | council CPU (steady) | council RSS (steady) | fleet RSS (steady) | Raft commit p50/p99 (steady) | apply p50/p99 | fleet lag max/total (deploy) | dead detected | rescheduled | outcome |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 500 | 20.9 s | 0.3 s | 5.9 s | 23% | 639 MB | 4287 MB | 20/65 ms | 17/81 ms | 1479 / 3919 ms | 15.0 s | 17.2 s | complete |
| 1000 | 33.3 s | 0.3 s | 13.6 s | 60% | 1207 MB | 10988 MB | 20/87 ms | 37/61 ms | 1509 / 10771 ms | 60.6 s | 63.2 s | complete |
