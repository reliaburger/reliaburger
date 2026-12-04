| nodes | gossip converged | council sees all | all replicas | council CPU (steady) | council RSS (steady) | fleet RSS (steady) | Raft commit p50/p99 (steady) | apply p50/p99 | fleet lag max/total (deploy) | dead detected | rescheduled | outcome |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 100 | 6.3 s | 0.3 s | 2.1 s | 5% | 171 MB | 394 MB | 19/25 ms | 18/28 ms | 4 / 196 ms | 4.0 s | 9.5 s | complete |
| 500 | 23.9 s | 0.3 s | 6.9 s | 26% | 620 MB | 3064 MB | 18/69 ms | 18/38 ms | 3 / 225 ms | 6.8 s | 12.5 s | complete |
| 1000 | 37.1 s | 0.3 s | 9.7 s | 50% | 1173 MB | 7669 MB | 16/29 ms | 15/40 ms | 2 / 273 ms | 20.8 s | 22.9 s | complete |
