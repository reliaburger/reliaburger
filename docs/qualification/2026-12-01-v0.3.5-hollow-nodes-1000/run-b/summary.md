| nodes | gossip converged | council sees all | all replicas | council CPU (steady) | council RSS (steady) | fleet RSS (steady) | Raft commit p50/p99 (steady) | apply p50/p99 | fleet lag max/total (deploy) | dead detected | rescheduled | outcome |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 500 | 20.9 s | 0.3 s | 7.5 s | 20% | 625 MB | 3312 MB | 25/55 ms | 18/30 ms | 405 / 3446 ms | 12.7 s | 15.8 s | complete |
| 1000 | 32.7 s | 0.3 s | 13.3 s | 57% | 1202 MB | 9018 MB | 27/57 ms | 24/78 ms | 607 / 9078 ms | 45.3 s | 46.5 s | complete |
