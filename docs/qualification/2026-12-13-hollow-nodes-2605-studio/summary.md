# Summary table

| nodes | gossip converged | council sees all | all replicas | council CPU (steady) | council RSS (steady) | fleet RSS (steady) | Raft commit p50/p99 (steady) | apply p50/p99 | fleet lag max/total (deploy) | dead detected | rescheduled | outcome |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 500 | 23.9 s | 0.3 s | 4.5 s | 18% | 645 MB | 3186 MB | 16/31 ms | 17/21 ms | 2 / 173 ms | 6.3 s | 11.8 s | complete |
| 1000 | 34.0 s | 0.3 s | 9.2 s | 48% | 1216 MB | 8036 MB | 16/54 ms | 15/22 ms | 2 / 248 ms | 7.1 s | 11.7 s | complete |
